//! The level meter of the soundboard settings: for at most
//! [`METER_TIMEOUT_MS`] after `soundboard_meter_start`, the overlay holds
//! the microphone open (a capture stream it empties every
//! [`DRAIN_PERIOD`], reading nothing of it) so that the APO's tap carries
//! the user's voice to the voice thread while the board shows the levels.
//!
//! - [`MeterSession`] (pure): when the test started, when it ends.
//! - [`Meter`]: the session and the thread that holds the stream. Only one
//!   meter at a time: a second start pushes the deadline back and keeps the
//!   stream open. The stream closes on `soundboard_meter_stop`, at the
//!   deadline and at shutdown; nothing else opens the microphone.
//! - [`Levels`]: what `soundboard_levels_get` gives.

use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;

use super::engine::mic_gain_db;
use super::mic_setup::MicSetupView;
use crate::config::SoundboardSettings;

/// How long a meter runs without a new start (ms).
pub const METER_TIMEOUT_MS: u64 = 120_000;
/// How often the stream is emptied.
pub const DRAIN_PERIOD: Duration = Duration::from_millis(20);

/// One run of the meter, by the clock of its [`Meter`] (ms).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MeterSession {
    started_ms: Option<u64>,
}

impl MeterSession {
    /// Starts the run at `now_ms`, or pushes its deadline back.
    pub fn start(&mut self, now_ms: u64) {
        self.started_ms = Some(now_ms);
    }

    /// Ends the run (again: no effect).
    pub fn stop(&mut self) {
        self.started_ms = None;
    }

    /// A run was started and not stopped (expired or not).
    pub fn started(&self) -> bool {
        self.started_ms.is_some()
    }

    /// The run reached [`METER_TIMEOUT_MS`] at `now_ms` (a stopped one
    /// never does).
    pub fn expired(&self, now_ms: u64) -> bool {
        self.started_ms
            .is_some_and(|started| now_ms.saturating_sub(started) >= METER_TIMEOUT_MS)
    }

    /// Started and not expired at `now_ms`.
    pub fn running(&self, now_ms: u64) -> bool {
        self.started() && !self.expired(now_ms)
    }
}

/// What became of the voice at `soundboard_meter_start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterVoice {
    /// The microphone is open: the voice reaches the meter.
    Ok,
    /// No LiveChat APO on a microphone (or not on Windows): no voice level.
    ApoMissing,
    /// The APO is there but off (kill switch) or needs a repair: its tap
    /// carries no voice, so the microphone is not opened.
    ApoDisabled,
    /// The APO's microphone would not open.
    MicFailed,
}

/// `soundboard_meter_start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeterStart {
    pub voice: MeterVoice,
}

/// `soundboard_levels_get`: the levels now (dBFS, `None`: silence or
/// nothing measured), the voice's learned loudness and the gain the
/// sounds get in the microphone (dB, `None`: muted).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Levels {
    pub running: bool,
    pub voice_db: Option<f32>,
    pub sound_db: Option<f32>,
    pub voice_lufs: Option<f32>,
    pub mic_gain_db: Option<f32>,
}

impl Levels {
    /// The levels for `settings`, the sounds reaching the microphone at
    /// `sound_lufs`.
    pub fn new(
        running: bool,
        voice_db: Option<f32>,
        sound_db: Option<f32>,
        settings: &SoundboardSettings,
        sound_lufs: f32,
    ) -> Levels {
        Levels {
            running,
            voice_db,
            sound_db,
            voice_lufs: settings.voice_lufs,
            mic_gain_db: mic_gain_db(settings, sound_lufs),
        }
    }
}

/// The microphone the meter opens: the one the APO is set on, when the
/// APO runs (off by its kill switch or needing a repair, its tap carries no
/// voice: the microphone would be opened for nothing).
pub fn voice_endpoint(view: &MicSetupView) -> Result<&str, MeterVoice> {
    let endpoint = view.endpoint.as_deref().ok_or(MeterVoice::ApoMissing)?;
    if view.disabled || view.needs_repair {
        return Err(MeterVoice::ApoDisabled);
    }
    Ok(endpoint)
}

/// A capture stream the meter empties.
pub trait Drain {
    /// Throws away what was captured since the last call.
    fn drain(&mut self);
}

#[cfg(windows)]
impl Drain for lc_win_audio::capture::CaptureStream {
    fn drain(&mut self) {
        lc_win_audio::capture::CaptureStream::drain(self);
    }
}

/// No stream (the meter without a microphone).
impl Drain for std::convert::Infallible {
    fn drain(&mut self) {}
}

/// The meter's clock (ms, monotonic).
type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

struct Run {
    session: MeterSession,
    /// A thread holds the stream open.
    capturing: bool,
}

struct Shared {
    run: Mutex<Run>,
    wake: Condvar,
    clock: Clock,
}

