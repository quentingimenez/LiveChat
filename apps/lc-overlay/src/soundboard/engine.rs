//! The soundboard's mixing thread: it owns the [`lc_audio::engine::Core`],
//! takes [`Command`]s without ever blocking their sender, and while a sound
//! plays ticks every [`TICK`] (MMCSS "Pro Audio", high-resolution timer) to
//! keep the microphone ring and the headphones fed. Idle, it sleeps on its
//! command queue and touches neither: the APO then sees no producer and
//! passes the microphone untouched, as without the overlay.
//!
//! The OS (the ring's section, the WASAPI stream, the clocks, the
//! push-to-talk key) sits behind [`Io`], so the loop runs in the Linux tests
//! with a fake one; the Windows one is [`WinIo`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use lc_audio::engine::{Core, MonitorSink, Settings, Tick};
use lc_audio::levels::LevelCell;
use lc_audio::loudness::SOUND_MIC_LUFS;
use lc_audio::mixer::{Mixer, Mode, Sound};
use lc_audio::ptt::PttAction;
use lc_audio::tap::TapWriter;
use lc_mic_ring::{SlotTrouble, View};
use lc_win_audio::keys::ScanKey;
use serde::Serialize;

use crate::config::{MicLevelMode, SoundboardMode, SoundboardSettings, MAX_MIC_GAIN_DB};

/// Time between two ticks while a sound plays.
pub const TICK: Duration = Duration::from_millis(2);
/// Longest wait on the command queue while idle (the OS parts are closed
/// on this beat).
pub const IDLE_WAIT: Duration = Duration::from_millis(500);
/// Position updates while a sound plays (changes go out at once).
pub const PUBLISH_EVERY_MS: u64 = 100;
/// How long [`Engine::shutdown`] waits for the thread.
const SHUTDOWN_WAIT: Duration = Duration::from_millis(500);

/// What the engine does with the settings of this device.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineConfig {
    pub core: Settings,
    /// The sounds play in the headphones too.
    pub monitor: bool,
    /// Output of the headphones (`None`: the default output).
    pub output_id: Option<String>,
    /// The push-to-talk key, when push-to-talk is on and the key known.
    pub ptt_key: Option<ScanKey>,
}

/// Smallest move of the sound reference (dB) that reconfigures the engine.
pub const REFERENCE_STEP_DB: f32 = 0.5;

/// Linear gain of a gain in dB (`None`: muted).
pub fn db_to_gain(db: Option<f32>) -> f32 {
    db.map_or(0.0, |db| 10f32.powf(db / 20.0))
}

/// Loudness the board's sounds reach the microphone at (LUFS): the median
/// of the sounds measured while they played whole
/// ([`lc_audio::loudness::SoundLoudness`]), or
/// [`SOUND_MIC_LUFS`] before any is.
pub fn sound_reference(measured: &[f32]) -> f32 {
    let mut sorted = measured.to_vec();
    sorted.sort_by(f32::total_cmp);
    let middle = sorted.len() / 2;
    match sorted.len() {
        0 => SOUND_MIC_LUFS,
        len if len % 2 == 1 => sorted[middle],
        _ => (sorted[middle - 1] + sorted[middle]) / 2.0,
    }
}

/// The reference moved from `old` to `new` enough to reconfigure the engine.
pub fn reference_moved(old: f32, new: f32) -> bool {
    (new - old).abs() >= REFERENCE_STEP_DB
}

/// Gain of the sounds in the microphone (dB, `None`: muted), against
/// sounds that reach it at `sound_lufs`. Voice mode puts them `offset` dB
/// from the user's voice, at most [`MAX_MIC_GAIN_DB`], and leaves them
/// alone (0 dB) while the voice is unknown; fixed mode plays them at its
/// own gain, whatever the voice.
pub fn mic_gain_db(settings: &SoundboardSettings, sound_lufs: f32) -> Option<f32> {
    match settings.mic_mode {
        MicLevelMode::Voice => Some(settings.voice_lufs.map_or(0.0, |voice| {
            (voice - sound_lufs + settings.mic_offset_db as f32).min(MAX_MIC_GAIN_DB as f32)
        })),
        MicLevelMode::Fixed => settings.mic_gain_db.map(|db| db as f32),
    }
}

impl EngineConfig {
    /// The engine's settings for `settings`, the board's sounds reaching
    /// the microphone at `sound_lufs` ([`sound_reference`]).
    pub fn from_settings(settings: &SoundboardSettings, sound_lufs: f32) -> EngineConfig {
        let ptt_key = settings
            .push_to_talk_key
            .as_deref()
            .and_then(lc_win_audio::keys::scan_code)
            .filter(|_| settings.push_to_talk);
        EngineConfig {
            core: Settings {
                mode: match settings.mode {
                    SoundboardMode::Cut => Mode::Cut,
                    SoundboardMode::Overlap => Mode::Overlap,
                },
                mic_gain: db_to_gain(mic_gain_db(settings, sound_lufs)),
                monitor_gain: db_to_gain(settings.monitor_gain_db.map(|db| db as f32)),
                // Muted headphones silence the sounds, not the previews.
                preview_gain: db_to_gain(Some(settings.monitor_gain_db.unwrap_or(0) as f32)),
                monitor: settings.monitor,
                mute_voice: settings.mute_voice,
                ptt: ptt_key.is_some(),
                ptt_release_ms: u64::from(settings.push_to_talk_release_ms),
            },
            monitor: settings.monitor,
            output_id: settings.output_id.clone(),
            ptt_key,
        }
    }

    fn mode(&self) -> SoundboardMode {
        match self.core.mode {
            Mode::Cut => SoundboardMode::Cut,
            Mode::Overlap => SoundboardMode::Overlap,
        }
    }
}

/// What the mixing thread is asked to do.
pub enum Command {
    Play {
        item_id: String,
        sound: Sound,
        gain: f32,
    },
    /// A preview of the settings: in the headphones only, replacing the
    /// previous one.
    Preview {
        item_id: String,
        sound: Sound,
        gain: f32,
    },
    /// Stops the sounds and the preview.
    Stop,
    PauseToggle,
    Replay,
    /// Sounds that left the soundboard stop.
    Forget(Vec<String>),
    Configure(EngineConfig),
    AttachTap(TapWriter),
    /// Stops the thread, then answers.
    Shutdown(Sender<()>),
}

/// One sound of [`Playback`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackVoice {
    pub item_id: String,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub paused: bool,
}

/// `soundboard_playback_get` and `overlay://soundboard-playback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Playback {
    pub playing: Vec<PlaybackVoice>,
    pub mode: SoundboardMode,
}

impl Playback {
    pub fn idle(mode: SoundboardMode) -> Playback {
        Playback {
            playing: Vec::new(),
            mode,
        }
    }

    fn of(mixer: &Mixer, mode: SoundboardMode) -> Playback {
        Playback {
            playing: mixer
                .playback()
                .into_iter()
                .map(|voice| PlaybackVoice {
                    item_id: voice.item_id,
                    position_ms: voice.position_ms,
                    duration_ms: voice.duration_ms,
                    paused: voice.paused,
                })
                .collect(),
            mode,
        }
    }

    /// Same sounds, states and mode, wherever they are.
    fn same_voices(&self, other: &Playback) -> bool {
        let key = |voice: &PlaybackVoice| (voice.item_id.clone(), voice.duration_ms, voice.paused);
        self.mode == other.mode
            && self.playing.len() == other.playing.len()
            && self
                .playing
                .iter()
                .zip(&other.playing)
                .all(|(a, b)| key(a) == key(b))
    }
}

/// Publishes a change at once and, while a sound moves, its position every
/// [`PUBLISH_EVERY_MS`].
#[derive(Debug)]
pub struct PlaybackThrottle {
    last: Playback,
    last_at: Option<u64>,
}

