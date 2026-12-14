//! Soundboard of the board window: sounds of the guild board played into the
//! user's own microphone through the LiveChat microphone APO, and into their
//! headphones.
//!
//! - [`mic_setup`]: installs, repairs and removes the APO (through the
//!   elevated `lc-mic-setup` helper) and plays a test sound into the
//!   microphone.
//! - [`sync`]: the active guild's soundboard (`GET /overlay/soundboard`).
//! - [`sounds`]: its sounds as this device sees them (ready, pending,
//!   failed), with none of their files.
//! - [`stream`]: a sound fetched and decoded while it plays, nothing of it
//!   written on the disk or kept once it is over.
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

pub mod devices;
pub mod engine;
pub mod meter;
pub mod mic_setup;
pub mod sounds;
pub mod stream;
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

use self::engine::{Command, Engine, EngineConfig, Playback};
use self::sounds::{CacheView, Fetch, ItemState, Sounds, Unplayable};
use self::stream::{FetchError, PlayFailure, Played};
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
    /// The sound cannot be played now: the server still converts it, or
    /// it failed.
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
    sounds: Arc<Sounds>,
    /// The cache folder of earlier versions, deleted at [`init`].
    leftover_cache: PathBuf,
    /// Opens a sound's URL for its play (HTTP; a fake in the tests).
    opener: Opener,
    /// What a play needs from the rest of the overlay, set by [`init`].
    hooks: Mutex<Option<Arc<dyn PlayHooks>>>,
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

/// Opens a sound's URL as it arrives.
pub type Opener =
    Arc<dyn Fn(&str) -> Result<Box<dyn lc_audio::decode::MediaSource>, FetchError> + Send + Sync>;

/// The sounds' URLs over HTTP, through the client kept for them.
fn http_opener() -> Opener {
    Arc::new(|url: &str| {
        let client = stream::shared_client()?;
        let source = stream::HttpSource::open(client, url)?;
        Ok(Box::new(source) as Box<dyn lc_audio::decode::MediaSource>)
    })
}

/// What a play needs from the rest of the overlay.
pub trait PlayHooks: Send + Sync {
    /// Signs the sounds' URLs again: a sync of the soundboard, waited for
    /// (from a play's own thread, never the engine's).
    fn resign(&self);
    /// A play ended; `view_changed` when the board's view of the sounds
    /// moved (a file this build cannot read).
    fn played(&self, view_changed: bool);
}

/// A play's URL is signed again before it is opened when it expires
/// within this margin (Unix ms).
const RESIGN_MARGIN_MS: u64 = 60_000;
/// Longest wait of a play for the sync that signs its URL again.
const RESIGN_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// One sound to start, from its own thread.
struct Start {
    item_id: String,
    fetch: Fetch,
    gain: f32,
    preview: bool,
    duration_ms: u64,
    /// Its URL stops working then (Unix ms), when known.
    expires_at_ms: Option<u64>,
}

impl SoundboardState {
    /// The state for the product `identifier` (the cache folder of earlier
    /// versions, to delete).
    pub fn new(identifier: &str) -> SoundboardState {
        SoundboardState::with_leftover_cache(sounds::cache_dir_from_env(identifier))
    }