impl Shared {
    fn now_ms(&self) -> u64 {
        (self.clock)()
    }

    fn run(&self) -> MutexGuard<'_, Run> {
        self.run.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The meter: its session and the thread that holds the microphone.
pub struct Meter {
    shared: Arc<Shared>,
    /// Held for a whole start or stop: one at a time.
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Default for Meter {
    fn default() -> Meter {
        Meter::new()
    }
}

impl Meter {
    pub fn new() -> Meter {
        let origin = Instant::now();
        Meter::with_clock(Arc::new(move || {
            u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)
        }))
    }

    fn with_clock(clock: Clock) -> Meter {
        Meter {
            shared: Arc::new(Shared {
                run: Mutex::new(Run {
                    session: MeterSession::default(),
                    capturing: false,
                }),
                wake: Condvar::new(),
                clock,
            }),
            thread: Mutex::new(None),
        }
    }

    fn thread(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.thread.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A run is going on.
    pub fn running(&self) -> bool {
        let now = self.shared.now_ms();
        self.shared.run().session.running(now)
    }

    /// Starts the meter, or pushes its deadline back. Without a stream
    /// open, `open` (on the meter's thread) opens the voice's microphone;
    /// the sounds' level is measured either way. `open` must not wait on
    /// anything slow (the helper runs before): the lock held meanwhile
    /// blocks [`Meter::stop`] and the app's shutdown.
    pub fn start<S, F>(&self, open: F) -> MeterVoice
    where
        S: Drain,
        F: FnOnce() -> Result<S, MeterVoice> + Send + 'static,
    {
        let mut thread = self.thread();
        {
            let mut run = self.shared.run();
            let now = self.shared.now_ms();
            run.session.start(now);
            if run.capturing {
                return MeterVoice::Ok;
            }
        }
        // A thread that saw the deadline go is on its way out.
        if let Some(ended) = thread.take() {
            let _joined = ended.join();
        }
        let (opened, outcome) = mpsc::sync_channel(1);
        let shared = Arc::clone(&self.shared);
        let spawned = std::thread::Builder::new()
            .name("soundboard-meter".into())
            .spawn(move || hold(&shared, open, &opened));
        let handle = match spawned {
            Ok(handle) => handle,
            Err(error) => {
                tracing::warn!(%error, "fil du vu-mètre impossible");
                return MeterVoice::MicFailed;
            }
        };
        match outcome.recv() {
            Ok(Ok(())) => {
                *thread = Some(handle);
                MeterVoice::Ok
            }
            Ok(Err(voice)) => {
                let _joined = handle.join();
                voice
            }
            Err(_) => {
                let _joined = handle.join();
                MeterVoice::MicFailed
            }
        }
    }

    /// Ends the run and closes the microphone (again: no effect).
    pub fn stop(&self) {
        let mut thread = self.thread();
        self.shared.run().session.stop();
        self.shared.wake.notify_all();
        if let Some(handle) = thread.take() {
            let _joined = handle.join();
        }
    }
}

/// The meter's thread: opens the stream, then empties it every
/// [`DRAIN_PERIOD`] until the run ends; the stream closes when it returns.
fn hold<S: Drain>(
    shared: &Shared,
    open: impl FnOnce() -> Result<S, MeterVoice>,
    opened: &mpsc::SyncSender<Result<(), MeterVoice>>,
) {
    let mut stream = match open() {
        Ok(stream) => stream,
        Err(voice) => {
            let _sent = opened.send(Err(voice));
            return;
        }
    };
    shared.run().capturing = true;
    let _sent = opened.send(Ok(()));
    loop {
        {
            let mut run = shared.run();
            if !run.session.running(shared.now_ms()) {
                run.session.stop();
                run.capturing = false;
                break;
            }
            let _woken = shared
                .wake
                .wait_timeout(run, DRAIN_PERIOD)
                .unwrap_or_else(PoisonError::into_inner);
        }
        stream.drain();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::config::MicLevelMode;

    #[test]
    fn a_meter_session_expires_at_120_s_not_before() {
        let mut session = MeterSession::default();
        assert!(!session.started() && !session.expired(u64::MAX));
        session.start(1_000);
        assert!(session.running(1_000));
        assert!(!session.expired(1_000 + METER_TIMEOUT_MS - 1));
        assert!(session.running(1_000 + METER_TIMEOUT_MS - 1));
        assert!(session.expired(1_000 + METER_TIMEOUT_MS));
        assert!(!session.running(1_000 + METER_TIMEOUT_MS));
        assert_eq!(METER_TIMEOUT_MS, 120_000);
        // A clock behind the start is not past the deadline.
        assert!(!session.expired(0));
    }

    #[test]
    fn a_second_start_pushes_the_meter_deadline_back() {
        let mut session = MeterSession::default();
        session.start(0);
        session.start(100_000);
        assert!(session.running(100_000 + METER_TIMEOUT_MS - 1));
        assert!(session.expired(100_000 + METER_TIMEOUT_MS));
    }

    #[test]
    fn stopping_a_meter_session_twice_is_stopping_it_once() {
        let mut session = MeterSession::default();
        session.start(5);
        session.stop();
        assert_eq!(session, MeterSession::default());
        session.stop();
        assert_eq!(session, MeterSession::default());
        assert!(!session.running(5) && !session.expired(5 + METER_TIMEOUT_MS));
    }

    #[test]
    fn the_meter_levels_are_camel_case_with_null() {
        let silent = Levels {
            running: false,
            voice_db: None,
            sound_db: None,
            voice_lufs: None,
            mic_gain_db: None,
        };
        assert_eq!(
            serde_json::to_value(silent).unwrap(),
            json!({
                "running": false,
                "voiceDb": null,
                "soundDb": null,
                "voiceLufs": null,
                "micGainDb": null,
            })
        );
        let live = Levels {
            running: true,
            voice_db: Some(-20.5),
            sound_db: Some(-30.0),
            voice_lufs: Some(-24.0),
            mic_gain_db: Some(3.5),
        };
        assert_eq!(
            serde_json::to_value(live).unwrap(),
            json!({
                "running": true,
                "voiceDb": -20.5,
                "soundDb": -30.0,
                "voiceLufs": -24.0,
                "micGainDb": 3.5,
            })
        );
        assert_eq!(
            serde_json::to_value(MeterStart {
                voice: MeterVoice::ApoMissing
            })
            .unwrap(),
            json!({ "voice": "apo_missing" })
        );
        let voices: Vec<_> = [
            MeterVoice::Ok,
            MeterVoice::ApoMissing,
            MeterVoice::ApoDisabled,
            MeterVoice::MicFailed,
        ]
        .into_iter()
        .map(|voice| serde_json::to_value(voice).unwrap())
        .collect();
        assert_eq!(
            voices,
            [
                json!("ok"),
                json!("apo_missing"),
                json!("apo_disabled"),
                json!("mic_failed")
            ]
        );
    }

    #[test]
    fn the_meter_levels_give_the_gain_applied_or_null_when_muted() {
        let voice = SoundboardSettings {
            mic_mode: MicLevelMode::Voice,
            voice_lufs: Some(-24.0),
            mic_offset_db: -3,
            ..SoundboardSettings::default()
        };
        let levels = Levels::new(true, Some(-18.0), None, &voice, -20.0);
        assert_eq!(levels.voice_lufs, Some(-24.0));
        assert_eq!(levels.mic_gain_db, Some(-7.0));
        assert_eq!(
            (levels.running, levels.voice_db, levels.sound_db),
            (true, Some(-18.0), None)
        );
        let muted = SoundboardSettings {
            mic_mode: MicLevelMode::Fixed,
            mic_gain_db: None,
            voice_lufs: Some(-24.0),
            ..SoundboardSettings::default()
        };
        let levels = Levels::new(false, None, Some(-12.0), &muted, -20.0);
        assert_eq!(levels.mic_gain_db, None);
        assert_eq!(levels.voice_lufs, Some(-24.0));
        assert_eq!(levels.sound_db, Some(-12.0));
        assert!(!levels.running);
    }

    #[test]
    fn the_meter_opens_the_apo_microphone_or_says_it_is_missing() {
        let view = MicSetupView {
            endpoint: Some("{0.0.1.00000000}.{mic}".to_owned()),
            ..MicSetupView::default()
        };
        assert_eq!(voice_endpoint(&view), Ok("{0.0.1.00000000}.{mic}"));
        assert_eq!(
            voice_endpoint(&MicSetupView::default()),
            Err(MeterVoice::ApoMissing)
        );
        // Off or broken: its tap carries no voice, the microphone stays shut.
        let off = MicSetupView {
            disabled: true,
            ..view.clone()
        };
        assert_eq!(voice_endpoint(&off), Err(MeterVoice::ApoDisabled));
        let broken = MicSetupView {
            needs_repair: true,
            ..view
        };
        assert_eq!(voice_endpoint(&broken), Err(MeterVoice::ApoDisabled));
        // Without an endpoint, missing says more than disabled.
        let gone = MicSetupView {
            disabled: true,
            ..MicSetupView::default()
        };
        assert_eq!(voice_endpoint(&gone), Err(MeterVoice::ApoMissing));
    }

    /// A stream that counts its drains and says when it is closed.
    struct FakeStream {
        drains: Arc<AtomicUsize>,
        closed: Arc<AtomicBool>,
    }

    impl Drain for FakeStream {
        fn drain(&mut self) {
            self.drains.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    struct Probe {
        drains: Arc<AtomicUsize>,
        closed: Arc<AtomicBool>,
        opens: Arc<AtomicUsize>,
    }

    impl Probe {
        fn new() -> Probe {
            Probe {
                drains: Arc::default(),
                closed: Arc::default(),
                opens: Arc::default(),
            }
        }

        fn open(&self) -> impl FnOnce() -> Result<FakeStream, MeterVoice> + Send + 'static {
            let (drains, closed, opens) = (
                Arc::clone(&self.drains),
                Arc::clone(&self.closed),
                Arc::clone(&self.opens),
            );
            move || {
                opens.fetch_add(1, Ordering::SeqCst);
                Ok(FakeStream { drains, closed })
            }
        }
    }

    fn eventually(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn manual_meter() -> (Meter, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&now);
        (
            Meter::with_clock(Arc::new(move || clock.load(Ordering::SeqCst))),
            now,
        )
    }

    #[test]
    fn the_meter_empties_the_stream_until_it_is_stopped() {
        let (meter, _now) = manual_meter();
        let probe = Probe::new();
        assert!(!meter.running());
        assert_eq!(meter.start(probe.open()), MeterVoice::Ok);
        assert!(meter.running());
        eventually("the stream is emptied", || {
            probe.drains.load(Ordering::SeqCst) >= 2
        });
        assert!(!probe.closed.load(Ordering::SeqCst));
        meter.stop();
        assert!(probe.closed.load(Ordering::SeqCst), "closed by the stop");
        assert!(!meter.running());
        let drains = probe.drains.load(Ordering::SeqCst);
        std::thread::sleep(DRAIN_PERIOD * 3);
        assert_eq!(probe.drains.load(Ordering::SeqCst), drains);
        meter.stop();
    }

    #[test]
    fn a_second_meter_start_keeps_the_stream_and_its_deadline_moves() {
        let (meter, now) = manual_meter();
        let probe = Probe::new();
        assert_eq!(meter.start(probe.open()), MeterVoice::Ok);
        now.store(100_000, Ordering::SeqCst);
        let unused = Probe::new();
        assert_eq!(meter.start(unused.open()), MeterVoice::Ok);
        assert_eq!(unused.opens.load(Ordering::SeqCst), 0, "a second stream");
        assert_eq!(probe.opens.load(Ordering::SeqCst), 1);
        // Past the first deadline, before the second.
        now.store(METER_TIMEOUT_MS + 50_000, Ordering::SeqCst);
        std::thread::sleep(DRAIN_PERIOD * 3);
        assert!(meter.running());
        assert!(!probe.closed.load(Ordering::SeqCst));
        meter.stop();
        assert!(probe.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn the_meter_closes_the_stream_at_its_deadline() {
        let (meter, now) = manual_meter();
        let probe = Probe::new();
        assert_eq!(meter.start(probe.open()), MeterVoice::Ok);
        now.store(METER_TIMEOUT_MS - 1, Ordering::SeqCst);
        std::thread::sleep(DRAIN_PERIOD * 3);
        assert!(
            !probe.closed.load(Ordering::SeqCst),
            "closed before its time"
        );
        now.store(METER_TIMEOUT_MS, Ordering::SeqCst);
        eventually("closed at the deadline", || {
            probe.closed.load(Ordering::SeqCst)
        });
        assert!(!meter.running());
        // A start after the deadline opens the microphone again.
        let again = Probe::new();
        assert_eq!(meter.start(again.open()), MeterVoice::Ok);
        assert_eq!(again.opens.load(Ordering::SeqCst), 1);
        meter.stop();
        assert!(again.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn a_meter_without_microphone_still_runs_for_the_sounds() {
        let (meter, now) = manual_meter();
        let voice = meter.start(|| Err::<std::convert::Infallible, _>(MeterVoice::ApoMissing));
        assert_eq!(voice, MeterVoice::ApoMissing);
        assert!(meter.running());
        let voice = meter.start(|| Err::<std::convert::Infallible, _>(MeterVoice::MicFailed));
        assert_eq!(voice, MeterVoice::MicFailed, "a second start tries again");
        now.store(METER_TIMEOUT_MS, Ordering::SeqCst);
        assert!(!meter.running());
        // The microphone installed meanwhile opens at the next start.
        now.store(METER_TIMEOUT_MS + 1, Ordering::SeqCst);
        let probe = Probe::new();
        assert_eq!(meter.start(probe.open()), MeterVoice::Ok);
        meter.stop();
        assert!(probe.closed.load(Ordering::SeqCst));
        assert!(!meter.running());
    }

    #[test]
    fn a_meter_that_never_started_stops_without_effect() {
        let (meter, _now) = manual_meter();
        meter.stop();
        meter.stop();
        assert!(!meter.running());
    }
}