impl PlaybackThrottle {
    pub fn new(mode: SoundboardMode) -> PlaybackThrottle {
        PlaybackThrottle {
            last: Playback::idle(mode),
            last_at: None,
        }
    }

    pub fn offer(&mut self, now_ms: u64, view: Playback) -> Option<Playback> {
        let changed = !self.last.same_voices(&view);
        let moving = view.playing.iter().any(|voice| !voice.paused);
        let due = moving
            && self
                .last_at
                .is_none_or(|at| now_ms >= at.saturating_add(PUBLISH_EVERY_MS));
        if !(changed || due) {
            return None;
        }
        self.last = view.clone();
        self.last_at = Some(now_ms);
        Some(view)
    }
}

/// The OS around the loop.
pub trait Io {
    /// Milliseconds on the ring's clock (the APO's unbiased interrupt time).
    fn now_ms(&self) -> u64;
    fn now_qpc(&self) -> u64;
    fn qpc_frequency(&self) -> u64;
    fn sleep(&mut self, duration: Duration);
    /// Gets the ring (when `mic`) and the headphones (when `monitor` gives
    /// their output) ready for the next tick, and closes what idles.
    fn prepare(&mut self, now_ms: u64, mic: bool, monitor: Option<Option<&str>>);
    /// The ring and the headphones [`Io::prepare`] got ready.
    fn io(&mut self) -> (Option<View<'_>>, Option<&mut dyn MonitorSink>);
    fn key_down(&self, key: ScanKey) -> bool;
    fn send_key(&mut self, key: ScanKey, down: bool);
}

/// The loop's own state.
struct Loop<'a, I: Io> {
    io: &'a mut I,
    core: Core,
    config: EngineConfig,
    /// The key this thread holds down.
    pressed: Option<ScanKey>,
    throttle: PlaybackThrottle,
}

impl<I: Io> Loop<'_, I> {
    /// Runs one command; `Err` carries the shutdown's answer.
    fn command(&mut self, command: Command) -> Result<(), Sender<()>> {
        match command {
            Command::Play {
                item_id,
                sound,
                gain,
            } => self.core.mixer().play_sound(&item_id, sound, gain),
            Command::Preview {
                item_id,
                sound,
                gain,
            } => self.core.preview().play_sound(&item_id, sound, gain),
            Command::Stop => {
                self.core.mixer().stop();
                self.core.preview().stop();
            }
            Command::PauseToggle => self.core.mixer().pause_toggle(),
            Command::Replay => {
                self.core.mixer().replay();
            }
            Command::Forget(item_ids) => {
                for item_id in item_ids {
                    self.core.mixer().forget(&item_id);
                }
            }
            Command::Configure(config) => {
                // Another key, or none: the one held goes up now.
                if config.ptt_key != self.config.ptt_key {
                    self.release_key();
                }
                self.core.set_settings(config.core.clone());
                self.config = config;
            }
            Command::AttachTap(writer) => self.core.attach_tap(writer),
            Command::Shutdown(reply) => return Err(reply),
        }
        Ok(())
    }

    fn release_key(&mut self) {
        if let Some(key) = self.pressed.take() {
            self.io.send_key(key, false);
        }
    }

    /// One tick; `true` while something is left to do.
    fn tick(&mut self, now_ms: u64) -> bool {
        // The headphones while the sounds go there, and for a preview (to
        // its last frame).
        let monitor = (self.config.monitor || self.core.preview_pending())
            .then_some(self.config.output_id.as_deref());
        self.io.prepare(now_ms, true, monitor);
        let now_qpc = self.io.now_qpc();
        // Only read while this thread holds nothing: its own press reads
        // down too.
        let user_holds =
            self.pressed.is_none() && self.config.ptt_key.is_some_and(|key| self.io.key_down(key));
        let (ring, monitor) = self.io.io();
        let report = self.core.tick(Tick {
            now_ms,
            now_qpc,
            ring,
            monitor,
            ptt_key_down: user_holds,
        });
        if let Some(trouble) = report.slot_trouble {
            log_slot_trouble(trouble);
        }
        match report.ptt {
            Some(PttAction::Press) => {
                if let Some(key) = self.config.ptt_key {
                    self.io.send_key(key, true);
                    self.pressed = Some(key);
                }
            }
            Some(PttAction::Release) => self.release_key(),
            None => {}
        }
        self.core.is_busy(now_ms)
    }

    fn shutdown(&mut self) {
        let now_ms = self.io.now_ms();
        let (ring, _) = self.io.io();
        // The voice unmuted, the producer idle: the APO passes the
        // microphone untouched at once.
        self.core.shutdown(ring, now_ms);
        self.release_key();
        self.io.prepare(now_ms, false, None);
    }
}

/// What the mixing thread tells the others about the sounds it sends to the
/// microphone.
#[derive(Debug, Default)]
pub struct Meter {
    /// Level in dBFS after the microphone gain (see
    /// [`Core::sound_level`]).
    pub level: Arc<LevelCell>,
    /// A sound is audible in the microphone, its linger included.
    pub audible: AtomicBool,
}

/// Says in `overlay.log` what keeps the microphones' slots from a new
/// microphone, once each time it changes.
fn log_slot_trouble(trouble: SlotTrouble) {
    let SlotTrouble { stuck_claims, full } = trouble;
    if stuck_claims > 0 {
        tracing::warn!(
            stuck_claims,
            full,
            "anneau du micro : prise de slot bloquée (APO arrêté en pleine prise, \
             libérée au prochain démarrage d'un flux micro)"
        );
    } else if full {
        tracing::warn!(
            "anneau du micro : tous les slots sont pris, un micro de plus ne reçoit pas \
             la soundboard"
        );
    } else {
        tracing::info!("anneau du micro : des slots sont de nouveau libres");
    }
}

/// The loop only polls its queue while a sound plays (it never waits for a
/// command then) or once no one can send; otherwise it blocks on it.
fn polls_commands(busy: bool, senders_gone: bool) -> bool {
    busy || senders_gone
}

/// The loop, until a shutdown, or the senders' end once idle (a sound
/// playing then finishes first).
pub fn run<I: Io>(
    io: &mut I,
    commands: &Receiver<Command>,
    config: EngineConfig,
    shared: &Mutex<Playback>,
    meter: &Meter,
    publish: &dyn Fn(Playback),
) {
    let mode = config.mode();
    let mut core = Core::new(config.core.clone(), io.qpc_frequency());
    core.share_sound_level(Arc::clone(&meter.level));
    let mut state = Loop {
        core,
        io,
        config,
        pressed: None,
        throttle: PlaybackThrottle::new(mode),
    };
    let mut busy = false;
    let mut senders_gone = false;
    loop {
        let first = if polls_commands(busy, senders_gone) {
            match commands.try_recv() {
                Ok(command) => Some(command),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    senders_gone = true;
                    None
                }
            }
        } else {
            match commands.recv_timeout(IDLE_WAIT) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    senders_gone = true;
                    None
                }
            }
        };
        let mut reply = None;
        for command in first.into_iter().chain(commands.try_iter()) {
            if let Err(answer) = state.command(command) {
                reply = Some(answer);
                break;
            }
        }
        if let Some(reply) = reply {
            state.shutdown();
            meter.audible.store(false, Ordering::Relaxed);
            reply.send(()).ok();
            return;
        }
        let now_ms = state.io.now_ms();
        if busy || state.core.is_busy(now_ms) {
            busy = state.tick(now_ms);
        } else {
            state.io.prepare(now_ms, false, None);
        }
        meter
            .audible
            .store(state.core.is_audible(), Ordering::Relaxed);
        let view = Playback::of(state.core.mixer_ref(), state.config.mode());
        *shared.lock().unwrap_or_else(PoisonError::into_inner) = view.clone();
        if let Some(view) = state.throttle.offer(now_ms, view) {
            publish(view);
        }
        if busy {
            state.io.sleep(TICK);
        } else if senders_gone {
            break;
        }
    }
    state.shutdown();
    meter.audible.store(false, Ordering::Relaxed);
}