    pub fn with_leftover_cache(dir: PathBuf) -> SoundboardState {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as u64);
        SoundboardState {
            snapshot: Mutex::new(None),
            gate: Mutex::new(SyncGate::default()),
            selector: Mutex::new(Selector::new(seed)),
            current: Mutex::new(None),
            relay_change: AtomicBool::new(false),
            sounds: Arc::new(Sounds::new()),
            leftover_cache: dir,
            opener: http_opener(),
            hooks: Mutex::new(None),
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

    /// Opens the sounds with `opener` instead of HTTP (the tests).
    #[cfg(test)]
    fn with_opener(mut self, opener: Opener) -> SoundboardState {
        self.opener = opener;
        self
    }

    /// Keeps a sync's soundboard (of `guild_id`) and says what follows.
    fn apply(&self, guild_id: Option<&str>, snapshot: Option<Snapshot>) -> Applied {
        let (changed, removed) = self.replace_snapshot(snapshot.clone());
        self.sounds.track(snapshot.as_ref());
        let relay = self.relay_change.swap(false, Ordering::AcqRel);
        Applied {
            forget: (!removed.is_empty()).then_some(removed),
            changed,
            relay: guild_id.filter(|_| changed || relay).map(str::to_owned),
        }
    }

    fn send(&self, command: Command) -> Result<(), PlayError> {
        match lock(&self.engine).as_ref() {
            Some(engine) if engine.send(command) => Ok(()),
            _ => Err(PlayError::NoEngine),
        }
    }

    fn ready(&self, snapshot: &Snapshot) -> impl Fn(&str) -> bool {
        let states = self.sounds.view().items;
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
        let commands = lock(&self.engine)
            .as_ref()
            .map(Engine::commands)
            .ok_or(PlayError::NoEngine)?;
        let fetch = self
            .sounds
            .fetch(item_id)
            .map_err(|unplayable| match unplayable {
                Unplayable::Unknown => PlayError::UnknownItem,
                Unplayable::NotReady => PlayError::NotCached,
            })?;
        let start = Start {
            item_id: item_id.to_owned(),
            fetch,
            gain: entry.volume as f32 / 100.0,
            preview,
            duration_ms: entry.duration_ms.unwrap_or(0),
            expires_at_ms: entry.url_expires_at_ms,
        };
        let sounds = Arc::clone(&self.sounds);
        let opener = Arc::clone(&self.opener);
        let hooks = lock(&self.hooks).clone();
        let spawned = std::thread::Builder::new()
            .name("soundboard-stream".into())
            .spawn(move || {
                let asset_id = start.fetch.asset_id.clone();
                let outcome = stream_sound(&sounds, &opener, hooks.as_deref(), &commands, start);
                if let Err(failure) = &outcome {
                    tracing::info!(asset_id, ?failure, "son de la soundboard non joué");
                }
                let view_changed = sounds.record(&asset_id, &outcome);
                if let Some(hooks) = hooks {
                    hooks.played(view_changed);
                }
            });
        spawned.map(drop).map_err(|error| {
            tracing::warn!(%error, "fil de lecture de la soundboard impossible");
            PlayError::NoEngine
        })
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
                // A sound whose start is still on its way (fetched,
                // decoded) does not start after the stop.
                return self.sounds.cancel_plays_then(|| self.send(Command::Stop));
            }
            SoundboardAction::PauseToggle => return self.send(Command::PauseToggle),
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
            // The last sound played, fetched again from its start.
            SoundboardAction::Replay => self.replay(&snapshot),
            SoundboardAction::Stop | SoundboardAction::PauseToggle => Ok(()),
        }
    }

    /// The last sound played starts again; nothing without one (or
    /// without an engine).
    fn replay(&self, snapshot: &Snapshot) -> Result<(), PlayError> {
        if lock(&self.engine).is_none() {
            return Err(PlayError::NoEngine);
        }
        // Read first: `play` takes the lock again.
        let current = lock(&self.current).clone();
        match current {
            Some(item_id) => self.play(snapshot, &item_id),
            None => Ok(()),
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

    /// Reconfigures the engine when the sound reference of the measured
    /// sounds moved by [`engine::REFERENCE_STEP_DB`] or more since the last
    /// configuration; gives the configuration sent.
    fn follow_reference(
        &self,
        settings: impl FnOnce() -> SoundboardSettings,
    ) -> Option<EngineConfig> {
        let mut sound_lufs = lock(&self.sound_lufs);
        let reference = engine::sound_reference(&self.sounds.sound_loudness());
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
        self.sounds.view()
    }

    fn gate(&self) -> MutexGuard<'_, SyncGate> {
        lock(&self.gate)
    }
}

