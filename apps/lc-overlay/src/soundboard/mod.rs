//! Soundboard of the board window: sounds of the guild board played into the
//! user's own microphone through the LiveChat microphone APO, and into their
//! headphones.
//!
//! - [`mic_setup`]: installs, repairs and removes the APO (through the
//!   elevated `lc-mic-setup` helper) and plays a test sound into the
//!   microphone.
//! - [`sync`]: the active guild's soundboard (`GET /overlay/soundboard`).
//! - [`cache`]: its files on this device, downloaded once, decoded ahead.
//! - [`engine`]: the mixing thread (microphone ring, headphones,
//!   push-to-talk).
//! - [`voice`]: the thread that learns the loudness of the user's voice
//!   from the microphone APO's tap.
//! - [`meter`]: the level meter of the settings, which holds the APO's
//!   microphone open while it runs.
//!
//! This module is the soundboard's interface for the rest of the overlay
//! (docs/rust/soundboard-engine.md): [`dispatch`] for the hotkeys and the
//! commands, [`bindings`] for the shortcut reconciler, [`mix_tap`] for the
//! replay recorder, and the hooks the shell calls ([`init`], [`shutdown`],
//! [`request_sync`], [`reconfigure`], [`meter_start`], [`meter_stop`],
//! [`levels`]).

pub mod cache;
pub mod devices;
pub mod engine;
pub mod meter;
pub mod mic_setup;
pub mod sync;
pub mod voice;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use lc_audio::levels::LevelCell;
use lc_audio::loudness::SOUND_MIC_LUFS;
use lc_audio::select::{self, Selector};
use lc_audio::tap::MixTap;
use tauri::{AppHandle, Emitter, EventTarget, Manager, Wry};

use self::cache::{Cache, CacheView, Delivery, ItemState, Lookup, CLIP_BUDGET_BYTES};
use self::engine::{Command, Engine, EngineConfig, Playback};
use self::sync::{Snapshot, SyncGate};
use crate::config::SoundboardSettings;
#[cfg(windows)]
use crate::events::EVENT_MIC_DEVICES_CHANGED;
use crate::events::{EVENT_SOUNDBOARD_CACHE, EVENT_SOUNDBOARD_CHANGED, EVENT_SOUNDBOARD_PLAYBACK};
use crate::state::AppState;
use crate::windows::{self, BOARD_LABEL};

/// What a hotkey or a command asks of the soundboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoundboardAction {
    Play {
        item_id: String,
    },
    /// The settings' test sound: heard in the headphones only, never sent
    /// to the microphone (never a hotkey's).
    Preview {
        item_id: String,
    },
    /// Stops the sounds and the preview.
    Stop,
    PauseToggle,
    Replay,
    /// `None`: the whole soundboard.
    Random {
        category_id: Option<String>,
    },
    Next,
    Previous,
}

/// One hotkey of the active guild's soundboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundboardBinding {
    pub accelerator: String,
    pub action: SoundboardAction,
    pub label: String,
}

/// Why an action did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayError {
    /// The sound's file is not on this device yet.
    NotCached,
    /// No such sound (or category) in the active guild's soundboard.
    UnknownItem,
    /// The mixing thread could not start.
    NoEngine,
}

impl PlayError {
    /// The error string of the `soundboard_*` commands.
    pub fn code(self) -> &'static str {
        match self {
            PlayError::NotCached => "not_cached",
            PlayError::UnknownItem => "unknown_item",
            PlayError::NoEngine => "no_engine",
        }
    }
}

/// One output of `soundboard_outputs_get`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OutputView {
    /// `None` in the settings means the default output.
    pub id: String,
    pub name: String,
    pub default: bool,
}

/// `soundboard_outputs_get`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct OutputsView {
    pub outputs: Vec<OutputView>,
}

/// The active outputs the headphones can be (blocking: COM).
pub fn outputs() -> OutputsView {
    #[cfg(windows)]
    {
        match lc_win_audio::render_devices() {
            Ok(devices) => OutputsView {
                outputs: devices
                    .into_iter()
                    .map(|device| OutputView {
                        id: device.id,
                        name: device.name,
                        default: device.default,
                    })
                    .collect(),
            },
            Err(error) => {
                tracing::warn!(%error, "liste des sorties impossible");
                OutputsView::default()
            }
        }
    }
    #[cfg(not(windows))]
    {
        OutputsView::default()
    }
}

/// Path of the soundboard route (docs/rust/server-overlay.md §7.7).
const SOUNDBOARD_PATH: &str = "/overlay/soundboard";
/// Blocks of the recorder's tap (2 s of mix).
const TAP_BLOCKS: usize = 200;
/// The microphones are told changed once Windows has been quiet this long
/// about them: plugging one in brings several notifications, a driver
/// update rewrites its effects value by value.
#[cfg(windows)]
const MIC_CHANGES_QUIET: std::time::Duration = std::time::Duration::from_secs(1);

/// The soundboard's state, managed by Tauri from the start (the board may
/// call a command before `setup` runs).
pub struct SoundboardState {
    snapshot: Mutex<Option<Snapshot>>,
    gate: Mutex<SyncGate>,
    selector: Mutex<Selector>,
    /// The last sound started: `next` and `previous` go from it.
    current: Mutex<Option<String>>,
    /// A `soundboard.changed` waits for the end of the sync to be relayed.
    relay_change: AtomicBool,
    pruned: AtomicBool,
    cache: Arc<Cache>,
    engine: Mutex<Option<Engine>>,
    /// The sound reference the engine was last configured with (LUFS,
    /// [`engine::sound_reference`]); held while a `Configure` goes out.
    sound_lufs: Mutex<f32>,
    /// The level of the user's voice in the microphone, from [`voice`].
    voice_level: Arc<LevelCell>,
    voice: Mutex<Option<voice::VoiceThread>>,
    /// The level meter of the settings.
    meter: meter::Meter,
    /// How many times Windows or a change of the component changed the
    /// microphones: the voice thread looks at them again after each.
    mic_changes: AtomicU64,
    /// Tells the board when Windows changes the microphones.
    #[cfg(windows)]
    mic_watch: Mutex<Option<lc_win_audio::CaptureWatch>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SoundboardState {
    /// The state for the product `identifier` (its cache folder).
    pub fn new(identifier: &str) -> SoundboardState {
        SoundboardState::with_cache_dir(cache::cache_dir_from_env(identifier))
    }

    pub fn with_cache_dir(dir: PathBuf) -> SoundboardState {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as u64);
        SoundboardState {
            snapshot: Mutex::new(None),
            gate: Mutex::new(SyncGate::default()),
            selector: Mutex::new(Selector::new(seed)),
            current: Mutex::new(None),
            relay_change: AtomicBool::new(false),
            pruned: AtomicBool::new(false),
            cache: Arc::new(Cache::new(dir, CLIP_BUDGET_BYTES)),
            engine: Mutex::new(None),
            sound_lufs: Mutex::new(SOUND_MIC_LUFS),
            voice_level: Arc::new(LevelCell::default()),
            voice: Mutex::new(None),
            meter: meter::Meter::new(),
            mic_changes: AtomicU64::new(0),
            #[cfg(windows)]
            mic_watch: Mutex::new(None),
        }
    }

    /// Windows or a change of the component changed the microphones.
    pub fn microphones_changed(&self) {
        self.mic_changes.fetch_add(1, Ordering::AcqRel);
    }

    /// Windows changed the microphones: counted (the voice thread looks at
    /// them again), then `tell` lets the board know.
    pub fn tell_microphones_changed(&self, tell: impl FnOnce()) {
        self.microphones_changed();
        tell();
    }

    /// How many times the microphones changed so far.
    pub fn microphone_changes(&self) -> u64 {
        self.mic_changes.load(Ordering::Acquire)
    }

    /// The level of the sounds sent to the microphone, in dBFS after its
    /// gain; empty while none is audible (or without an engine).
    pub fn sound_level(&self) -> Arc<LevelCell> {
        match lock(&self.engine).as_ref() {
            Some(engine) => engine.sound_level(),
            None => Arc::new(LevelCell::default()),
        }
    }

    /// The level of the user's voice in the microphone, in dBFS (the last
    /// 100 ms of the APO's tap); empty while the microphone is not in use.
    pub fn voice_level(&self) -> Arc<LevelCell> {
        Arc::clone(&self.voice_level)
    }