/// The mixing thread and its queue.
pub struct Engine {
    commands: Sender<Command>,
    playback: Arc<Mutex<Playback>>,
    meter: Arc<Meter>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    /// Starts the thread; `make_io` runs on it (COM and MMCSS belong to the
    /// thread that uses them).
    pub fn start<I, F, P>(make_io: F, config: EngineConfig, publish: P) -> Result<Engine, String>
    where
        I: Io,
        F: FnOnce() -> I + Send + 'static,
        P: Fn(Playback) + Send + 'static,
    {
        let (commands, receiver) = mpsc::channel();
        let playback = Arc::new(Mutex::new(Playback::idle(config.mode())));
        let shared = Arc::clone(&playback);
        let meter = Arc::new(Meter::default());
        let shared_meter = Arc::clone(&meter);
        let thread = std::thread::Builder::new()
            .name("soundboard-mix".into())
            .spawn(move || {
                let mut io = make_io();
                run(&mut io, &receiver, config, &shared, &shared_meter, &publish);
            })
            .map_err(|error| error.to_string())?;
        Ok(Engine {
            commands,
            playback,
            meter,
            thread: Some(thread),
        })
    }

    /// Queues a command; `false` once the thread is gone.
    pub fn send(&self, command: Command) -> bool {
        self.commands.send(command).is_ok()
    }

    /// A way in for another thread (a sound fetched while it plays hands
    /// its feed over from its own thread); it stops working once the
    /// engine is shut down.
    pub fn commands(&self) -> Sender<Command> {
        self.commands.clone()
    }