/// The engine's command that starts a sound, or its preview.
/// Fetches one sound and plays it as it arrives: its URL signed again first
/// when it is about to expire, or once when the server says it did.
fn stream_sound(
    sounds: &Sounds,
    opener: &Opener,
    hooks: Option<&dyn PlayHooks>,
    commands: &std::sync::mpsc::Sender<Command>,
    start: Start,
) -> Result<Played, PlayFailure> {
    let Start {
        item_id,
        mut fetch,
        gain,
        preview,
        duration_ms,
        expires_at_ms,
    } = start;
    let resign = |fetch: &mut Fetch| -> bool {
        let Some(hooks) = hooks else {
            return false;
        };
        hooks.resign();
        match sounds.fetch(&item_id) {
            Ok(signed) => {
                // The stop that came before the play still holds.
                fetch.url = signed.url;
                true
            }
            Err(_) => false,
        }
    };
    if expires_at_ms.is_some_and(|expires| expires <= now_ms().saturating_add(RESIGN_MARGIN_MS)) {
        resign(&mut fetch);
    }
    let source = match opener(&fetch.url) {
        Err(FetchError::Expired) if resign(&mut fetch) => opener(&fetch.url),
        opened => opened,
    }
    .map_err(PlayFailure::Fetch)?;
    let cancels = fetch.cancels;
    stream::play(source, duration_ms, move |sound| {
        let command = if preview {
            Command::Preview {
                item_id,
                sound,
                gain,
            }
        } else {
            Command::Play {
                item_id,
                sound,
                gain,
            }
        };
        sounds
            .unless_cancelled(cancels, || commands.send(command).is_ok())
            .unwrap_or(false)
    })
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
    *lock(&state.hooks) = Some(Arc::new(AppHooks { app: app.clone() }));
    // Earlier versions kept every sound in a cache folder: nothing is kept
    // now, the folder goes.
    let leftover = state.leftover_cache.clone();
    drop(tauri::async_runtime::spawn_blocking(move || {
        if sounds::remove_leftover_cache(&leftover) {
            tracing::info!(dir = %leftover.display(), "ancien cache de la soundboard supprimé");
        }
    }));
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
    // A play still on its way finds the engine gone and stops.
    lock(&state.hooks).take();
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

/// What a play needs from the overlay: a sync to sign the URLs again, and
/// the board and the microphone's reference told when it ends.
struct AppHooks {
    app: AppHandle<Wry>,
}

impl PlayHooks for AppHooks {
    fn resign(&self) {
        // Through the gate: a sync already running runs once more, and
        // this waits for the last one to end.
        request_sync(&self.app);
        let deadline = std::time::Instant::now() + RESIGN_WAIT;
        while self.app.state::<SoundboardState>().gate().is_running()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    fn played(&self, view_changed: bool) {
        if view_changed {
            let view = self.app.state::<SoundboardState>().cache_view();
            emit_cache(&self.app, view);
        }
        follow_reference(&self.app);
    }
}

/// The microphone gain follows the loudness of the sounds measured.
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

    /// The sounds a fake server holds, by URL, and the URLs opened.
    #[derive(Default)]
    struct FakeServer {
        files: Mutex<std::collections::HashMap<String, Vec<u8>>>,
        opened: Mutex<Vec<String>>,
        /// URLs answered `403` (an expired signature).
        expired: Mutex<std::collections::HashSet<String>>,
        /// While set, an open waits until it is cleared.
        held: Mutex<bool>,
        release: std::sync::Condvar,
    }

    impl FakeServer {
        fn with(files: &[(&str, Vec<u8>)]) -> Arc<FakeServer> {
            let server = Arc::new(FakeServer::default());
            for (asset, bytes) in files {
                server.put(&format!("https://x/{asset}"), bytes.clone());
            }
            server
        }

        fn put(&self, url: &str, bytes: Vec<u8>) {
            lock(&self.files).insert(url.to_owned(), bytes);
        }

        fn hold(&self, held: bool) {
            *lock(&self.held) = held;
            self.release.notify_all();
        }

        fn opened(&self) -> Vec<String> {
            lock(&self.opened).clone()
        }

        fn opener(self: &Arc<FakeServer>) -> Opener {
            let server = Arc::clone(self);
            Arc::new(move |url: &str| {
                let mut held = lock(&server.held);
                while *held {
                    held = server
                        .release
                        .wait(held)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                drop(held);
                lock(&server.opened).push(url.to_owned());
                if lock(&server.expired).contains(url) {
                    return Err(FetchError::Expired);
                }
                let bytes = lock(&server.files)
                    .get(url)
                    .cloned()
                    .ok_or(FetchError::Gone)?;
                Ok(Box::new(std::io::Cursor::new(bytes)) as Box<dyn lc_audio::decode::MediaSource>)
            })
        }
    }

    /// A state with a silent engine whose sounds come from `server`.
    fn state(dir: &tempfile::TempDir, server: &Arc<FakeServer>) -> SoundboardState {
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME))
            .with_opener(server.opener());
        let engine = Engine::start(
            engine::NullIo::new,
            EngineConfig::from_settings(&SoundboardSettings::default(), SOUND_MIC_LUFS),
            |_playback| {},
        )
        .unwrap();
        *lock(&state.engine) = Some(engine);
        state
    }

    fn sync(state: &SoundboardState, synced: &Snapshot) {
        state.replace_snapshot(Some(synced.clone()));
        state.sounds.track(Some(synced));
    }

    fn shut_down(state: &SoundboardState) {
        let engine = lock(&state.engine).take();
        if let Some(mut engine) = engine {
            engine.shutdown();
        }
    }

    /// Waits up to 2 s for `done`.
    fn wait_for(done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !done() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn playing(state: &SoundboardState) -> Vec<String> {
        let ids = || -> Vec<String> {
            state
                .playback()
                .playing
                .into_iter()
                .map(|voice| voice.item_id)
                .collect()
        };
        wait_for(|| !ids().is_empty());
        ids()
    }

    /// Hooks that record what the plays tell, and sign the URLs again by
    /// swapping the soundboard for `resigned`.
    struct FakeHooks {
        state: std::sync::Weak<SoundboardState>,
        resigned: Snapshot,
        resigns: AtomicUsize,
        played: Mutex<Vec<bool>>,
    }

    impl PlayHooks for FakeHooks {
        fn resign(&self) {
            self.resigns.fetch_add(1, Ordering::SeqCst);
            if let Some(state) = self.state.upgrade() {
                sync(&state, &self.resigned);
            }
        }

        fn played(&self, view_changed: bool) {
            lock(&self.played).push(view_changed);
        }
    }

    fn hooks(state: &Arc<SoundboardState>, resigned: Snapshot) -> Arc<FakeHooks> {
        let hooks = Arc::new(FakeHooks {
            state: Arc::downgrade(state),
            resigned,
            resigns: AtomicUsize::new(0),
            played: Mutex::new(Vec::new()),
        });
        *lock(&state.hooks) = Some(Arc::clone(&hooks) as Arc<dyn PlayHooks>);
        hooks
    }

    #[test]
    fn the_board_listens_for_the_microphone_changes_the_shell_tells() {
        let board = include_str!("../../web/app/views/soundboard.js");
        let listened = format!("listen('{}'", crate::events::EVENT_MIC_DEVICES_CHANGED);
        assert!(board.contains(&listened), "{listened} is missing");
    }

    #[test]
    fn a_ready_sound_plays_as_it_arrives_and_one_not_ready_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[("a", fixture())]);
        let state = state(&dir, &server);
        let play = |item: &str| SoundboardAction::Play {
            item_id: item.into(),
        };
        assert_eq!(
            state.run(&play("x")),
            Err(PlayError::UnknownItem),
            "no sync yet"
        );
        let converting = json!({ "itemId": "ib", "volume": 50,
            "item": { "title": "ib", "assetId": "b", "processing": true } });
        sync(
            &state,
            &snapshot(json!([entry("ia", None, "a"), converting])),
        );
        assert_eq!(state.run(&play("ib")), Err(PlayError::NotCached));
        assert_eq!(state.run(&play("nope")), Err(PlayError::UnknownItem));
        assert!(server.opened().is_empty(), "nothing fetched before a play");
        assert_eq!(state.run(&play("ia")), Ok(()));
        assert_eq!(playing(&state), ["ia"]);
        assert_eq!(server.opened(), ["https://x/a"]);
        assert_eq!(state.run(&SoundboardAction::Stop), Ok(()));
        // Without an engine nothing plays.
        shut_down(&state);
        assert_eq!(state.run(&play("ia")), Err(PlayError::NoEngine));
        for action in [
            SoundboardAction::Stop,
            SoundboardAction::PauseToggle,
            SoundboardAction::Replay,
        ] {
            assert_eq!(state.run(&action), Err(PlayError::NoEngine), "{action:?}");
        }
        // The leftover cache folder was never made.
        assert!(!dir.path().join(sounds::CACHE_DIR_NAME).exists());
    }

    #[test]
    fn each_play_fetches_its_sound_again_and_replay_plays_the_last_one() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[("a", fixture()), ("b", fixture())]);
        let state = state(&dir, &server);
        sync(
            &state,
            &snapshot(json!([entry("ia", None, "a"), entry("ib", None, "b")])),
        );
        // Nothing played yet: a replay does nothing.
        assert_eq!(state.run(&SoundboardAction::Replay), Ok(()));
        let play = |item: &str| SoundboardAction::Play {
            item_id: item.into(),
        };
        assert_eq!(state.run(&play("ia")), Ok(()));
        assert_eq!(playing(&state), ["ia"]);
        assert_eq!(state.run(&play("ib")), Ok(()));
        assert!(wait_for(|| server.opened().len() == 2));
        assert_eq!(state.run(&SoundboardAction::Replay), Ok(()));
        assert!(wait_for(|| server.opened().len() == 3));
        // Nothing is kept: the replay fetched the last sound again.
        assert_eq!(
            server.opened(),
            ["https://x/a", "https://x/b", "https://x/b"]
        );
        shut_down(&state);
    }

    #[test]
    fn a_video_plays_its_sound_track_alone() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[]);
        server.put("https://x/v/audio", fixture());
        let state = state(&dir, &server);
        let video = json!({ "itemId": "iv", "volume": 100, "item": { "title": "iv",
            "assetId": "v", "mediaUrl": "https://x/v", "audioUrl": "https://x/v/audio" } });
        sync(&state, &snapshot(json!([video])));
        assert_eq!(
            state.run(&SoundboardAction::Play {
                item_id: "iv".into()
            }),
            Ok(())
        );
        assert_eq!(playing(&state), ["iv"]);
        assert_eq!(
            server.opened(),
            ["https://x/v/audio"],
            "the picture is never fetched"
        );
        shut_down(&state);
    }

    #[test]
    fn an_expired_url_is_signed_again_once_then_played() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[]);
        server.put("https://x/a?sig=new", fixture());
        lock(&server.expired).insert("https://x/a?sig=old".to_owned());
        let state = Arc::new(state(&dir, &server));
        let signed = |sig: &str| {
            snapshot(
                json!([{ "itemId": "ia", "volume": 100, "item": { "title": "ia",
                "assetId": "a", "mediaUrl": format!("https://x/a?sig={sig}") } }]),
            )
        };
        sync(&state, &signed("old"));
        let hooks = hooks(&state, signed("new"));
        assert_eq!(
            state.run(&SoundboardAction::Play {
                item_id: "ia".into()
            }),
            Ok(())
        );
        assert_eq!(playing(&state), ["ia"]);
        assert_eq!(hooks.resigns.load(Ordering::SeqCst), 1);
        assert_eq!(
            server.opened(),
            ["https://x/a?sig=old", "https://x/a?sig=new"]
        );
        // Refused again after the new signature: no loop.
        lock(&server.expired).insert("https://x/a?sig=new".to_owned());
        lock(&server.opened).clear();
        state
            .run(&SoundboardAction::Play {
                item_id: "ia".into(),
            })
            .unwrap();
        assert!(wait_for(|| lock(&hooks.played).len() == 2));
        assert_eq!(
            server.opened(),
            ["https://x/a?sig=new", "https://x/a?sig=new"]
        );
        assert_eq!(hooks.resigns.load(Ordering::SeqCst), 2);
        shut_down(&state);
    }

    #[test]
    fn a_url_about_to_expire_is_signed_again_before_it_is_opened() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[]);
        server.put("https://x/a?sig=new", fixture());
        let state = Arc::new(state(&dir, &server));
        let signed = |sig: &str, expires: u64| {
            snapshot(
                json!([{ "itemId": "ia", "volume": 100, "item": { "title": "ia",
                "assetId": "a", "mediaUrl": format!("https://x/a?sig={sig}"),
                "mediaUrlExpiresAt": expires } }]),
            )
        };
        // Expires in 30 s: within the margin.
        sync(&state, &signed("old", now_ms() + 30_000));
        let hooks = hooks(&state, signed("new", now_ms() + 3_600_000));
        state
            .run(&SoundboardAction::Play {
                item_id: "ia".into(),
            })
            .unwrap();
        assert_eq!(playing(&state), ["ia"]);
        assert_eq!(server.opened(), ["https://x/a?sig=new"]);
        assert_eq!(hooks.resigns.load(Ordering::SeqCst), 1);
        // Far from its expiry: opened as it is.
        lock(&server.opened).clear();
        state
            .run(&SoundboardAction::Play {
                item_id: "ia".into(),
            })
            .unwrap();
        assert!(wait_for(|| server.opened().len() == 1));
        assert_eq!(hooks.resigns.load(Ordering::SeqCst), 1);
        shut_down(&state);
    }

    #[test]
    fn a_file_this_build_cannot_read_fails_on_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[("a", b"not a media file at all".to_vec())]);
        let state = Arc::new(state(&dir, &server));
        sync(&state, &snapshot(json!([entry("ia", None, "a")])));
        let hooks = hooks(&state, snapshot(json!([])));
        assert_eq!(state.cache_view().items["ia"], ItemState::Ready);
        state
            .run(&SoundboardAction::Play {
                item_id: "ia".into(),
            })
            .unwrap();
        assert!(wait_for(|| !lock(&hooks.played).is_empty()));
        assert_eq!(*lock(&hooks.played), [true], "the board hears of it");
        assert_eq!(state.cache_view().items["ia"], ItemState::Failed);
        assert_eq!(
            state.run(&SoundboardAction::Play {
                item_id: "ia".into()
            }),
            Err(PlayError::NotCached)
        );
        shut_down(&state);
    }

    #[test]
    fn a_preview_resolves_like_a_play_and_stays_off_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[("a", fixture())]);
        let state = state(&dir, &server);
        let preview = |item: &str| SoundboardAction::Preview {
            item_id: item.into(),
        };
        assert_eq!(
            state.run(&preview("ia")),
            Err(PlayError::UnknownItem),
            "no sync yet"
        );
        let converting = json!({ "itemId": "ib", "volume": 50,
            "item": { "title": "ib", "assetId": "b", "processing": true } });
        sync(
            &state,
            &snapshot(json!([entry("ia", None, "a"), converting])),
        );
        assert_eq!(state.run(&preview("ib")), Err(PlayError::NotCached));
        assert_eq!(state.run(&preview("nope")), Err(PlayError::UnknownItem));
        assert_eq!(state.run(&preview("ia")), Ok(()));
        assert!(wait_for(|| state.is_audible()), "the preview never played");
        // Not a sound of the board: not in its playback, not the current one.
        assert!(
            state.playback().playing.is_empty(),
            "{:?}",
            state.playback()
        );
        assert_eq!(*lock(&state.current), None);
        assert_eq!(state.run(&SoundboardAction::Stop), Ok(()));
        assert!(
            wait_for(|| !state.is_audible()),
            "the stop left the preview playing"
        );
        shut_down(&state);
        assert_eq!(state.run(&preview("ia")), Err(PlayError::NoEngine));
    }

    #[test]
    fn a_stop_cancels_the_sounds_still_on_their_way() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[("a", fixture()), ("b", fixture())]);
        let state = state(&dir, &server);
        sync(
            &state,
            &snapshot(json!([entry("ia", None, "a"), entry("ib", None, "b")])),
        );
        let play = SoundboardAction::Play {
            item_id: "ia".into(),
        };
        let preview = SoundboardAction::Preview {
            item_id: "ib".into(),
        };
        // A play and a preview wait for their server; the stop comes first.
        server.hold(true);
        assert_eq!(state.run(&play), Ok(()));
        assert_eq!(state.run(&preview), Ok(()));
        assert_eq!(state.run(&SoundboardAction::Stop), Ok(()));
        server.hold(false);
        assert!(wait_for(|| server.opened().len() == 2));
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            state.playback().playing.is_empty(),
            "{:?}",
            state.playback()
        );
        assert!(!state.is_audible(), "a sound played after the stop");
        // Asked for after the stop: it plays.
        assert_eq!(state.run(&play), Ok(()));
        assert_eq!(playing(&state), ["ia"]);
        shut_down(&state);
    }

    #[test]
    fn the_state_reports_the_sound_sent_to_the_microphone() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[("a", fixture())]);
        let state = state(&dir, &server);
        assert!(!state.is_audible());
        assert_eq!(state.sound_level().load(), None);
        sync(&state, &snapshot(json!([entry("ia", None, "a")])));
        let play = SoundboardAction::Play {
            item_id: "ia".into(),
        };
        assert_eq!(state.run(&play), Ok(()));
        assert!(
            wait_for(|| state.is_audible()),
            "the sound is audible in the microphone"
        );
        assert_eq!(state.run(&SoundboardAction::Stop), Ok(()));
        shut_down(&state);
        assert!(!state.is_audible(), "nothing once the engine is gone");
    }

    #[test]
    fn the_voice_level_is_the_cell_the_voice_thread_writes() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
        assert_eq!(state.voice_level().load(), None);
        state.voice_level.store(Some(-31.5));
        assert_eq!(state.voice_level().load(), Some(-31.5));
    }

    // The voice thread looks at the microphones again after each change
    // (`voice::MicFollow`): each one counts.
    #[test]
    fn each_change_of_the_microphones_counts() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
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
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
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
        let bare = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
        assert_eq!(bare.sound_level().load(), None);
        let state = state(&dir, &FakeServer::with(&[]));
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
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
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
        let mut state =
            SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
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
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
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
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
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
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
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
        let state = state(&dir, &FakeServer::with(&[]));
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
    fn a_sound_plays_at_its_volume_from_its_own_thread() {
        let server = FakeServer::with(&[("a", fixture())]);
        let sounds = Sounds::new();
        // `entry` gives it a volume of 50: half its level.
        sounds.track(Some(&snapshot(json!([entry("ia", None, "a")]))));
        let (commands, received) = std::sync::mpsc::channel();
        let start = Start {
            item_id: "ia".into(),
            fetch: sounds.fetch("ia").unwrap(),
            gain: 0.5,
            preview: false,
            duration_ms: 1_234,
            expires_at_ms: None,
        };
        let opener = server.opener();
        // The engine's end, drained like the mixing thread would.
        let drained = std::thread::spawn(move || {
            let Ok(Command::Play {
                item_id,
                sound,
                gain,
            }) = received.recv()
            else {
                panic!("no play");
            };
            let lc_audio::mixer::Sound::Feed {
                mut reader,
                duration_ms,
            } = sound
            else {
                panic!("a stream plays a feed");
            };
            while reader.pull() != lc_audio::feed::Next::End {}
            (item_id, gain, duration_ms)
        });
        let played = stream_sound(&sounds, &opener, None, &commands, start).unwrap();
        assert!(played.whole);
        assert_eq!(drained.join().unwrap(), ("ia".to_owned(), 0.5, 1_234));
    }

    #[test]
    fn a_sound_played_whole_moves_the_microphone_reference_once() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[("a", fixture())]);
        let state = state(&dir, &server);
        let settings = SoundboardSettings {
            voice_lufs: Some(-24.0),
            ..SoundboardSettings::default()
        };
        assert_eq!(state.sound_lufs(), SOUND_MIC_LUFS);
        // Nothing measured yet: the fallback stays, nothing is sent.
        assert_eq!(state.follow_reference(|| settings.clone()), None);
        let synced = snapshot(json!([entry("ia", None, "a")]));
        sync(&state, &synced);
        state
            .run(&SoundboardAction::Play {
                item_id: "ia".into(),
            })
            .unwrap();
        assert!(
            wait_for(|| !state.sounds.sound_loudness().is_empty()),
            "the whole play was never measured"
        );
        // The fixture, a tone at -6 dBFS, reaches the microphone far louder
        // than the fallback: the gain follows it.
        let clip = lc_audio::decode::decode_bytes(fixture()).unwrap();
        let measured = lc_audio::loudness::mic_loudness(&clip).unwrap();
        assert!(measured > SOUND_MIC_LUFS + 5.0, "{measured} LUFS");
        let sent = state
            .follow_reference(|| settings.clone())
            .expect("a Configure for the new reference");
        assert!((state.sound_lufs() - measured).abs() < 0.01);
        assert!(sent.core.mic_gain < 1.0, "the loud sound comes down");
        // The same sounds again: no second Configure.
        assert_eq!(state.follow_reference(|| settings.clone()), None);
        // The sound leaves the soundboard: back to the fallback.
        sync(&state, &snapshot(json!([])));
        assert_eq!(
            state.follow_reference(|| settings.clone()),
            Some(EngineConfig::from_settings(&settings, SOUND_MIC_LUFS))
        );
        // Without an engine nothing is sent, and the reference waits.
        shut_down(&state);
        sync(&state, &synced);
        assert_eq!(state.follow_reference(|| settings.clone()), None);
        assert_eq!(state.sound_lufs(), SOUND_MIC_LUFS);
    }

    #[test]
    fn a_sync_keeps_its_soundboard_and_says_what_follows() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
        let first = snapshot(json!([entry("ia", None, "a"), entry("ib", None, "b")]));
        // The first sync: the board and the shortcuts follow, the sounds
        // are tracked.
        assert_eq!(
            state.apply(Some("1"), Some(first.clone())),
            Applied {
                forget: None,
                changed: true,
                relay: Some("1".into()),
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
            }
        );
        // Without a guild the board hears of nothing.
        assert_eq!(state.apply(None, None).relay, None);
    }

    #[test]
    fn a_change_of_the_active_guild_reaches_the_board_after_its_sync() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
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
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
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
    fn next_previous_and_random_skip_what_is_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        let server = FakeServer::with(&[("a", fixture()), ("c", fixture())]);
        let state = state(&dir, &server);
        let converting = |item: &str, category: Option<&str>, asset: &str| {
            let mut entry = entry(item, category, asset);
            entry["item"]["processing"] = json!(true);
            entry
        };
        // Play order: the category's (ib, ic), then the loose one (ia).
        let synced = snapshot(json!([
            entry("ia", None, "a"),
            converting("ib", Some("cat"), "b"),
            entry("ic", Some("cat"), "c"),
        ]));
        sync(&state, &synced);
        let current = |state: &SoundboardState| lock(&state.current).clone();
        assert_eq!(state.run(&SoundboardAction::Next), Ok(()));
        assert_eq!(current(&state).as_deref(), Some("ic"), "ib is not ready");
        assert_eq!(state.run(&SoundboardAction::Next), Ok(()));
        assert_eq!(current(&state).as_deref(), Some("ia"));
        assert_eq!(state.run(&SoundboardAction::Next), Ok(()));
        assert_eq!(current(&state).as_deref(), Some("ic"), "it wraps around");
        assert_eq!(state.run(&SoundboardAction::Previous), Ok(()));
        assert_eq!(current(&state).as_deref(), Some("ia"));
        // Random in the category: only ic is ready.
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
        // Nothing ready: next says why.
        sync(&state, &snapshot(json!([converting("ib", None, "b")])));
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
        // Every pick fetched its sound as it played: nothing of ib.
        assert!(wait_for(|| server.opened().len() == 11));
        assert!(server.opened().iter().all(|url| url != "https://x/b"));
        shut_down(&state);
    }

    #[test]
    fn a_sync_says_what_changed_and_what_left() {
        let dir = tempfile::tempdir().unwrap();
        let state = SoundboardState::with_leftover_cache(dir.path().join(sounds::CACHE_DIR_NAME));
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
        let state = state(&dir, &FakeServer::with(&[]));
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