    /// The meter's levels now, for `settings` (the device's). Renews the
    /// lease of a running meter while the board is on screen (`shown`): the
    /// page polling keeps it running. Off screen (hidden or minimised, where
    /// the page may still poll) it ends the meter and its microphone.
    pub fn levels(&self, settings: &SoundboardSettings, shown: bool) -> meter::Levels {
        let running = if shown {
            self.meter.renew()
        } else {
            self.meter.end();
            false
        };
        meter::Levels::new(
            running,
            self.voice_level.load(),
            self.sound_level().load(),
            settings,
            self.sound_lufs(),
        )
    }

    /// Starts the meter, or renews its lease ([`meter::Meter::start`]),
    /// while the board is on screen (`shown`). `find` (the helper, slow)
    /// gives the APO's microphone, `open` opens it on the meter's thread
    /// (again when the stream is lost). Off screen, before or after the
    /// helper, nothing runs nor opens and a running meter ends:
    /// [`meter::MeterVoice::OffScreen`].
    pub fn start_meter<S, F>(
        &self,
        shown: impl Fn() -> bool,
        find: impl FnOnce() -> Result<String, meter::MeterVoice>,
        open: F,
    ) -> meter::MeterVoice
    where
        S: meter::Drain,
        F: Fn(Result<String, meter::MeterVoice>) -> Result<S, meter::MeterVoice> + Send + 'static,
    {
        if !shown() {
            self.meter.stop();
            return meter::MeterVoice::OffScreen;
        }
        let endpoint = find();
        // The helper is slow: the board may have left the screen meanwhile.
        if !shown() {
            self.meter.stop();
            return meter::MeterVoice::OffScreen;
        }
        let off = endpoint.as_ref().err().copied();
        self.meter.start(off, move || open(endpoint.clone()))
    }

    /// A sound is audible in the microphone, its linger included.
    pub fn is_audible(&self) -> bool {
        lock(&self.engine).as_ref().is_some_and(Engine::is_audible)
    }

    /// Calls `tell` each time Windows changes the microphones, once they
    /// have been quiet for [`MIC_CHANGES_QUIET`]. Returns at once: `failed`
    /// hears later that the audio service refused the watch.
    #[cfg(windows)]
    fn watch_microphones(
        &self,
        tell: impl FnMut() + Send + 'static,
        failed: impl FnOnce(String) + Send + 'static,
    ) -> Result<(), String> {
        let watch = lc_win_audio::CaptureWatch::start(MIC_CHANGES_QUIET, tell, failed)?;
        *lock(&self.mic_watch) = Some(watch);
        Ok(())
    }

    /// Ends the microphone watch, if any; says whether it ended cleanly.
    #[cfg(windows)]
    fn stop_watching_microphones(&self) -> Result<(), String> {
        let watch = lock(&self.mic_watch).take();
        watch.map_or(Ok(()), |mut watch| watch.stop())
    }

    /// The active guild's soundboard, as of the last sync.
    pub fn snapshot(&self) -> Option<Snapshot> {
        lock(&self.snapshot).clone()
    }

    /// Keeps a sync's soundboard; gives whether it changed and the sounds
    /// that left it.
    pub fn replace_snapshot(&self, newer: Option<Snapshot>) -> (bool, Vec<String>) {
        let mut current = lock(&self.snapshot);
        let changed = match (current.as_ref(), newer.as_ref()) {
            (Some(old), Some(new)) => !old.same_soundboard(new),
            (None, None) => false,
            _ => true,
        };
        let removed = current
            .as_ref()
            .map(|old| old.removed_items(newer.as_ref()))
            .unwrap_or_default();
        *current = newer;
        (changed, removed)
    }

    /// The soundboard held is not `guild_id`'s (none held, for no guild, is
    /// up to date).
    fn is_stale_for(&self, guild_id: Option<&str>) -> bool {
        lock(&self.snapshot)
            .as_ref()
            .map(|snapshot| snapshot.guild_id.as_str())
            != guild_id
    }

    /// A `soundboard.changed` of `guild_id`: `true` when it is the `active`
    /// guild's, synced before the board hears of it; another guild's is
    /// relayed at once.
    fn note_change(&self, active: Option<&str>, guild_id: &str) -> bool {
        let ours = is_active(active, guild_id);
        if ours {
            self.relay_change.store(true, Ordering::Release);
        }
        ours
    }

    /// Keeps a sync's soundboard (of `guild_id`) and says what follows.
    fn apply(&self, guild_id: Option<&str>, snapshot: Option<Snapshot>) -> Applied {
        let (changed, removed) = self.replace_snapshot(snapshot.clone());
        self.cache.track(snapshot.as_ref());
        let relay = self.relay_change.swap(false, Ordering::AcqRel);
        Applied {
            forget: (!removed.is_empty()).then_some(removed),
            changed,
            relay: guild_id.filter(|_| changed || relay).map(str::to_owned),
            prune: !self.pruned.swap(true, Ordering::AcqRel),
        }
    }

    fn send(&self, command: Command) -> Result<(), PlayError> {
        match lock(&self.engine).as_ref() {
            Some(engine) if engine.send(command) => Ok(()),
            _ => Err(PlayError::NoEngine),
        }
    }

    fn ready(&self, snapshot: &Snapshot) -> impl Fn(&str) -> bool {
        let states = self.cache.view().items;
        let snapshot = snapshot.clone();
        move |item_id| {
            snapshot.entry(item_id).is_some() && states.get(item_id) == Some(&ItemState::Ready)
        }
    }

    /// Starts `item_id` of the active soundboard.
    fn play(&self, snapshot: &Snapshot, item_id: &str) -> Result<(), PlayError> {
        self.start(snapshot, item_id, false)?;
        *lock(&self.current) = Some(item_id.to_owned());
        Ok(())
    }

    /// Starts `item_id` of the active soundboard, or its preview (which
    /// leaves the current sound alone).
    fn start(&self, snapshot: &Snapshot, item_id: &str, preview: bool) -> Result<(), PlayError> {
        let entry = snapshot.entry(item_id).ok_or(PlayError::UnknownItem)?;
        let asset_id = entry.asset_id.as_deref().ok_or(PlayError::NotCached)?;
        if lock(&self.engine).is_none() {
            return Err(PlayError::NoEngine);
        }
        let gain = entry.volume as f32 / 100.0;
        match self.cache.lookup(item_id, asset_id, gain, preview) {
            Lookup::Clip(clip) => self.send(start_command(item_id.to_owned(), clip, gain, preview)),
            Lookup::Queued => Ok(()),
            Lookup::NotCached => Err(PlayError::NotCached),
        }
    }

    /// The next (or previous) sound on this device after the current one.
    fn step(&self, snapshot: &Snapshot, forward: bool) -> Result<(), PlayError> {
        let order = snapshot.play_order();
        if order.is_empty() {
            return Err(PlayError::UnknownItem);
        }
        let ready = self.ready(snapshot);
        let mut cursor = lock(&self.current).clone();
        for _ in 0..order.len() {
            let candidate = if forward {
                select::next(&order, cursor.as_deref())
            } else {
                select::previous(&order, cursor.as_deref())
            };
            let Some(candidate) = candidate else {
                break;
            };
            if ready(&candidate) {
                return self.play(snapshot, &candidate);
            }
            cursor = Some(candidate);
        }
        Err(PlayError::NotCached)
    }

    /// A random sound on this device, never twice before the others.
    fn random(&self, snapshot: &Snapshot, category_id: Option<&str>) -> Result<(), PlayError> {
        let candidates = snapshot.random_candidates(category_id);
        if candidates.is_empty() {
            return Err(PlayError::UnknownItem);
        }
        let ready = self.ready(snapshot);
        let playable: Vec<String> = candidates.into_iter().filter(|id| ready(id)).collect();
        let picked = lock(&self.selector)
            .random(category_id, &playable)
            .ok_or(PlayError::NotCached)?;
        self.play(snapshot, &picked)
    }

    /// Runs an action; never waits on audio.
    pub fn run(&self, action: &SoundboardAction) -> Result<(), PlayError> {
        match action {
            SoundboardAction::Stop => {
                // A sound still decoding, or decoded and not handed over
                // yet, does not start after the stop.
                return self.cache.cancel_plays_then(|| self.send(Command::Stop));
            }
            SoundboardAction::PauseToggle => return self.send(Command::PauseToggle),
            SoundboardAction::Replay => return self.send(Command::Replay),
            _ => {}
        }
        let snapshot = self.snapshot().ok_or(PlayError::UnknownItem)?;
        match action {
            SoundboardAction::Play { item_id } => self.play(&snapshot, item_id),
            SoundboardAction::Preview { item_id } => self.start(&snapshot, item_id, true),
            SoundboardAction::Random { category_id } => {
                self.random(&snapshot, category_id.as_deref())
            }
            SoundboardAction::Next => self.step(&snapshot, true),
            SoundboardAction::Previous => self.step(&snapshot, false),
            SoundboardAction::Stop | SoundboardAction::PauseToggle | SoundboardAction::Replay => {
                Ok(())
            }
        }
    }