    /// The playback as of the last loop.
    pub fn playback(&self) -> Playback {
        self.playback
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The level of the sounds sent to the microphone (dBFS, `None` when
    /// none is audible there).
    pub fn sound_level(&self) -> Arc<LevelCell> {
        Arc::clone(&self.meter.level)
    }

    /// A sound is audible in the microphone (its linger included).
    pub fn is_audible(&self) -> bool {
        self.meter.audible.load(Ordering::Relaxed)
    }

    /// Stops the thread: voice unmuted, key released, producer idle.
    pub fn shutdown(&mut self) {
        let (reply, answer) = mpsc::channel();
        if self.send(Command::Shutdown(reply)) && answer.recv_timeout(SHUTDOWN_WAIT).is_err() {
            tracing::warn!("le moteur de la soundboard ne s'est pas arrêté à temps");
            return;
        }
        if let Some(thread) = self.thread.take() {
            drop(thread.join());
        }
    }
}

/// No ring, no headphones, no key: the engine keeps time on the wall clock
/// (the tests, and the overlay elsewhere than on Windows).
pub struct NullIo {
    start: std::time::Instant,
}

impl NullIo {
    /// Its stamps are nanoseconds.
    pub const QPC_FREQUENCY: u64 = 1_000_000_000;

    pub fn new() -> NullIo {
        NullIo {
            start: std::time::Instant::now(),
        }
    }
}

impl Default for NullIo {
    fn default() -> NullIo {
        NullIo::new()
    }
}

impl Io for NullIo {
    fn now_ms(&self) -> u64 {
        // From 1: the ring's clock never reads 0.
        u64::try_from(self.start.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .saturating_add(1)
    }

    fn now_qpc(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn qpc_frequency(&self) -> u64 {
        NullIo::QPC_FREQUENCY
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn prepare(&mut self, _now_ms: u64, _mic: bool, _monitor: Option<Option<&str>>) {}

    fn io(&mut self) -> (Option<View<'_>>, Option<&mut dyn MonitorSink>) {
        (None, None)
    }

    fn key_down(&self, _key: ScanKey) -> bool {
        false
    }

    fn send_key(&mut self, _key: ScanKey, _down: bool) {}
}

#[cfg(windows)]
pub use windows_io::WinIo;

#[cfg(windows)]
mod windows_io {
    use std::time::Duration;

    use lc_audio::engine::MonitorSink;
    use lc_mic_ring::View;
    use lc_win_audio::keys::ScanKey;
    use lc_win_audio::{
        now_ms, qpc_frequency, qpc_now, HiResTimer, LinkError, MicLink, MmcssScope, MtaScope,
        RenderError, RenderStream,
    };

    use super::Io;
    use crate::soundboard::devices::{self, Devices, OpenError, Opened, MONITOR_LATENCY_MS};

    /// The headphones' stream; a failure closes it at the next prepare.
    pub struct RenderSink {
        stream: RenderStream,
        failed: bool,
    }

    impl MonitorSink for RenderSink {
        fn format(&self) -> (u32, usize) {
            self.stream.format()
        }

        fn writable(&mut self) -> usize {
            match self.stream.writable() {
                Ok(frames) => frames,
                Err(error) => {
                    self.fail(&error);
                    0
                }
            }
        }

        fn write(&mut self, interleaved: &[f32]) {
            if let Err(error) = self.stream.write(interleaved) {
                self.fail(&error);
            }
        }
    }

    impl devices::Sink for RenderSink {
        fn failed(&self) -> bool {
            self.failed
        }
    }

    impl RenderSink {
        fn fail(&mut self, error: &RenderError) {
            if !self.failed {
                tracing::info!(%error, "sortie de la soundboard perdue, réouverture");
            }
            self.failed = true;
        }
    }

    /// The APO's section and WASAPI.
    pub struct WinDevices;

    impl Devices for WinDevices {
        type Link = MicLink;
        type Sink = RenderSink;

        fn open_link(&mut self) -> Result<MicLink, OpenError> {
            MicLink::open().map_err(|error| match error {
                LinkError::NotFound => OpenError::NotFound,
                other => OpenError::Failed(format!("{other:?}")),
            })
        }

        fn view(link: &MicLink) -> View<'_> {
            link.view()
        }

        fn open_sink(&mut self, output: Option<&str>) -> Result<RenderSink, OpenError> {
            match RenderStream::open(output, MONITOR_LATENCY_MS) {
                Ok(stream) => Ok(RenderSink {
                    stream,
                    failed: false,
                }),
                Err(RenderError::NotFound) => Err(OpenError::NotFound),
                Err(error) => Err(OpenError::Failed(error.to_string())),
            }
        }

        fn chime_playing(&self) -> bool {
            crate::soundboard::mic_setup::test_sound_active()
        }
    }

    /// Windows: the APO's section, WASAPI, `SendInput`, QPC and MMCSS.
    pub struct WinIo {
        // Dropped first: the streams before COM.
        opened: Opened<WinDevices>,
        timer: Option<HiResTimer>,
        qpc_frequency: u64,
        _mmcss: Option<MmcssScope>,
        _mta: MtaScope,
    }

    impl WinIo {
        /// On the mixing thread.
        pub fn new() -> WinIo {
            let mta = MtaScope::enter();
            let mmcss = MmcssScope::enter()
                .map_err(|error| tracing::info!(%error, "MMCSS indisponible pour la soundboard"))
                .ok();
            let timer = HiResTimer::new()
                .map_err(|error| tracing::warn!(%error, "timer haute résolution indisponible"))
                .ok();
            WinIo {
                opened: Opened::new(WinDevices),
                timer,
                qpc_frequency: qpc_frequency(),
                _mmcss: mmcss,
                _mta: mta,
            }
        }
    }

    impl Default for WinIo {
        fn default() -> WinIo {
            WinIo::new()
        }
    }

    impl Io for WinIo {
        fn now_ms(&self) -> u64 {
            now_ms()
        }

        fn now_qpc(&self) -> u64 {
            qpc_now()
        }

        fn qpc_frequency(&self) -> u64 {
            self.qpc_frequency
        }

        fn sleep(&mut self, duration: Duration) {
            let slept = self
                .timer
                .as_ref()
                .is_some_and(|timer| timer.sleep(duration).is_ok());
            if !slept {
                std::thread::sleep(duration);
            }
        }

        fn prepare(&mut self, now_ms: u64, mic: bool, monitor: Option<Option<&str>>) {
            self.opened.prepare(now_ms, mic, monitor);
        }

        fn io(&mut self) -> (Option<View<'_>>, Option<&mut dyn MonitorSink>) {
            self.opened.io()
        }

        fn key_down(&self, key: ScanKey) -> bool {
            lc_win_audio::key_down(key)
        }

        fn send_key(&mut self, key: ScanKey, down: bool) {
            if let Err(error) = lc_win_audio::send_key(key, down) {
                tracing::warn!(%error, "touche du push-to-talk non envoyée");
            }
        }
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used)]
    mod tests {
        use std::time::Instant;

        use super::*;

        // Nothing here is heard or typed: the headphones only get silence,
        // and `send_key` is never called.

        const NOT_A_DEVICE: &str = "{0.0.0.00000000}.{not-a-device}";

        fn has_default_output() -> bool {
            lc_win_audio::render_devices()
                .unwrap()
                .iter()
                .any(|device| device.default)
        }

        #[test]
        fn the_clocks_are_the_rings_and_the_qpc() {
            let io = WinIo::new();
            let before = now_ms();
            let read = io.now_ms();
            assert!(before <= read && read <= now_ms());
            assert_eq!(io.qpc_frequency(), qpc_frequency());
            let before = qpc_now();
            let read = io.now_qpc();
            assert!(before <= read && read <= qpc_now());
        }

        #[test]
        fn a_tick_sleeps_about_its_two_milliseconds() {
            let mut io = WinIo::new();
            let start = Instant::now();
            for _ in 0..20 {
                io.sleep(Duration::from_millis(2));
            }
            let each = start.elapsed().as_secs_f64() / 20.0;
            assert!(each > 0.0019 && each < 0.010, "{each} s per 2 ms tick");
        }

        #[test]
        fn a_key_nobody_holds_reads_up() {
            let io = WinIo::new();
            let f24 = lc_win_audio::keys::scan_code("F24").unwrap();
            assert!(!io.key_down(f24));
        }

        #[test]
        fn a_missing_output_is_not_found_and_the_default_one_takes_silence() {
            let _com = MtaScope::enter();
            let mut devices = WinDevices;
            assert!(matches!(
                devices.open_sink(Some(NOT_A_DEVICE)),
                Err(OpenError::NotFound)
            ));
            // A machine without any output (the CI runner) has nothing more.
            let Ok(mut sink) = devices.open_sink(None) else {
                assert!(!has_default_output());
                return;
            };
            let (rate, channels) = sink.format();
            assert!((8_000..=384_000).contains(&rate) && channels >= 1);
            let first = sink.writable();
            assert!(first > 0);
            sink.write(&vec![0.0; first * channels]);
            assert!(sink.writable() < first, "queued");
            assert!(!devices::Sink::failed(&sink));
        }

        #[test]
        fn the_ring_is_there_or_not_found() {
            let _com = MtaScope::enter();
            // Found only when an application has a microphone with the APO
            // open; never an error otherwise.
            match WinDevices.open_link() {
                Ok(link) => drop(WinDevices::view(&link)),
                Err(error) => assert_eq!(error, OpenError::NotFound),
            }
        }

        #[test]
        fn the_headphones_are_handed_out_only_while_wanted() {
            let mut io = WinIo::new();
            let now = io.now_ms();
            // The chosen output is gone: the default one stands in.
            io.prepare(now, false, Some(Some(NOT_A_DEVICE)));
            assert_eq!(io.io().1.is_some(), has_default_output());
            io.prepare(now + 10, false, None);
            let (ring, headphones) = io.io();
            assert!(ring.is_none() && headphones.is_none());
        }
    }
}

#[cfg(test)]
mod tests {
    use lc_audio::decode::Clip;
    use lc_mic_ring::{process_block, snapshot, OwnedRing, Reader};

    use super::*;

    /// A fake OS: a clock that sleeping moves, a ring with a 48 kHz reader
    /// fed every 10 ms, headphones that take 480 frames every 10 ms, and a
    /// keyboard that records the keys sent.
    struct FakeIo {
        now: u64,
        ring: Option<OwnedRing>,
        reader: Option<Reader>,
        next_block: u64,
        headphones: FakeHeadphones,
        monitor_open: bool,
        opened: Vec<(u64, bool, bool)>,
        keys: Arc<Mutex<Vec<(ScanKey, bool)>>>,
        user_holds: bool,
        mic_samples: Arc<Mutex<Vec<f32>>>,
    }

    struct FakeHeadphones {
        due: usize,
        written: Arc<Mutex<Vec<f32>>>,
    }

    impl MonitorSink for FakeHeadphones {
        fn format(&self) -> (u32, usize) {
            (48_000, 2)
        }
        fn writable(&mut self) -> usize {
            std::mem::take(&mut self.due)
        }
        fn write(&mut self, interleaved: &[f32]) {
            self.written.lock().unwrap().extend_from_slice(interleaved);
        }
    }

    impl FakeIo {
        fn new(with_mic: bool) -> FakeIo {
            let ring = with_mic.then(OwnedRing::new);
            let reader = ring
                .as_ref()
                .map(|ring| Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap());
            FakeIo {
                now: 1,
                ring,
                reader,
                next_block: 1,
                headphones: FakeHeadphones {
                    due: 0,
                    written: Arc::new(Mutex::new(Vec::new())),
                },
                monitor_open: false,
                opened: Vec::new(),
                keys: Arc::new(Mutex::new(Vec::new())),
                user_holds: false,
                mic_samples: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl Io for FakeIo {
        fn now_ms(&self) -> u64 {
            self.now
        }
        fn now_qpc(&self) -> u64 {
            self.now * 10_000
        }
        fn qpc_frequency(&self) -> u64 {
            10_000_000
        }
        fn sleep(&mut self, duration: Duration) {
            self.now += duration.as_millis() as u64;
            // The APO and the headphones pull every 10 ms.
            while self.next_block <= self.now {
                if let (Some(ring), Some(reader)) = (self.ring.as_ref(), self.reader.as_mut()) {
                    let mut buf = vec![0.0f32; 480];
                    process_block(&ring.view(), reader, self.next_block, &mut buf);
                    self.mic_samples.lock().unwrap().extend_from_slice(&buf);
                }
                self.headphones.due += 480;
                self.next_block += 10;
            }
        }
        fn prepare(&mut self, now_ms: u64, mic: bool, monitor: Option<Option<&str>>) {
            self.monitor_open = monitor.is_some();
            self.opened.push((now_ms, mic, monitor.is_some()));
        }
        fn io(&mut self) -> (Option<View<'_>>, Option<&mut dyn MonitorSink>) {
            let monitor = self
                .monitor_open
                .then_some(&mut self.headphones as &mut dyn MonitorSink);
            (self.ring.as_ref().map(OwnedRing::view), monitor)
        }
        fn key_down(&self, _key: ScanKey) -> bool {
            self.user_holds
        }
        fn send_key(&mut self, key: ScanKey, down: bool) {
            self.keys.lock().unwrap().push((key, down));
        }
    }

    fn clip(ms: usize, level: f32) -> Sound {
        Sound::Clip(Arc::new(Clip::from_stereo(vec![level; ms * 48 * 2])))
    }

    fn config(settings: SoundboardSettings) -> EngineConfig {
        EngineConfig::from_settings(&settings, SOUND_MIC_LUFS)
    }

    /// Runs the loop on `io` until the commands run out and it idles.
    fn drive(
        io: &mut FakeIo,
        settings: SoundboardSettings,
        commands: Vec<Command>,
    ) -> Vec<Playback> {
        let (sender, receiver) = mpsc::channel();
        for command in commands {
            sender.send(command).unwrap();
        }
        drop(sender);
        let published = Mutex::new(Vec::new());
        let shared = Mutex::new(Playback::idle(SoundboardMode::Cut));
        run(
            io,
            &receiver,
            config(settings),
            &shared,
            &Meter::default(),
            &|view| {
                published.lock().unwrap().push(view);
            },
        );
        published.into_inner().unwrap()
    }

    fn voice(voice_lufs: Option<f32>, offset_db: i32) -> SoundboardSettings {
        SoundboardSettings {
            mic_mode: MicLevelMode::Voice,
            voice_lufs,
            mic_offset_db: offset_db,
            ..SoundboardSettings::default()
        }
    }

    fn fixed(voice_lufs: Option<f32>, gain_db: Option<i32>) -> SoundboardSettings {
        SoundboardSettings {
            mic_mode: MicLevelMode::Fixed,
            voice_lufs,
            mic_gain_db: gain_db,
            ..SoundboardSettings::default()
        }
    }

    fn assert_db(actual: Option<f32>, expected: f32) {
        let actual = actual.expect("a gain, not muted");
        assert!(
            (actual - expected).abs() < 1e-4,
            "{actual} dB, expected {expected} dB"
        );
    }

    #[test]
    fn voice_mode_without_voice_is_0_db() {
        for offset in [-20, 0, 6, 12] {
            assert_db(mic_gain_db(&voice(None, offset), -18.0), 0.0);
        }
    }

    #[test]
    fn voice_mode_follows_the_voice() {
        // A voice of -24 LUFS and sounds that reach the microphone at
        // -19.5: the sounds come down 4.5 dB to sit at the voice.
        assert_db(mic_gain_db(&voice(Some(-24.0), 0), -19.5), -4.5);
        // The offset puts them that much over it.
        assert_db(mic_gain_db(&voice(Some(-24.0), 6), -19.5), 1.5);
        assert_db(mic_gain_db(&voice(Some(-24.0), -10), -19.5), -14.5);
        // Louder sounds come down further.
        assert_db(mic_gain_db(&voice(Some(-24.0), 0), -12.0), -12.0);
    }

    #[test]
    fn voice_mode_is_capped_at_12_db() {
        assert_db(mic_gain_db(&voice(Some(-5.0), 12), -21.0), 12.0);
        // Just under the cap is left alone.
        assert_db(mic_gain_db(&voice(Some(-21.0), 11), -21.0), 11.0);
        // Even with very quiet sounds.
        assert_db(mic_gain_db(&voice(Some(-10.0), 0), -40.0), 12.0);
    }

    #[test]
    fn fixed_mode_ignores_the_voice() {
        assert_db(mic_gain_db(&fixed(Some(-40.0), Some(-6)), -21.0), -6.0);
        assert_db(mic_gain_db(&fixed(None, Some(12)), -10.0), 12.0);
        assert_eq!(mic_gain_db(&fixed(Some(-24.0), None), -21.0), None);
        let muted = EngineConfig::from_settings(&fixed(Some(-24.0), None), -21.0);
        assert_eq!(muted.core.mic_gain, 0.0);
    }

    #[test]
    fn db_to_gain_is_linear_and_none_is_silence() {
        assert_eq!(db_to_gain(Some(0.0)), 1.0);
        assert!((db_to_gain(Some(12.0)) - 3.981_071_7).abs() < 1e-4);
        assert!((db_to_gain(Some(-6.0)) - 0.501_187_2).abs() < 1e-4);
        assert_eq!(db_to_gain(None), 0.0);
    }

    #[test]
    fn the_microphone_gain_follows_the_sound_reference() {
        // The same voice against two references: the gain moves with it.
        let settings = voice(Some(-24.0), 0);
        let quiet = EngineConfig::from_settings(&settings, -18.0);
        assert!((quiet.core.mic_gain - 0.501_187_2).abs() < 1e-4);
        let loud = EngineConfig::from_settings(&settings, -30.0);
        assert!((loud.core.mic_gain - 1.995_262_3).abs() < 1e-4);
        // The headphones do not follow the voice.
        assert_eq!(quiet.core.monitor_gain, 1.0);
        assert_eq!(loud.core.monitor_gain, 1.0);
    }

    #[test]
    fn a_preview_is_heard_at_0_db_when_the_headphones_are_muted() {
        // Muted headphones silence the sounds there, not the previews: the
        // settings' « ▶ Jouer » is still heard, at 0 dB.
        let muted = SoundboardSettings {
            monitor_gain_db: None,
            ..SoundboardSettings::default()
        };
        let config = EngineConfig::from_settings(&muted, SOUND_MIC_LUFS);
        assert_eq!(config.core.monitor_gain, 0.0);
        assert_eq!(config.core.preview_gain, 1.0);
        // Otherwise a preview plays at the headphones' gain.
        for db in [-6, 0, 6] {
            let config = EngineConfig::from_settings(
                &SoundboardSettings {
                    monitor_gain_db: Some(db),
                    ..SoundboardSettings::default()
                },
                SOUND_MIC_LUFS,
            );
            assert_eq!(
                config.core.preview_gain, config.core.monitor_gain,
                "{db} dB"
            );
            assert_eq!(config.core.preview_gain, db_to_gain(Some(db as f32)));
        }
    }

    #[test]
    fn the_sound_reference_is_the_median_of_the_measured_sounds() {
        assert_eq!(sound_reference(&[]), SOUND_MIC_LUFS);
        assert_eq!(sound_reference(&[-18.0, -21.0, -24.0]), -21.0);
        assert_eq!(sound_reference(&[-24.0, -18.0, -21.0]), -21.0);
        assert_eq!(sound_reference(&[-18.0, -21.0]), -19.5);
        assert_eq!(sound_reference(&[-30.0]), -30.0);
        // One loud outlier does not drag it.
        assert_eq!(sound_reference(&[-21.0, -20.0, -3.0]), -20.0);
    }

    #[test]
    fn only_a_reference_move_of_half_a_db_reconfigures() {
        assert!(!reference_moved(-21.0, -21.0));
        assert!(!reference_moved(-21.0, -20.75));
        assert!(!reference_moved(-21.0, -21.25));
        assert!(reference_moved(-21.0, -20.5));
        assert!(reference_moved(-21.0, -21.5));
        assert!(reference_moved(-21.0, -9.7));
    }

    #[test]
    fn the_settings_become_the_engines() {
        let settings = SoundboardSettings {
            output_id: Some("out".into()),
            monitor: false,
            mic_mode: MicLevelMode::Fixed,
            mic_gain_db: Some(6),
            monitor_gain_db: Some(-6),
            mode: SoundboardMode::Overlap,
            mute_voice: true,
            push_to_talk: true,
            push_to_talk_key: Some("KeyV".into()),
            push_to_talk_release_ms: 250,
            ..SoundboardSettings::default()
        };
        let config = EngineConfig::from_settings(&settings, SOUND_MIC_LUFS);
        assert_eq!(config.core.mode, Mode::Overlap);
        // The board is told the mode it chose.
        assert_eq!(config.mode(), SoundboardMode::Overlap);
        let cut = EngineConfig::from_settings(&SoundboardSettings::default(), SOUND_MIC_LUFS);
        assert_eq!(
            (cut.core.mode, cut.mode()),
            (Mode::Cut, SoundboardMode::Cut)
        );
        assert!((config.core.mic_gain - 1.995_262_3).abs() < 1e-4);
        assert!((config.core.monitor_gain - 0.501_187_2).abs() < 1e-4);
        assert!(config.core.mute_voice && config.core.ptt);
        assert_eq!(config.core.ptt_release_ms, 250);
        assert_eq!(config.ptt_key, lc_win_audio::keys::scan_code("KeyV"));
        assert!(!config.monitor);
        assert_eq!(config.output_id.as_deref(), Some("out"));
        // No key, or push-to-talk off: nothing is pressed.
        for (push_to_talk, key) in [(true, None), (false, Some("KeyV".to_string()))] {
            let config = EngineConfig::from_settings(
                &SoundboardSettings {
                    push_to_talk,
                    push_to_talk_key: key,
                    ..SoundboardSettings::default()
                },
                SOUND_MIC_LUFS,
            );
            assert!(!config.core.ptt);
            assert_eq!(config.ptt_key, None);
        }
    }

    #[test]
    fn the_sound_level_is_the_cell_the_mixing_loop_writes() {
        let mut engine = Engine::start(
            NullIo::new,
            config(SoundboardSettings::default()),
            |_playback| {},
        )
        .unwrap();
        // `run` hands this cell to its core, which writes the level there.
        engine.meter.level.store(Some(-9.5));
        assert_eq!(engine.sound_level().load(), Some(-9.5));
        engine.shutdown();
    }

    #[test]
    fn a_sound_reaches_the_microphone_and_the_headphones_then_the_loop_idles() {
        let mut io = FakeIo::new(true);
        let mic = Arc::clone(&io.mic_samples);
        let headphones = Arc::clone(&io.headphones.written);
        let published = drive(
            &mut io,
            SoundboardSettings::default(),
            vec![Command::Play {
                item_id: "a".into(),
                sound: clip(200, 0.25),
                gain: 1.0,
            }],
        );
        let mic = mic.lock().unwrap();
        let loud = mic
            .iter()
            .filter(|sample| (**sample - 0.25).abs() < 1e-3)
            .count();
        // 200 ms of sound at 48 kHz, minus the fades.
        assert!(
            (9_000..=9_700).contains(&loud),
            "{loud} samples in the microphone"
        );
        let headphones = headphones.lock().unwrap();
        let loud = headphones
            .iter()
            .filter(|sample| (**sample - 0.25).abs() < 1e-3)
            .count();
        assert!(
            (18_000..=19_400).contains(&loud),
            "{loud} samples in the headphones"
        );
        // Published: the start, the positions, the end.
        assert_eq!(published.first().map(|view| view.playing.len()), Some(1));
        assert_eq!(published.last(), Some(&Playback::idle(SoundboardMode::Cut)));
        assert!((2..=4).contains(&published.len()), "{published:?}");
        // Idle at the end, with the producer told so.
        let view = io.ring.as_ref().unwrap().view();
        assert!(!snapshot(&view, io.now).readers.iter().any(|r| r.playing));
        assert!(io.now < 400, "the loop ticked until {} ms", io.now);
        assert!(io.keys.lock().unwrap().is_empty(), "push-to-talk is off");
    }

    #[test]
    fn a_preview_reaches_the_headphones_only_even_unmonitored() {
        let mut io = FakeIo::new(true);
        let mic = Arc::clone(&io.mic_samples);
        let headphones = Arc::clone(&io.headphones.written);
        let keys = Arc::clone(&io.keys);
        let settings = SoundboardSettings {
            monitor: false,
            mute_voice: true,
            push_to_talk: true,
            push_to_talk_key: Some("F13".into()),
            ..SoundboardSettings::default()
        };
        let published = drive(
            &mut io,
            settings,
            vec![Command::Preview {
                item_id: "a".into(),
                sound: clip(200, 0.25),
                gain: 1.0,
            }],
        );
        let mic = mic.lock().unwrap();
        assert!(
            mic.iter().all(|sample| *sample == 0.0),
            "the preview reached the microphone"
        );
        let headphones = headphones.lock().unwrap();
        let loud = headphones
            .iter()
            .filter(|sample| (**sample - 0.25).abs() < 1e-3)
            .count();
        assert!(
            (18_000..=19_400).contains(&loud),
            "{loud} samples in the headphones"
        );
        // The headphones were opened for it, monitoring off; let go after.
        let (last, ticks) = io.opened.split_last().unwrap();
        assert!(!ticks.is_empty() && ticks.iter().all(|(_, _, monitor)| *monitor));
        assert!(!last.2);
        assert!(keys.lock().unwrap().is_empty(), "push-to-talk pressed");
        let view = io.ring.as_ref().unwrap().view();
        let state = snapshot(&view, io.now);
        assert!(!state.voice_muted && !state.readers.iter().any(|reader| reader.playing));
        // Not a sound of the board: the board's playback never shows it.
        assert!(published.iter().all(|view| view.playing.is_empty()));
        assert!(io.now < 400, "the loop ticked until {} ms", io.now);
    }

    #[test]
    fn an_unmonitored_preview_is_heard_to_its_last_frame() {
        // Monitoring on or off, the headphones get the same preview: the
        // end still queued when it stops playing goes out too.
        let heard = |monitor: bool| {
            let mut io = FakeIo::new(true);
            let headphones = Arc::clone(&io.headphones.written);
            drive(
                &mut io,
                SoundboardSettings {
                    monitor,
                    ..SoundboardSettings::default()
                },
                vec![Command::Preview {
                    item_id: "a".into(),
                    sound: clip(203, 0.25),
                    gain: 1.0,
                }],
            );
            let loud = headphones
                .lock()
                .unwrap()
                .iter()
                .filter(|sample| (**sample - 0.25).abs() < 1e-3)
                .count();
            loud
        };
        let (on, off) = (heard(true), heard(false));
        assert!(on >= 203 * 48 * 2 - 10, "{on} samples monitored");
        assert_eq!(off, on, "unmonitored, the end of the preview is lost");
    }

    #[test]
    fn a_stop_also_stops_the_preview() {
        let mut io = FakeIo::new(false);
        let headphones = Arc::clone(&io.headphones.written);
        drive(
            &mut io,
            SoundboardSettings::default(),
            vec![
                Command::Preview {
                    item_id: "a".into(),
                    sound: clip(5_000, 0.25),
                    gain: 1.0,
                },
                Command::Stop,
            ],
        );
        assert!(io.now < 200, "the preview played on to {} ms", io.now);
        let loud = headphones
            .lock()
            .unwrap()
            .iter()
            .filter(|sample| (**sample - 0.25).abs() < 1e-3)
            .count();
        // Its 5 ms fade out, no more.
        assert!(loud < 10, "{loud} samples of the preview after the stop");
    }

    #[test]
    fn the_monitoring_setting_reaches_the_core() {
        let on = config(SoundboardSettings::default());
        assert!(on.monitor && on.core.monitor);
        let off = config(SoundboardSettings {
            monitor: false,
            ..SoundboardSettings::default()
        });
        assert!(!off.monitor && !off.core.monitor);
    }

    #[test]
    fn a_claim_stuck_in_the_ring_is_logged_once() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let folder = tempfile::tempdir().unwrap();
        let log = crate::logfile::LogHandle::open(folder.path().to_path_buf());
        let subscriber = tracing_subscriber::registry().with(crate::logfile::layer(log));
        let mut io = FakeIo::new(true);
        // An APO stopped in the middle of its claim of slot 1 (its lease
        // still says so); the overlay's reader holds slot 0.
        let leases: Vec<usize> = lc_mic_ring::header_layout()
            .iter()
            .enumerate()
            .filter(|(_, (name, _))| *name == "lease")
            .map(|(index, _)| index)
            .collect();
        io.ring.as_ref().unwrap().view().fields()[leases[1]].store(0xdead << 32 | 1 << 31 | 7);
        tracing::subscriber::with_default(subscriber, || {
            drive(
                &mut io,
                SoundboardSettings::default(),
                vec![Command::Play {
                    item_id: "a".into(),
                    sound: clip(2_500, 0.25),
                    gain: 1.0,
                }],
            );
        });
        // No file at all: nothing was logged.
        let text = std::fs::read_to_string(folder.path().join(crate::logfile::LOG_FILE_NAME))
            .unwrap_or_default();
        let told = text
            .lines()
            .filter(|line| line.contains("prise de slot bloquée"))
            .count();
        assert_eq!(told, 1, "the stuck claim is not logged once:\n{text}");
    }

    #[test]
    fn each_slot_trouble_gets_its_own_line() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let folder = tempfile::tempdir().unwrap();
        let log = crate::logfile::LogHandle::open(folder.path().to_path_buf());
        let subscriber = tracing_subscriber::registry().with(crate::logfile::layer(log));
        tracing::subscriber::with_default(subscriber, || {
            log_slot_trouble(SlotTrouble {
                stuck_claims: 0,
                full: true,
            });
            log_slot_trouble(SlotTrouble::default());
        });
        let text = std::fs::read_to_string(folder.path().join(crate::logfile::LOG_FILE_NAME))
            .unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].contains("WARN") && lines[0].contains("tous les slots sont pris"));
        assert!(lines[1].contains("INFO") && lines[1].contains("de nouveau libres"));
        assert!(!text.contains("bloquée"), "no claim is stuck:\n{text}");
    }

    #[test]
    fn positions_are_published_ten_times_a_second_and_changes_at_once() {
        let mut throttle = PlaybackThrottle::new(SoundboardMode::Cut);
        let voice = |position_ms, paused| Playback {
            playing: vec![PlaybackVoice {
                item_id: "a".into(),
                position_ms,
                duration_ms: 1_000,
                paused,
            }],
            mode: SoundboardMode::Cut,
        };
        assert!(throttle
            .offer(0, Playback::idle(SoundboardMode::Cut))
            .is_none());
        assert!(throttle.offer(0, voice(0, false)).is_some(), "a start");
        assert!(throttle.offer(50, voice(50, false)).is_none());
        assert!(throttle.offer(99, voice(99, false)).is_none());
        assert!(
            throttle.offer(100, voice(100, false)).is_some(),
            "100 ms on"
        );
        assert!(throttle.offer(120, voice(120, true)).is_some(), "a pause");
        assert!(
            throttle.offer(900, voice(120, true)).is_none(),
            "paused: still"
        );
        assert!(throttle.offer(901, voice(120, false)).is_some(), "a resume");
        let overlap = Playback {
            mode: SoundboardMode::Overlap,
            ..voice(130, false)
        };
        assert!(throttle.offer(905, overlap).is_some(), "the mode");
        assert!(
            throttle
                .offer(906, Playback::idle(SoundboardMode::Overlap))
                .is_some(),
            "the end"
        );
        assert!(throttle
            .offer(5_000, Playback::idle(SoundboardMode::Overlap))
            .is_none());
    }

    #[test]
    fn push_to_talk_holds_the_key_through_the_sound_and_its_delay() {
        let mut io = FakeIo::new(true);
        let keys = Arc::clone(&io.keys);
        let mic = Arc::clone(&io.mic_samples);
        let settings = SoundboardSettings {
            push_to_talk: true,
            push_to_talk_key: Some("F13".into()),
            push_to_talk_release_ms: 100,
            ..SoundboardSettings::default()
        };
        drive(
            &mut io,
            settings,
            vec![Command::Play {
                item_id: "a".into(),
                sound: clip(50, 0.1),
                gain: 1.0,
            }],
        );
        let f13 = lc_win_audio::keys::scan_code("F13").unwrap();
        assert_eq!(*keys.lock().unwrap(), [(f13, true), (f13, false)]);
        // The APO reads 480 samples every 10 ms from 1 ms: the sound's end
        // in the microphone, then the loop ran until the release.
        let mic = mic.lock().unwrap();
        let last = mic.iter().rposition(|sample| *sample > 0.05).unwrap();
        let end_ms = 1 + (last as u64 + 1) / 48;
        assert!(
            (45..=70).contains(&end_ms),
            "the sound ended at {end_ms} ms"
        );
        let released = io.now;
        assert!(
            released + 5 >= end_ms + 100 && released <= end_ms + 160,
            "released at {released} ms for a sound ending at {end_ms} ms"
        );
    }

    #[test]
    fn a_key_the_user_holds_is_left_to_them() {
        let mut io = FakeIo::new(true);
        io.user_holds = true;
        let keys = Arc::clone(&io.keys);
        let settings = SoundboardSettings {
            push_to_talk: true,
            push_to_talk_key: Some("F13".into()),
            ..SoundboardSettings::default()
        };
        drive(
            &mut io,
            settings,
            vec![Command::Play {
                item_id: "a".into(),
                sound: clip(50, 0.1),
                gain: 1.0,
            }],
        );
        assert!(keys.lock().unwrap().is_empty());
    }

    #[test]
    fn a_shutdown_mid_sound_unmutes_releases_and_answers() {
        let mut io = FakeIo::new(true);
        let keys = Arc::clone(&io.keys);
        let (sender, receiver) = mpsc::channel();
        let settings = SoundboardSettings {
            push_to_talk: true,
            push_to_talk_key: Some("F13".into()),
            mute_voice: true,
            ..SoundboardSettings::default()
        };
        sender
            .send(Command::Play {
                item_id: "a".into(),
                sound: clip(5_000, 0.1),
                gain: 1.0,
            })
            .unwrap();
        let (reply, answer) = mpsc::channel();
        let mut mid_sound = ShutdownMidSound {
            io: &mut io,
            shutdown: Some((sender, reply)),
            sent_at: None,
        };
        let shared = Mutex::new(Playback::idle(SoundboardMode::Cut));
        run(
            &mut mid_sound,
            &receiver,
            config(settings),
            &shared,
            &Meter::default(),
            &|_view| {},
        );
        let sent_at = mid_sound.sent_at.expect("the shutdown went out mid-sound");
        answer.try_recv().expect("the loop answered the shutdown");
        // Read on the loop's next pass: no tick after it.
        assert_eq!(io.now, sent_at);
        let f13 = lc_win_audio::keys::scan_code("F13").unwrap();
        assert_eq!(*keys.lock().unwrap(), [(f13, true), (f13, false)]);
        let view = io.ring.as_ref().unwrap().view();
        let state = snapshot(&view, io.now);
        assert!(!state.voice_muted, "the voice is back");
        assert!(!state.readers.iter().any(|r| r.playing));
        assert!(!io.opened.last().unwrap().1, "the ring is let go");
    }

    /// [`FakeIo`] that queues a shutdown between two ticks once the sound
    /// plays: key pressed, voice muted, producer playing.
    struct ShutdownMidSound<'a> {
        io: &'a mut FakeIo,
        shutdown: Option<(Sender<Command>, Sender<()>)>,
        /// Fake time the shutdown was queued at.
        sent_at: Option<u64>,
    }

    impl Io for ShutdownMidSound<'_> {
        fn now_ms(&self) -> u64 {
            self.io.now_ms()
        }
        fn now_qpc(&self) -> u64 {
            self.io.now_qpc()
        }
        fn qpc_frequency(&self) -> u64 {
            self.io.qpc_frequency()
        }
        fn sleep(&mut self, duration: Duration) {
            self.io.sleep(duration);
            let pressed = self.io.keys.lock().unwrap().iter().any(|(_, down)| *down);
            let ring = self.io.ring.as_ref().unwrap();
            let state = snapshot(&ring.view(), self.io.now);
            if pressed && state.voice_muted && state.readers.iter().any(|reader| reader.playing) {
                if let Some((sender, reply)) = self.shutdown.take() {
                    sender.send(Command::Shutdown(reply)).unwrap();
                    self.sent_at = Some(self.io.now);
                }
            }
        }
        fn prepare(&mut self, now_ms: u64, mic: bool, monitor: Option<Option<&str>>) {
            if !mic {
                // Idle without the shutdown sent: the loop may end, and the
                // test fail instead of waiting forever.
                self.shutdown = None;
            }
            self.io.prepare(now_ms, mic, monitor);
        }
        fn io(&mut self) -> (Option<View<'_>>, Option<&mut dyn MonitorSink>) {
            self.io.io()
        }
        fn key_down(&self, key: ScanKey) -> bool {
            self.io.key_down(key)
        }
        fn send_key(&mut self, key: ScanKey, down: bool) {
            self.io.send_key(key, down);
        }
    }

    #[test]
    fn a_new_push_to_talk_key_lets_the_held_one_go() {
        let mut io = FakeIo::new(false);
        let keys = Arc::clone(&io.keys);
        let ptt = |code: &str| {
            config(SoundboardSettings {
                push_to_talk: true,
                push_to_talk_key: Some(code.into()),
                ..SoundboardSettings::default()
            })
        };
        let held = lc_win_audio::keys::scan_code("KeyV").unwrap();
        let start = ptt("KeyV");
        let frequency = io.qpc_frequency();
        let mut state = Loop {
            core: Core::new(start.core.clone(), frequency),
            io: &mut io,
            config: start,
            pressed: Some(held),
            throttle: PlaybackThrottle::new(SoundboardMode::Cut),
        };
        // The same key again: still held.
        assert!(state.command(Command::Configure(ptt("KeyV"))).is_ok());
        assert_eq!(state.pressed, Some(held));
        assert!(keys.lock().unwrap().is_empty());
        // Another key: the one held goes up now.
        assert!(state.command(Command::Configure(ptt("F14"))).is_ok());
        assert_eq!(state.pressed, None);
        assert_eq!(*keys.lock().unwrap(), [(held, false)]);
    }

    #[test]
    fn the_loop_waits_for_commands_only_when_idle_and_listened_to() {
        assert!(!polls_commands(false, false), "idle: it waits");
        assert!(polls_commands(true, false), "a sound plays");
        assert!(polls_commands(false, true), "no one sends any more");
        assert!(polls_commands(true, true));
    }