    /// A decoded clip goes to the engine, a broken file to the board.
    fn deliver(&self, delivery: Delivery) -> bool {
        match delivery {
            Delivery::Play {
                item_id,
                clip,
                gain,
                preview,
                cancels,
            } => {
                let sent = self.cache.unless_cancelled(cancels, || {
                    self.send(start_command(item_id, clip, gain, preview))
                });
                match sent {
                    Some(Ok(())) => {}
                    Some(Err(error)) => tracing::debug!(code = error.code(), "son décodé non joué"),
                    None => tracing::debug!("son décodé arrêté avant de jouer"),
                }
                false
            }
            Delivery::Failed { .. } => true,
        }
    }

    /// The sound reference the engine was last configured with.
    fn sound_lufs(&self) -> f32 {
        *lock(&self.sound_lufs)
    }

    /// Sends the settings `settings` reads to the engine, read under the
    /// lock of the configurations so that none older reaches it after.
    fn configure_latest(
        &self,
        settings: impl FnOnce() -> SoundboardSettings,
    ) -> Result<EngineConfig, PlayError> {
        let sound_lufs = lock(&self.sound_lufs);
        let config = EngineConfig::from_settings(&settings(), *sound_lufs);
        self.send(Command::Configure(config.clone()))?;
        Ok(config)
    }

    /// Reconfigures the engine when the sound reference of the decoded
    /// sounds moved by [`engine::REFERENCE_STEP_DB`] or more since the last
    /// configuration; gives the configuration sent.
    fn follow_reference(
        &self,
        settings: impl FnOnce() -> SoundboardSettings,
    ) -> Option<EngineConfig> {
        let mut sound_lufs = lock(&self.sound_lufs);
        let reference = engine::sound_reference(&self.cache.sound_loudness());
        if !engine::reference_moved(*sound_lufs, reference) {
            return None;
        }
        let config = EngineConfig::from_settings(&settings(), reference);
        match self.send(Command::Configure(config.clone())) {
            Ok(()) => {
                *sound_lufs = reference;
                Some(config)
            }
            Err(error) => {
                tracing::debug!(code = error.code(), "référence des sons non appliquée");
                None
            }
        }
    }

    pub fn playback(&self) -> Playback {
        let playback = lock(&self.engine).as_ref().map(Engine::playback);
        playback.unwrap_or_else(|| Playback::idle(crate::config::SoundboardMode::Cut))
    }

    pub fn cache_view(&self) -> CacheView {
        self.cache.view()
    }

    fn gate(&self) -> MutexGuard<'_, SyncGate> {
        lock(&self.gate)
    }
}

/// The engine's command that starts a sound, or its preview.
fn start_command(
    item_id: String,
    clip: Arc<lc_audio::decode::Clip>,
    gain: f32,
    preview: bool,
) -> Command {
    if preview {
        Command::Preview {
            item_id,
            clip,
            gain,
        }
    } else {
        Command::Play {
            item_id,
            clip,
            gain,
        }
    }
}

/// What follows a sync's soundboard.
#[derive(Debug, PartialEq, Eq)]
struct Applied {
    /// Sounds that left it, for the engine to forget.
    forget: Option<Vec<String>>,
    /// It changed: the shortcuts follow.
    changed: bool,
    /// The guild whose change the board hears of.
    relay: Option<String>,
    /// The cache's first prune is due.
    prune: bool,
}

/// What a sync of the soundboard got.
#[derive(Debug, PartialEq)]
enum Fetched {
    /// The active guild's soundboard, or none for this device (no guild,
    /// guest, rights, revoked).
    Apply(Option<Snapshot>),
    /// The server failed: the soundboard held stays if it is this guild's.
    Keep,
    /// An answer it cannot read: nothing changes.
    Unreadable,
}

/// The answer of `GET /overlay/soundboard`.
fn fetched(answer: Result<crate::net::api::ApiResponse, String>) -> Fetched {
    match answer {
        Ok(response) if response.ok => match sync::parse_snapshot(&response.body) {
            Ok(snapshot) => Fetched::Apply(Some(snapshot)),
            Err(error) => {
                tracing::warn!(%error, "soundboard illisible");
                Fetched::Unreadable
            }
        },
        Ok(response) if matches!(response.status, 401 | 403 | 404) => {
            tracing::info!(
                status = response.status,
                "pas de soundboard pour cet appareil"
            );
            Fetched::Apply(None)
        }
        Ok(response) => {
            tracing::warn!(status = response.status, "synchro de la soundboard refusée");
            Fetched::Keep
        }
        Err(error) => {
            tracing::warn!(%error, "synchro de la soundboard impossible");
            Fetched::Keep
        }
    }
}

/// `guild_id` is the `active` guild.
fn is_active(active: Option<&str>, guild_id: &str) -> bool {
    active == Some(guild_id)
}

/// Runs an action on the engine (hotkey thread or IPC); never blocks on audio.
pub fn dispatch(app: &AppHandle<Wry>, action: SoundboardAction) {
    if let Err(error) = run_action(app, &action) {
        tracing::info!(
            ?action,
            code = error.code(),
            "action de soundboard sans effet"
        );
    }
}

/// [`dispatch`] with its outcome, for the commands.
pub fn run_action(app: &AppHandle<Wry>, action: &SoundboardAction) -> Result<(), PlayError> {
    app.state::<SoundboardState>().run(action)
}

/// Hotkeys of the active guild's soundboard, from the last sync: one per sound
/// with an accelerator, one per category with a random accelerator.
pub fn bindings(app: &AppHandle<Wry>) -> Vec<SoundboardBinding> {
    app.state::<SoundboardState>()
        .snapshot()
        .map(|snapshot| sync::bindings_of(&snapshot))
        .unwrap_or_default()
}

/// The QPC frequency of the engine's stamps.
fn qpc_frequency() -> u64 {
    #[cfg(windows)]
    {
        lc_win_audio::qpc_frequency()
    }
    #[cfg(not(windows))]
    {
        engine::NullIo::QPC_FREQUENCY
    }
}

/// A tap on the soundboard's mix for the replay recorder: 48 kHz stereo
/// blocks stamped in QPC, read without ever blocking the mixing loop (losses
/// counted). One reader at a time: a new tap replaces the previous one.
/// `None` without an engine.
pub fn mix_tap(app: &AppHandle<Wry>) -> Option<MixTap> {
    let (writer, tap) = lc_audio::tap::mix_tap(TAP_BLOCKS, qpc_frequency());
    app.state::<SoundboardState>()
        .send(Command::AttachTap(writer))
        .ok()
        .map(|()| tap)
}

fn emit_to_board<T: serde::Serialize + Clone>(app: &AppHandle<Wry>, event: &str, payload: T) {
    if let Err(error) = app.emit_to(EventTarget::labeled(BOARD_LABEL), event, payload) {
        tracing::debug!(%error, event, "échec d'émission d'un événement de soundboard");
    }
}

fn emit_cache(app: &AppHandle<Wry>, view: CacheView) {
    emit_to_board(app, EVENT_SOUNDBOARD_CACHE, view);
}

fn emit_changed(app: &AppHandle<Wry>, guild_id: &str) {
    emit_to_board(
        app,
        EVENT_SOUNDBOARD_CHANGED,
        serde_json::json!({ "guildId": guild_id }),
    );
}