    #[test]
    fn the_null_io_keeps_wall_time_and_presses_nothing() {
        let mut io = NullIo::new();
        let (ms, qpc) = (io.now_ms(), io.now_qpc());
        assert!(ms >= 1, "the ring's clock never reads 0");
        io.sleep(Duration::from_millis(20));
        assert!(io.now_ms() >= ms + 20, "{} then {}", ms, io.now_ms());
        let ticks = 20 * io.qpc_frequency() / 1_000;
        assert!(io.now_qpc() >= qpc + ticks, "{} then {}", qpc, io.now_qpc());
        assert_eq!(io.qpc_frequency(), NullIo::QPC_FREQUENCY);
        let key = lc_win_audio::keys::scan_code("KeyV").unwrap();
        assert!(!io.key_down(key));
    }

    #[test]
    fn commands_reach_the_mixer_and_a_new_key_releases_the_old() {
        let mut io = FakeIo::new(false);
        let keys = Arc::clone(&io.keys);
        let ptt = |code: &str| SoundboardSettings {
            push_to_talk: true,
            push_to_talk_key: Some(code.into()),
            ..SoundboardSettings::default()
        };
        let published = drive(
            &mut io,
            ptt("F13"),
            vec![
                Command::Play {
                    item_id: "a".into(),
                    sound: clip(2_000, 0.1),
                    gain: 1.0,
                },
                Command::Play {
                    item_id: "b".into(),
                    sound: clip(2_000, 0.1),
                    gain: 1.0,
                },
                // Cut: b replaced a; b leaves the soundboard.
                Command::Forget(vec!["b".into()]),
                Command::Play {
                    item_id: "c".into(),
                    sound: clip(30, 0.1),
                    gain: 1.0,
                },
                Command::PauseToggle,
                Command::PauseToggle,
                Command::Configure(config(ptt("F14"))),
                Command::Stop,
                Command::Replay,
            ],
        );
        // Every command ran before the first tick: c replayed alone.
        assert_eq!(published[0].playing.len(), 1, "{published:?}");
        assert_eq!(published[0].playing[0].item_id, "c");
        let f14 = lc_win_audio::keys::scan_code("F14").unwrap();
        assert_eq!(*keys.lock().unwrap(), [(f14, true), (f14, false)]);
        // Without a microphone the headphones set the pace.
        assert!(io.now < 1_000, "{} ms", io.now);
        // Every tick wants both; the end lets both go.
        let (last, ticks) = io.opened.split_last().unwrap();
        assert!(ticks.iter().all(|(_, mic, monitor)| *mic && *monitor));
        assert!(!last.1 && !last.2);
    }