/// Starts the mixing and decoding threads, then the first sync (`setup`).
pub fn init(app: &AppHandle<Wry>) {
    let state = app.state::<SoundboardState>();
    let settings = app.state::<AppState>().config_snapshot().soundboard;
    let config = EngineConfig::from_settings(&settings, state.sound_lufs());
    let publisher = app.clone();
    let publish = move |playback: Playback| {
        emit_to_board(&publisher, EVENT_SOUNDBOARD_PLAYBACK, playback);
    };
    #[cfg(windows)]
    let started = Engine::start(engine::WinIo::new, config, publish);
    #[cfg(not(windows))]
    let started = Engine::start(engine::NullIo::new, config, publish);
    match started {
        Ok(engine) => *lock(&state.engine) = Some(engine),
        Err(error) => tracing::warn!(%error, "moteur de la soundboard indisponible"),
    }
    let decoder = app.clone();
    let cache = Arc::clone(&state.cache);
    let spawned = std::thread::Builder::new()
        .name("soundboard-decode".into())
        .spawn(move || {
            while let Some(job) = cache.wait_job() {
                let state = decoder.state::<SoundboardState>();
                if let Some(delivery) = cache.process(job) {
                    if state.deliver(delivery) {
                        emit_cache(&decoder, state.cache_view());
                    }
                }
                follow_reference(&decoder);
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "fil de décodage de la soundboard impossible");
    }
    *lock(&state.voice) = voice::start(app, state.voice_level());
    // The board hears each time Windows changes the microphones, for the
    // Soundboard tab's banner and the microphone the settings' level meter
    // follows, and the voice thread looks at the one it learns from again.
    // Without the watch, the board still reads their state when it shows
    // and when the window comes back to the front. The
    // start never waits for the audio service: a refusal reaches the log
    // later.
    #[cfg(windows)]
    {
        let board = app.clone();
        let tell = move || {
            board
                .state::<SoundboardState>()
                .tell_microphones_changed(|| emit_to_board(&board, EVENT_MIC_DEVICES_CHANGED, ()));
        };
        let unwatched = |error: String| tracing::warn!(%error, "changements des micros non suivis");
        if let Err(error) = state.watch_microphones(tell, unwatched) {
            unwatched(error);
        }
    }
    request_sync(app);
}

/// Stops the microphone watch, the meter (microphone closed), the voice
/// thread (its last estimate saved), the engine (voice back, key released)
/// and the decoding thread (`RunEvent::Exit`).
pub fn shutdown(app: &AppHandle<Wry>) {
    let state = app.state::<SoundboardState>();
    #[cfg(windows)]
    if let Err(error) = state.stop_watching_microphones() {
        tracing::warn!(%error, "suivi des micros mal arrêté");
    }
    state.meter.stop();
    let voice = lock(&state.voice).take();
    if let Some(voice) = voice {
        voice.stop();
    }
    state.cache.stop();
    let engine = lock(&state.engine).take();
    if let Some(mut engine) = engine {
        engine.shutdown();
    }
}

/// The engine takes the settings as they are now (`settings_set`, or the
/// voice thread saved the voice's loudness): read under the lock of the
/// configurations, so that an older snapshot never reaches it after.
pub fn reconfigure(app: &AppHandle<Wry>) {
    let configured = app
        .state::<SoundboardState>()
        .configure_latest(|| app.state::<AppState>().config_snapshot().soundboard);
    if let Err(error) = configured {
        tracing::debug!(code = error.code(), "réglages de soundboard non appliqués");
    }
}

/// `soundboard_meter_start`: starts the meter, or renews its lease.
/// Blocking: it runs the helper (`helper`) to find the APO's microphone,
/// before the meter's lock (a helper that hangs never blocks a stop), then
/// opens it when no stream is open yet, or closes the one open when the APO
/// is now missing or off. Called when the settings page shows, not on its
/// poll: every call runs the helper (`soundboard_levels_get` renews).
/// Nothing starts while the board is hidden or minimised (`None`).
pub fn meter_start(app: &AppHandle<Wry>, helper: Option<PathBuf>) -> meter::MeterStart {
    let shown = || windows::board_on_screen(app);
    #[cfg(windows)]
    let find = move || {
        find_voice(
            &mic_setup::read_view(helper.as_deref()),
            lc_win_audio::MicLink::open,
            lc_win_audio::default_capture_endpoint,
        )
    };
    // No APO away from Windows.
    #[cfg(not(windows))]
    let find = move || {
        drop(helper);
        Err(meter::MeterVoice::ApoMissing)
    };
    let voice = app
        .state::<SoundboardState>()
        .start_meter(shown, find, open_voice);
    meter::MeterStart { voice }
}

/// The microphone the APO is set on by the helper's `view`, if it runs
/// ([`meter::meter_mic`]): with the helper failed, Windows' default
/// microphone (`default` reads it) while an APO stream runs on it, by the
/// readers of the APO's section (`open` opens it).
#[cfg(windows)]
fn find_voice(
    view: &mic_setup::MicSetupView,
    open: impl FnOnce() -> Result<lc_win_audio::MicLink, lc_win_audio::LinkError>,
    default: impl FnOnce() -> Option<String>,
) -> Result<String, meter::MeterVoice> {
    meter::meter_mic(view, || {
        let link = open().ok()?;
        let live = lc_mic_ring::live_readers(&link.view(), lc_win_audio::now_ms());
        let default = default();
        mic_setup::equipped_default(default.as_deref(), &live).map(str::to_owned)
    })
}

/// The APO's microphone, held open for the meter.
#[cfg(windows)]
fn open_voice(
    endpoint: Result<String, meter::MeterVoice>,
) -> Result<lc_win_audio::capture::CaptureStream, meter::MeterVoice> {
    lc_win_audio::capture::CaptureStream::open(&endpoint?).map_err(|error| {
        tracing::warn!(%error, "micro du vu-mètre impossible à ouvrir");
        meter::MeterVoice::MicFailed
    })
}

/// Nothing to open away from Windows.
#[cfg(not(windows))]
fn open_voice(
    endpoint: Result<String, meter::MeterVoice>,
) -> Result<std::convert::Infallible, meter::MeterVoice> {
    endpoint.and(Err(meter::MeterVoice::ApoMissing))
}

/// `soundboard_meter_stop`: ends the meter and closes the microphone.
pub fn meter_stop(app: &AppHandle<Wry>) {
    app.state::<SoundboardState>().meter.stop();
}

/// `soundboard_levels_get`: the levels now, the meter running or not; it
/// renews the lease of a running meter, or ends it while the board is
/// hidden or minimised (WebView2 may not tell the page it is hidden).
pub fn levels(app: &AppHandle<Wry>) -> meter::Levels {
    let settings = app.state::<AppState>().config_snapshot().soundboard;
    app.state::<SoundboardState>()
        .levels(&settings, windows::board_on_screen(app))
}

/// The microphone gain follows the loudness of the sounds decoded.
fn follow_reference(app: &AppHandle<Wry>) {
    app.state::<SoundboardState>()
        .follow_reference(|| app.state::<AppState>().config_snapshot().soundboard);
}

/// The guilds changed: a new active guild gets its soundboard.
pub fn on_guilds_changed(app: &AppHandle<Wry>) {
    let active = app.state::<AppState>().active_guild();
    if app
        .state::<SoundboardState>()
        .is_stale_for(active.as_deref())
    {
        request_sync(app);
    }
}

/// The server says `guild_id`'s soundboard changed: the active one is synced
/// before the board hears of it, another is relayed at once.
pub fn on_soundboard_changed(app: &AppHandle<Wry>, guild_id: &str) {
    let active = app.state::<AppState>().active_guild();
    if app
        .state::<SoundboardState>()
        .note_change(active.as_deref(), guild_id)
    {
        request_sync(app);
    } else {
        emit_changed(app, guild_id);
    }
}

/// A board change or a reconnection of `guild_id`: its soundboard may have
/// changed with it.
pub fn on_guild_event(app: &AppHandle<Wry>, guild_id: &str) {
    if is_active(app.state::<AppState>().active_guild().as_deref(), guild_id) {
        request_sync(app);
    }
}

/// Syncs the active guild's soundboard, at most one sync at a time.
pub fn request_sync(app: &AppHandle<Wry>) {
    if !app.state::<SoundboardState>().gate().request() {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            sync_once(&app).await;
            if !app.state::<SoundboardState>().gate().finish() {
                break;
            }
        }
    });
}

async fn sync_once(app: &AppHandle<Wry>) {
    let config = app.state::<AppState>().config_snapshot();
    let guild_id = config.guild_id.clone();
    let membership = guild_id
        .as_deref()
        .and_then(|guild_id| config.membership(guild_id))
        .cloned();
    let fetched = match membership {
        None => Fetched::Apply(None),
        Some(membership) => {
            fetched(crate::net::api::request(&membership, "GET", SOUNDBOARD_PATH, None).await)
        }
    };
    match fetched {
        Fetched::Apply(snapshot) => apply_snapshot(app, guild_id.as_deref(), snapshot),
        Fetched::Keep => keep_if_same_guild(app, guild_id.as_deref()),
        Fetched::Unreadable => {}
    }
}

/// A failed sync keeps the soundboard of the same guild; another guild's
/// soundboard does not stay active.
fn keep_if_same_guild(app: &AppHandle<Wry>, guild_id: Option<&str>) {
    if app.state::<SoundboardState>().is_stale_for(guild_id) {
        apply_snapshot(app, guild_id, None);
    }
}

fn apply_snapshot(app: &AppHandle<Wry>, guild_id: Option<&str>, snapshot: Option<Snapshot>) {
    let state = app.state::<SoundboardState>();
    let applied = state.apply(guild_id, snapshot);
    // Sounds that left (or came back) move the reference too.
    follow_reference(app);
    emit_cache(app, state.cache_view());
    start_downloads(app);
    if let Some(removed) = applied.forget {
        if let Err(error) = state.send(Command::Forget(removed)) {
            tracing::debug!(
                code = error.code(),
                "sons retirés non oubliés par le moteur"
            );
        }
    }
    if applied.changed {
        crate::shortcuts::reapply_for_session(app);
    }
    if let Some(guild_id) = applied.relay {
        emit_changed(app, &guild_id);
    }
    if applied.prune {
        let cache = Arc::clone(&state.cache);
        drop(tauri::async_runtime::spawn_blocking(move || cache.prune()));
    }
}

/// Downloads the missing files, one at a time, in the member's order.
fn start_downloads(app: &AppHandle<Wry>) {
    let state = app.state::<SoundboardState>();
    if !state.cache.claim_downloader() {
        return;
    }
    let app = app.clone();
    let cache = Arc::clone(&state.cache);
    tauri::async_runtime::spawn(async move {
        while let Some((asset_id, url)) = cache.next_download() {
            let result = cache.download(&asset_id, &url).await;
            if let Err(error) = result {
                tracing::info!(asset_id, code = %error.code(), "son de la soundboard non téléchargé");
            }
            cache.finish_download(&asset_id, result);
            emit_cache(&app, cache.view());
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::*;

    /// The meter's microphone: with the helper failed, Windows' default
    /// while a live reader of the APO's section reads it, else none; the
    /// helper's answer as it is, the section and the default unread.
    #[cfg(windows)]
    #[test]
    fn the_meter_finds_the_default_a_live_apo_stream_reads_when_the_helper_failed() {
        use lc_mic_ring::{endpoint_key, Reader, SECTION_BYTES};
        use lc_win_audio::{now_ms, LinkError, LocalSection, MicLink};
        use meter::MeterVoice;
        const DEFAULT: &str = "{0.0.1.00000000}.{default}";
        const OTHER: &str = "{0.0.1.00000000}.{other}";
        let failed = mic_setup::MicSetupView {
            unavailable_reason: Some("status_failed".to_owned()),
            ..mic_setup::MicSetupView::default()
        };
        let section = LocalSection::create(SECTION_BYTES).unwrap();
        let apo = section.view().unwrap();
        apo.reset();
        let open = || MicLink::open_named(section.name());
        let default = || Some(DEFAULT.to_owned());
        let claim = |id: &str| {
            Reader::claim_for(
                &apo,
                now_ms(),
                std::process::id(),
                endpoint_key(id),
                48_000,
                1,
            )
            .unwrap()
        };
        assert_eq!(
            find_voice(&failed, open, default),
            Err(MeterVoice::ApoMissing),
            "no APO stream"
        );
        let other = claim(OTHER);
        assert_eq!(
            find_voice(&failed, open, default),
            Err(MeterVoice::ApoMissing),
            "another microphone's stream"
        );
        let reader = claim(DEFAULT);
        assert_eq!(find_voice(&failed, open, default), Ok(DEFAULT.to_owned()));
        assert_eq!(
            find_voice(&failed, || Err(LinkError::NotFound), default),
            Err(MeterVoice::ApoMissing),
            "no section"
        );
        assert_eq!(
            find_voice(&failed, open, || None),
            Err(MeterVoice::ApoMissing),
            "no default"
        );
        let answered = mic_setup::MicSetupView {
            devices: vec![mic_setup::MicDevice {
                id: OTHER.to_owned(),
                name: OTHER.to_owned(),
                default: false,
                equipped: true,
                lost: false,
                unchecked: false,
                refused: false,
                retry: false,
                silent: false,
                silent_again: false,
                unplugged: false,
                disabled: false,
            }],
            voice_endpoint: Some(OTHER.to_owned()),
            ..mic_setup::MicSetupView::default()
        };
        assert_eq!(
            find_voice(
                &answered,
                || panic!("the section opened"),
                || panic!("the default read")
            ),
            Ok(OTHER.to_owned())
        );
        reader.release(&apo);
        other.release(&apo);
    }

    fn snapshot(entries: serde_json::Value) -> Snapshot {
        sync::parse_snapshot(&json!({
            "guildId": "1",
            "categories": [{ "id": "cat", "name": "Cat" }],
            "entries": entries
        }))
        .unwrap()
    }

    fn entry(item: &str, category: Option<&str>, asset: &str) -> serde_json::Value {
        json!({ "itemId": item, "categoryId": category, "volume": 50, "item": {
            "title": item, "assetId": asset, "mediaUrl": format!("https://x/{asset}")
        } })
    }

    fn fixture() -> Vec<u8> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../crates/lc-audio/tests/fixtures/tone-440-mono-44k1.mp3"),
        )
        .unwrap()
    }

    /// A state with a silent engine, `cached` assets on disk and the
    /// decoder run by hand.
    fn state(dir: &tempfile::TempDir, cached: &[&str]) -> SoundboardState {
        for asset in cached {
            std::fs::write(dir.path().join(format!("{asset}.media")), fixture()).unwrap();
        }
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        let engine = Engine::start(
            engine::NullIo::new,
            EngineConfig::from_settings(&SoundboardSettings::default(), SOUND_MIC_LUFS),
            |_playback| {},
        )
        .unwrap();
        *lock(&state.engine) = Some(engine);
        state
    }

    /// Runs the decoder's queued jobs, handing what they give to the engine.
    fn decode_all(state: &SoundboardState) {
        loop {
            let jobs = state.cache.take_jobs();
            if jobs.is_empty() {
                break;
            }
            for job in jobs {
                if let Some(delivery) = state.cache.process(job) {
                    state.deliver(delivery);
                }
            }
        }
    }

    fn playing(state: &SoundboardState) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let ids: Vec<String> = state
                .playback()
                .playing
                .into_iter()
                .map(|voice| voice.item_id)
                .collect();
            if !ids.is_empty() || Instant::now() > deadline {
                return ids;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_board_listens_for_the_microphone_changes_the_shell_tells() {
        let board = include_str!("../../web/app/views/soundboard.js");
        let listened = format!("listen('{}'", crate::events::EVENT_MIC_DEVICES_CHANGED);
        assert!(board.contains(&listened), "{listened} is missing");
    }

    #[test]
    fn a_sound_on_disk_plays_and_one_missing_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir, &["a"]);
        let play = |item: &str| SoundboardAction::Play {
            item_id: item.into(),
        };
        assert_eq!(
            state.run(&play("x")),
            Err(PlayError::UnknownItem),
            "no sync yet"
        );
        let synced = snapshot(json!([entry("ia", None, "a"), entry("ib", None, "b")]));
        state.replace_snapshot(Some(synced.clone()));
        state.cache.track(Some(&synced));
        assert_eq!(state.run(&play("ib")), Err(PlayError::NotCached));
        assert_eq!(state.run(&play("nope")), Err(PlayError::UnknownItem));
        assert_eq!(state.run(&play("ia")), Ok(()));
        decode_all(&state);
        assert_eq!(playing(&state), ["ia"]);
        assert_eq!(state.run(&SoundboardAction::Stop), Ok(()));
        // Without an engine nothing plays.
        let engine = lock(&state.engine).take();
        if let Some(mut engine) = engine {
            engine.shutdown();
        }
        assert_eq!(state.run(&play("ia")), Err(PlayError::NoEngine));
        for action in [
            SoundboardAction::Stop,
            SoundboardAction::PauseToggle,
            SoundboardAction::Replay,
        ] {
            assert_eq!(state.run(&action), Err(PlayError::NoEngine), "{action:?}");
        }
    }

    #[test]
    fn a_preview_resolves_like_a_play_and_stays_off_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir, &["a"]);
        let preview = |item: &str| SoundboardAction::Preview {
            item_id: item.into(),
        };
        assert_eq!(
            state.run(&preview("ia")),
            Err(PlayError::UnknownItem),
            "no sync yet"
        );
        let synced = snapshot(json!([entry("ia", None, "a"), entry("ib", None, "b")]));
        state.replace_snapshot(Some(synced.clone()));
        state.cache.track(Some(&synced));
        assert_eq!(state.run(&preview("ib")), Err(PlayError::NotCached));
        assert_eq!(state.run(&preview("nope")), Err(PlayError::UnknownItem));
        // Queued for decoding, then delivered as a preview.
        assert_eq!(state.run(&preview("ia")), Ok(()));
        decode_all(&state);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !state.is_audible() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(state.is_audible(), "the preview never played");
        // Not a sound of the board: not in its playback, not the current one.
        assert!(
            state.playback().playing.is_empty(),
            "{:?}",
            state.playback()
        );
        assert_eq!(*lock(&state.current), None);
        // Decoded now: a preview goes straight to the engine, and stops.
        assert_eq!(state.run(&preview("ia")), Ok(()));
        assert!(state.playback().playing.is_empty());
        assert_eq!(state.run(&SoundboardAction::Stop), Ok(()));
        let deadline = Instant::now() + Duration::from_secs(2);
        while state.is_audible() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!state.is_audible(), "the stop left the preview playing");
        let engine = lock(&state.engine).take();
        if let Some(mut engine) = engine {
            engine.shutdown();
        }
        assert_eq!(state.run(&preview("ia")), Err(PlayError::NoEngine));
    }

    #[test]
    fn a_stop_cancels_the_sounds_still_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir, &["a"]);
        let synced = snapshot(json!([entry("ia", None, "a")]));
        state.replace_snapshot(Some(synced.clone()));
        state.cache.track(Some(&synced));
        // A play and a preview wait for the decoding; the stop comes first.
        let play = SoundboardAction::Play {
            item_id: "ia".into(),
        };
        let preview = SoundboardAction::Preview {
            item_id: "ia".into(),
        };
        assert_eq!(state.run(&play), Ok(()));
        assert_eq!(state.run(&preview), Ok(()));
        assert_eq!(state.run(&SoundboardAction::Stop), Ok(()));
        decode_all(&state);
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            state.playback().playing.is_empty(),
            "{:?}",
            state.playback()
        );
        assert!(!state.is_audible(), "a sound played after the stop");
        // Decoded now: the next play plays.
        assert_eq!(state.run(&play), Ok(()));
        assert_eq!(playing(&state), ["ia"]);
        let engine = lock(&state.engine).take();
        if let Some(mut engine) = engine {
            engine.shutdown();
        }
    }

    #[test]
    fn a_stop_between_a_decoding_and_its_delivery_wins() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir, &["a", "b", "c"]);
        let synced = snapshot(json!([
            entry("ia", None, "a"),
            entry("ib", None, "b"),
            entry("ic", None, "c")
        ]));
        state.replace_snapshot(Some(synced.clone()));
        state.cache.track(Some(&synced));
        let play = SoundboardAction::Play {
            item_id: "ia".into(),
        };
        let preview = SoundboardAction::Preview {
            item_id: "ib".into(),
        };
        for action in [&play, &preview] {
            assert_eq!(state.run(action), Ok(()));
            // The preloads the sync queued are left out: the clip is decoded
            // for the play alone.
            let decoded: Vec<Delivery> = state
                .cache
                .take_jobs()
                .into_iter()
                .filter(|job| matches!(job, cache::Job::Play { .. }))
                .filter_map(|job| state.cache.process(job))
                .collect();
            // Decoded and not cancelled yet; then the stop, before the
            // decoding thread hands the clip over.
            assert_eq!(decoded.len(), 1, "{action:?}");
            assert_eq!(state.run(&SoundboardAction::Stop), Ok(()));
            for delivery in decoded {
                state.deliver(delivery);
            }
            std::thread::sleep(Duration::from_millis(100));
            assert!(
                state.playback().playing.is_empty(),
                "{action:?}: {:?}",
                state.playback()
            );
            assert!(!state.is_audible(), "{action:?} started after the stop");
        }
        // A sound not decoded yet, asked for after the stop, is decoded and
        // handed over like any other: it plays.
        let late = SoundboardAction::Play {
            item_id: "ic".into(),
        };
        assert_eq!(state.run(&late), Ok(()));
        decode_all(&state);
        assert_eq!(playing(&state), ["ic"]);
        assert_eq!(state.run(&SoundboardAction::Stop), Ok(()));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !state.playback().playing.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        // A decoded sound played after the stop plays too.
        assert_eq!(state.run(&play), Ok(()));
        assert_eq!(playing(&state), ["ia"]);
        let engine = lock(&state.engine).take();
        if let Some(mut engine) = engine {
            engine.shutdown();
        }
    }

    #[test]
    fn the_state_reports_the_sound_sent_to_the_microphone() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir, &["a"]);
        assert!(!state.is_audible());
        assert_eq!(state.sound_level().load(), None);
        let synced = snapshot(json!([entry("ia", None, "a")]));
        state.replace_snapshot(Some(synced.clone()));
        state.cache.track(Some(&synced));
        let play = SoundboardAction::Play {
            item_id: "ia".into(),
        };
        assert_eq!(state.run(&play), Ok(()));
        decode_all(&state);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !state.is_audible() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(state.is_audible(), "the sound is audible in the microphone");
        assert_eq!(state.run(&SoundboardAction::Stop), Ok(()));
        let engine = lock(&state.engine).take();
        if let Some(mut engine) = engine {
            engine.shutdown();
        }
        assert!(!state.is_audible(), "nothing once the engine is gone");
    }

    #[test]
    fn the_voice_level_is_the_cell_the_voice_thread_writes() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        assert_eq!(state.voice_level().load(), None);
        state.voice_level.store(Some(-31.5));
        assert_eq!(state.voice_level().load(), Some(-31.5));
    }

    // The voice thread looks at the microphones again after each change
    // (`voice::MicFollow`): each one counts.
    #[test]
    fn each_change_of_the_microphones_counts() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        assert_eq!(state.microphone_changes(), 0);
        state.microphones_changed();
        assert_eq!(state.microphone_changes(), 1);
        state.microphones_changed();
        assert_eq!(state.microphone_changes(), 2);
    }

    // A change Windows tells (the capture watch): counted for the voice
    // thread by the time the board hears it, each time.
    #[test]
    fn a_change_windows_tells_is_counted_then_told_to_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        let mut told = Vec::new();
        state.tell_microphones_changed(|| told.push(state.microphone_changes()));
        state.tell_microphones_changed(|| told.push(state.microphone_changes()));
        assert_eq!(told, [1, 2]);
        assert_eq!(state.microphone_changes(), 2);
    }

    #[test]
    fn the_sound_level_is_the_engines() {
        let dir = tempfile::tempdir().unwrap();
        // No engine: no level.
        let bare = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        assert_eq!(bare.sound_level().load(), None);
        let state = state(&dir, &[]);
        let engines = lock(&state.engine)
            .as_ref()
            .expect("an engine")
            .sound_level();
        engines.store(Some(-12.5));
        assert_eq!(state.sound_level().load(), Some(-12.5));
    }

    #[test]
    fn the_meter_levels_read_the_voice_the_sounds_and_the_gain_applied() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        *lock(&state.sound_lufs) = -15.0;
        state.voice_level.store(Some(-31.5));
        let settings = SoundboardSettings {
            voice_lufs: Some(-24.0),
            ..SoundboardSettings::default()
        };
        // No meter running, no engine: the levels anyway.
        assert_eq!(
            state.levels(&settings, true),
            meter::Levels {
                running: false,
                voice_db: Some(-31.5),
                sound_db: None,
                voice_lufs: Some(-24.0),
                mic_gain_db: engine::mic_gain_db(&settings, -15.0),
            }
        );
        assert_eq!(state.levels(&settings, true).mic_gain_db, Some(-9.0));
        let voice = state.meter.start(Some(meter::MeterVoice::ApoMissing), || {
            Err::<std::convert::Infallible, _>(meter::MeterVoice::ApoMissing)
        });
        assert_eq!(voice, meter::MeterVoice::ApoMissing);
        assert!(state.levels(&settings, true).running);
        state.meter.stop();
        assert!(!state.levels(&settings, true).running);
    }

    #[test]
    fn the_levels_renew_a_running_meter_and_never_start_one() {
        use std::sync::atomic::AtomicU64;

        let dir = tempfile::tempdir().unwrap();
        let mut state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        let now = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&now);
        state.meter = meter::Meter::with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
        let settings = SoundboardSettings::default();
        // Stopped: a poll does not start it.
        assert!(!state.levels(&settings, true).running);
        assert!(!state.meter.running(), "a poll started the meter");
        state.meter.start(Some(meter::MeterVoice::ApoMissing), || {
            Err::<std::convert::Infallible, _>(meter::MeterVoice::ApoMissing)
        });
        // Polled every 1.5 s, it outlives its first lease.
        for at in [1_500, 3_000, 4_500] {
            now.store(at, Ordering::SeqCst);
            assert!(state.levels(&settings, true).running, "stopped at {at} ms");
        }
        // Not polled for 2 s: it stops, and a later poll does not revive it.
        now.store(4_500 + meter::METER_LEASE_MS, Ordering::SeqCst);
        assert!(!state.meter.running());
        assert!(!state.levels(&settings, true).running);
        now.store(4_500 + meter::METER_LEASE_MS + 10, Ordering::SeqCst);
        assert!(!state.meter.running(), "a late poll started it again");
        state.meter.stop();
    }

    /// A microphone stream for the meter, its close seen by the test.
    struct Mic(Arc<AtomicBool>);

    impl meter::Drain for Mic {
        fn drain(&mut self) -> Result<u32, meter::DrainFault> {
            Ok(1)
        }
    }

    impl Drop for Mic {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// Opens a [`Mic`], counting the opens.
    fn open_mic(
        opens: &Arc<AtomicUsize>,
        closed: &Arc<AtomicBool>,
    ) -> impl Fn(Result<String, meter::MeterVoice>) -> Result<Mic, meter::MeterVoice> + Send + 'static
    {
        let (opens, closed) = (Arc::clone(opens), Arc::clone(closed));
        move |endpoint| {
            assert_eq!(endpoint.as_deref(), Ok("mic"));
            opens.fetch_add(1, Ordering::SeqCst);
            Ok(Mic(Arc::clone(&closed)))
        }
    }

    fn wait_closed(closed: &AtomicBool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !closed.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the microphone stays open");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_poll_with_the_board_minimised_ends_the_meter_and_its_microphone() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        let settings = SoundboardSettings::default();
        let (opens, closed) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let started =
            state.start_meter(|| true, || Ok("mic".to_owned()), open_mic(&opens, &closed));
        assert_eq!(started, meter::MeterVoice::Ok);
        assert!(state.levels(&settings, true).running);
        // Minimised, the page may still poll: the poll ends the meter.
        assert!(
            !state.levels(&settings, false).running,
            "renewed off screen"
        );
        assert!(!state.meter.running(), "the meter runs on off screen");
        wait_closed(&closed);
        // Shown again, a poll alone does not revive it.
        assert!(!state.levels(&settings, true).running, "a poll revived it");
        state.meter.stop();
    }

    #[test]
    fn a_start_with_the_board_minimised_opens_nothing_until_it_shows_again() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        let (opens, closed) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let helper_runs = AtomicUsize::new(0);
        let find = || {
            helper_runs.fetch_add(1, Ordering::SeqCst);
            Ok("mic".to_owned())
        };
        assert_eq!(
            state.start_meter(|| false, find, open_mic(&opens, &closed)),
            meter::MeterVoice::OffScreen
        );
        assert_eq!(opens.load(Ordering::SeqCst), 0, "opened off screen");
        assert_eq!(
            helper_runs.load(Ordering::SeqCst),
            0,
            "the helper ran off screen"
        );
        assert!(!state.meter.running(), "started off screen");
        // Restored: the next start opens the microphone.
        let find = || Ok("mic".to_owned());
        assert_eq!(
            state.start_meter(|| true, find, open_mic(&opens, &closed)),
            meter::MeterVoice::Ok
        );
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert!(state.meter.running());
        // Minimised while running: a start ends it and closes the stream.
        let find = || Ok("mic".to_owned());
        let again = Arc::new(AtomicBool::new(false));
        assert_eq!(
            state.start_meter(|| false, find, open_mic(&opens, &again)),
            meter::MeterVoice::OffScreen
        );
        assert!(!state.meter.running(), "a start off screen kept it running");
        wait_closed(&closed);
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_board_hidden_while_the_helper_runs_opens_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        let (opens, closed) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        // On screen when asked, then minimised while the helper runs.
        let on_screen = AtomicBool::new(true);
        let find = || {
            on_screen.store(false, Ordering::SeqCst);
            Ok("mic".to_owned())
        };
        assert_eq!(
            state.start_meter(
                || on_screen.load(Ordering::SeqCst),
                find,
                open_mic(&opens, &closed)
            ),
            meter::MeterVoice::OffScreen
        );
        assert_eq!(opens.load(Ordering::SeqCst), 0, "opened off screen");
        assert!(!state.meter.running(), "started off screen");
    }

    #[test]
    fn the_latest_settings_reach_the_engine_against_the_current_reference() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir, &[]);
        *lock(&state.sound_lufs) = -15.0;
        let settings = SoundboardSettings {
            voice_lufs: Some(-24.0),
            ..SoundboardSettings::default()
        };
        assert_eq!(
            state.configure_latest(|| settings.clone()),
            Ok(EngineConfig::from_settings(&settings, -15.0))
        );
        let engine = lock(&state.engine).take();
        if let Some(mut engine) = engine {
            engine.shutdown();
        }
        assert_eq!(
            state.configure_latest(|| settings.clone()),
            Err(PlayError::NoEngine)
        );
    }

    #[test]
    fn a_sound_plays_at_its_volume() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir, &["a"]);
        // `entry` gives it a volume of 50: half its level.
        let synced = snapshot(json!([entry("ia", None, "a")]));
        state.replace_snapshot(Some(synced.clone()));
        state.cache.track(Some(&synced));
        let play = SoundboardAction::Play {
            item_id: "ia".into(),
        };
        assert_eq!(state.run(&play), Ok(()));
        let gains: Vec<Option<f32>> = state
            .cache
            .take_jobs()
            .into_iter()
            .filter_map(|job| state.cache.process(job))
            .map(|delivery| match delivery {
                Delivery::Play { gain, .. } => Some(gain),
                Delivery::Failed { .. } => None,
            })
            .collect();
        assert_eq!(gains, [Some(0.5)]);
    }

    #[test]
    fn a_decoded_sound_moves_the_microphone_reference_once() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir, &["a"]);
        let settings = SoundboardSettings {
            voice_lufs: Some(-24.0),
            ..SoundboardSettings::default()
        };
        assert_eq!(state.sound_lufs(), SOUND_MIC_LUFS);
        // Nothing measured yet: the fallback stays, nothing is sent.
        assert_eq!(state.follow_reference(|| settings.clone()), None);
        let synced = snapshot(json!([entry("ia", None, "a")]));
        state.replace_snapshot(Some(synced.clone()));
        state.cache.track(Some(&synced));
        decode_all(&state);
        // The fixture, a tone at -6 dBFS, reaches the microphone far louder
        // than the fallback: the gain follows it.
        let clip = lc_audio::decode::decode_file(&dir.path().join("a.media")).unwrap();
        let measured = lc_audio::loudness::mic_loudness(&clip).unwrap();
        assert!(measured > SOUND_MIC_LUFS + 5.0, "{measured} LUFS");
        let sent = state
            .follow_reference(|| settings.clone())
            .expect("a Configure for the new reference");
        assert_eq!(state.sound_lufs(), measured);
        assert_eq!(sent, EngineConfig::from_settings(&settings, measured));
        assert!(sent.core.mic_gain < 1.0, "the loud sound comes down");
        // The same sounds again: no second Configure.
        decode_all(&state);
        assert_eq!(state.follow_reference(|| settings.clone()), None);
        // The sound leaves the soundboard: back to the fallback.
        let empty = snapshot(json!([]));
        state.replace_snapshot(Some(empty.clone()));
        state.cache.track(Some(&empty));
        assert_eq!(
            state.follow_reference(|| settings.clone()),
            Some(EngineConfig::from_settings(&settings, SOUND_MIC_LUFS))
        );
        // Without an engine nothing is sent, and the reference waits.
        let engine = lock(&state.engine).take();
        if let Some(mut engine) = engine {
            engine.shutdown();
        }
        state.cache.track(Some(&synced));
        assert_eq!(state.follow_reference(|| settings.clone()), None);
        assert_eq!(state.sound_lufs(), SOUND_MIC_LUFS);
    }

    #[test]
    fn a_sync_keeps_its_soundboard_and_says_what_follows() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        let first = snapshot(json!([entry("ia", None, "a"), entry("ib", None, "b")]));
        // The first sync: the board and the shortcuts follow, the cache
        // tracks its files and is pruned once.
        assert_eq!(
            state.apply(Some("1"), Some(first.clone())),
            Applied {
                forget: None,
                changed: true,
                relay: Some("1".into()),
                prune: true,
            }
        );
        assert_eq!(state.snapshot(), Some(first.clone()));
        assert_eq!(state.cache_view().items.len(), 2);
        // The same soundboard again: nothing follows.
        assert_eq!(
            state.apply(Some("1"), Some(first)),
            Applied {
                forget: None,
                changed: false,
                relay: None,
                prune: false,
            }
        );
        // A sound left: the engine forgets it.
        let second = snapshot(json!([entry("ib", None, "b")]));
        assert_eq!(
            state.apply(Some("1"), Some(second)),
            Applied {
                forget: Some(vec!["ia".into()]),
                changed: true,
                relay: Some("1".into()),
                prune: false,
            }
        );
        // Without a guild the board hears of nothing.
        assert_eq!(state.apply(None, None).relay, None);
    }

    #[test]
    fn a_change_of_the_active_guild_reaches_the_board_after_its_sync() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        let synced = snapshot(json!([entry("ia", None, "a")]));
        state.apply(Some("1"), Some(synced.clone()));
        // Another guild's change goes to the board at once.
        assert!(!state.note_change(Some("1"), "2"));
        assert!(!state.note_change(None, "1"));
        assert_eq!(state.apply(Some("1"), Some(synced.clone())).relay, None);
        // The active guild's waits for its sync, even an unchanged one.
        assert!(state.note_change(Some("1"), "1"));
        assert_eq!(
            state.apply(Some("1"), Some(synced.clone())).relay,
            Some("1".into())
        );
        assert_eq!(state.apply(Some("1"), Some(synced)).relay, None, "once");
    }

    #[test]
    fn another_guilds_soundboard_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        assert!(!state.is_stale_for(None), "none held, no guild");
        assert!(state.is_stale_for(Some("1")));
        state.replace_snapshot(Some(snapshot(json!([]))));
        assert!(!state.is_stale_for(Some("1")));
        assert!(state.is_stale_for(Some("2")));
        assert!(state.is_stale_for(None));
        assert!(is_active(Some("1"), "1"));
        assert!(!is_active(Some("2"), "1"));
        assert!(!is_active(None, "1"));
    }

    #[test]
    fn every_answer_of_the_server_has_its_outcome() {
        let answer = |ok: bool, status: u16, body: serde_json::Value| {
            Ok(crate::net::api::ApiResponse { ok, status, body })
        };
        let body = json!({
            "guildId": "1",
            "categories": [{ "id": "cat", "name": "Cat" }],
            "entries": []
        });
        assert_eq!(
            fetched(answer(true, 200, body.clone())),
            Fetched::Apply(Some(snapshot(json!([]))))
        );
        assert_eq!(
            fetched(answer(true, 200, json!("garbage"))),
            Fetched::Unreadable
        );
        for status in [401, 403, 404] {
            assert_eq!(
                fetched(answer(false, status, json!(null))),
                Fetched::Apply(None),
                "{status}"
            );
        }
        // A server that fails keeps the soundboard, even with a body.
        for status in [400, 429, 500, 503] {
            assert_eq!(fetched(answer(false, status, body.clone())), Fetched::Keep);
        }
        assert_eq!(fetched(Err("unreachable".into())), Fetched::Keep);
    }

    #[test]
    fn the_taps_stamps_tick_with_the_engines_clock() {
        use self::engine::Io;
        #[cfg(windows)]
        let io = engine::WinIo::new();
        #[cfg(not(windows))]
        let io = engine::NullIo::new();
        assert_eq!(qpc_frequency(), io.qpc_frequency());
    }

    #[test]
    fn next_previous_and_random_skip_what_is_not_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir, &["a", "c"]);
        // Play order: the category's (ib, ic), then the loose one (ia).
        let synced = snapshot(json!([
            entry("ia", None, "a"),
            entry("ib", Some("cat"), "b"),
            entry("ic", Some("cat"), "c"),
        ]));
        state.replace_snapshot(Some(synced.clone()));
        state.cache.track(Some(&synced));
        let current = |state: &SoundboardState| lock(&state.current).clone();
        assert_eq!(state.run(&SoundboardAction::Next), Ok(()));
        assert_eq!(current(&state).as_deref(), Some("ic"), "ib is not on disk");
        assert_eq!(state.run(&SoundboardAction::Next), Ok(()));
        assert_eq!(current(&state).as_deref(), Some("ia"));
        assert_eq!(state.run(&SoundboardAction::Next), Ok(()));
        assert_eq!(current(&state).as_deref(), Some("ic"), "it wraps around");
        assert_eq!(state.run(&SoundboardAction::Previous), Ok(()));
        assert_eq!(current(&state).as_deref(), Some("ia"));
        // Random in the category: only ic is on disk.
        for _ in 0..3 {
            assert_eq!(
                state.run(&SoundboardAction::Random {
                    category_id: Some("cat".into())
                }),
                Ok(())
            );
            assert_eq!(current(&state).as_deref(), Some("ic"));
        }
        assert_eq!(
            state.run(&SoundboardAction::Random {
                category_id: Some("other".into())
            }),
            Err(PlayError::UnknownItem)
        );
        // Over the whole soundboard, never the same twice before the other.
        let mut drawn = Vec::new();
        for _ in 0..4 {
            assert_eq!(
                state.run(&SoundboardAction::Random { category_id: None }),
                Ok(())
            );
            drawn.push(current(&state).unwrap());
        }
        for pair in drawn.chunks(2) {
            let mut pair = pair.to_vec();
            pair.sort();
            assert_eq!(pair, ["ia", "ic"], "{drawn:?}");
        }
        // Nothing on disk: next says why.
        let empty = snapshot(json!([entry("ib", None, "b")]));
        state.replace_snapshot(Some(empty.clone()));
        state.cache.track(Some(&empty));
        assert_eq!(
            state.run(&SoundboardAction::Next),
            Err(PlayError::NotCached)
        );
        assert_eq!(
            state.run(&SoundboardAction::Random { category_id: None }),
            Err(PlayError::NotCached)
        );
        state.replace_snapshot(Some(snapshot(json!([]))));
        assert_eq!(
            state.run(&SoundboardAction::Next),
            Err(PlayError::UnknownItem)
        );
    }

    #[test]
    fn a_sync_says_what_changed_and_what_left() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_cache_dir(dir.path().to_path_buf());
        let first = snapshot(json!([entry("ia", None, "a"), entry("ib", None, "b")]));
        assert_eq!(state.replace_snapshot(None), (false, Vec::new()));
        assert_eq!(
            state.replace_snapshot(Some(first.clone())),
            (true, Vec::new())
        );
        assert_eq!(state.replace_snapshot(Some(first)), (false, Vec::new()));
        let second = snapshot(json!([entry("ib", None, "b")]));
        assert_eq!(
            state.replace_snapshot(Some(second)),
            (true, vec!["ia".to_string()])
        );
        assert_eq!(state.replace_snapshot(None), (true, vec!["ib".to_string()]));
        assert_eq!(state.snapshot(), None);
    }

    #[test]
    fn errors_have_the_contract_codes() {
        assert_eq!(PlayError::NotCached.code(), "not_cached");
        assert_eq!(PlayError::UnknownItem.code(), "unknown_item");
        assert_eq!(PlayError::NoEngine.code(), "no_engine");
    }

    #[cfg(windows)]
    #[test]
    fn the_microphone_watch_runs_until_it_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir, &[]);
        assert_eq!(state.stop_watching_microphones(), Ok(()), "nothing to stop");
        let (failed, failure) = std::sync::mpsc::channel();
        state
            .watch_microphones(|| {}, move |error| failed.send(error).unwrap())
            .unwrap();
        assert!(lock(&state.mic_watch).is_some(), "the watch is not kept");
        assert_eq!(state.stop_watching_microphones(), Ok(()));
        assert!(
            lock(&state.mic_watch).is_none(),
            "the watch outlives its stop"
        );
        assert_eq!(
            failure.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected),
            "a failure told"
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_outputs_are_those_windows_lists() {
        let listed: Vec<_> = lc_win_audio::render_devices()
            .unwrap()
            .into_iter()
            .map(|device| (device.id, device.name, device.default))
            .collect();
        let shown: Vec<_> = super::outputs()
            .outputs
            .into_iter()
            .map(|output| (output.id, output.name, output.default))
            .collect();
        assert_eq!(shown, listed);
    }
}