    #[test]
    fn an_idle_loop_opens_nothing_and_stops_with_its_senders() {
        let mut io = FakeIo::new(true);
        let published = drive(&mut io, SoundboardSettings::default(), Vec::new());
        assert!(published.is_empty());
        assert_eq!(io.now, 1, "no tick");
        assert!(io.opened.iter().all(|(_, mic, monitor)| !mic && !monitor));
        let view = io.ring.as_ref().unwrap().view();
        assert!(!snapshot(&view, 1).readers.iter().any(|r| r.playing));
    }

    /// What the board waits on when it presses pause or play: the engine
    /// must publish the new state within a beat of the command, not at the
    /// next position push (and not after the idle wait).
    #[test]
    fn a_pause_and_a_resume_reach_the_board_within_a_beat() {
        use std::time::Instant;

        let (sender, published) = mpsc::channel();
        let mut engine = Engine::start(
            NullIo::new,
            config(SoundboardSettings::default()),
            move |view| {
                sender.send((Instant::now(), view)).ok();
            },
        )
        .unwrap();
        assert!(engine.send(Command::Play {
            item_id: "a".into(),
            sound: clip(5_000, 0.1),
            gain: 1.0,
        }));
        let (_, start) = published
            .recv_timeout(Duration::from_secs(2))
            .expect("the start is published");
        assert!(!start.playing[0].paused);
        for paused in [true, false] {
            let sent = Instant::now();
            assert!(engine.send(Command::PauseToggle));
            // Position pushes of the sound still moving come first.
            let at = loop {
                let (at, view) = published
                    .recv_timeout(Duration::from_secs(2))
                    .expect("the new state is published");
                if view.playing[0].paused == paused {
                    break at;
                }
            };
            let delay = at.duration_since(sent);
            println!("paused={paused}: {delay:?} between the command and the event");
            assert!(
                delay < Duration::from_millis(50),
                "paused={paused}: {delay:?} between the command and the event"
            );
        }
        engine.shutdown();
    }

    #[test]
    fn the_engine_thread_answers_and_stops() {
        let published = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&published);
        let mut engine = Engine::start(
            || FakeIo::new(false),
            config(SoundboardSettings::default()),
            move |view| sink.lock().unwrap().push(view),
        )
        .unwrap();
        assert_eq!(engine.playback(), Playback::idle(SoundboardMode::Cut));
        assert!(engine.send(Command::Stop));
        engine.shutdown();
        assert!(!engine.send(Command::Stop), "the thread is gone");
        engine.shutdown();
    }
}
