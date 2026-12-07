//! Replay recorder: keeps the last seconds of the clean microphone (A1), the
//! soundboard's mix (A2) and up to six applications (A3–A8), and saves them
//! as one FLAC file per lane that holds sound, opened in the montage editor
//! with a lane per file.
//!
//! - [`settings`]: the `recorder` section of the settings (off by default:
//!   nothing is captured before the user turns it on).
//! - [`sources`]: the pure decisions of the capture threads.
//! - `capture` (Windows): the capture threads themselves.
//! - [`replay`]: the quota check, the FLAC files and the replay waiting for
//!   the board.
//! - [`commands`]: the `recorder_*` commands of the board.
//!
//! A saved replay is announced to the board (`overlay://recorder-replay`);
//! the board opens it in the montage editor when it is shown, so a save in
//! the middle of a game never takes the focus.

#[cfg(windows)]
mod capture;
pub mod commands;
pub mod replay;
pub mod settings;
pub mod sources;

#[cfg(any(windows, test))]
use std::sync::Arc;
use std::sync::{Mutex, MutexGuard, PoisonError};

use lc_audio::tap::MixTap;
use lc_recorder::Track;
use serde::Serialize;
use tauri::{AppHandle, Manager, Wry};

use crate::state::AppState;
use replay::{ReplayError, ReplayInfo, ReplayStore};
pub use settings::RecorderSettings;

/// Locks `mutex`, even after a panic of another holder.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The recorder of the overlay, managed by Tauri.
#[derive(Default)]
pub struct RecorderState {
    #[cfg(windows)]
    engine: EngineSlot<capture::Engine>,
    replays: Mutex<ReplayStore>,
}

/// The running engine, and the order of the changes made to it.
#[cfg(any(windows, test))]
struct EngineSlot<E> {
    /// Held by a change for its whole run: two changes never interleave, and
    /// each reads the settings once it holds it, so the last saved wins.
    applying: Mutex<()>,
    /// Held only for a moment: a status or a save never waits for a change
    /// (stopping joins the capture threads).
    engine: Mutex<Option<Arc<E>>>,
}

#[cfg(any(windows, test))]
impl<E> Default for EngineSlot<E> {
    fn default() -> Self {
        EngineSlot {
            applying: Mutex::new(()),
            engine: Mutex::new(None),
        }
    }
}

#[cfg(any(windows, test))]
impl<E> EngineSlot<E> {
    /// The engine running, if any: it keeps running while held.
    fn running(&self) -> Option<Arc<E>> {
        lock(&self.engine).clone()
    }

    /// Brings the engine in line with `settings()`, read once every change
    /// before this one is done. `seconds` is the length an engine keeps,
    /// `start` starts one; `changed` learns what was done before the next
    /// change may begin.
    fn follow(
        &self,
        settings: impl FnOnce() -> RecorderSettings,
        seconds: impl FnOnce(&E) -> u32,
        start: impl FnOnce(u32) -> E,
        changed: impl FnOnce(EngineChange),
    ) -> EngineChange {
        let _applying = lock(&self.applying);
        let running = self.running();
        let change = engine_change(running.as_deref().map(seconds), settings());
        drop(running);
        if change != EngineChange::Keep {
            // Out of the slot first, then stopped without the lock held.
            // The previous recorder's memory is freed before the new one
            // takes its own (unless a save still reads it).
            let previous = lock(&self.engine).take();
            drop(previous);
        }
        if let EngineChange::Start(seconds) = change {
            let engine = Arc::new(start(seconds));
            *lock(&self.engine) = Some(engine);
        }
        changed(change);
        change
    }
}

impl RecorderState {
    fn replays(&self) -> MutexGuard<'_, ReplayStore> {
        lock(&self.replays)
    }

    #[cfg(windows)]
    fn snapshot(&self) -> Result<Vec<Track>, ReplayError> {
        let engine = self.engine.running().ok_or(ReplayError::Disabled)?;
        Ok(engine.snapshot())
    }

    #[cfg(not(windows))]
    fn snapshot(&self) -> Result<Vec<Track>, ReplayError> {
        Err(ReplayError::Unavailable)
    }

    /// Saves the replay of the last seconds: each lane holding sound becomes
    /// a FLAC file, kept for the board in place of any replay waiting.
    /// Encoding takes a moment: never on the main thread.
    pub fn save(&self, saved_at_ms: u64) -> Result<ReplayInfo, ReplayError> {
        let since = self.replays().clears();
        let tracks = self.snapshot()?;
        self.keep(&tracks, saved_at_ms, since)
    }

    /// Encodes `tracks` and keeps them as the replay waiting for the board,
    /// unless the recorder was turned off after the replay store counted
    /// `since` clears: what it kept went with it. A replay refused (nothing
    /// heard, over the quota) leaves the one waiting in place.
    fn keep(
        &self,
        tracks: &[Track],
        saved_at_ms: u64,
        since: u64,
    ) -> Result<ReplayInfo, ReplayError> {
        let files = replay::encode_tracks(tracks)?;
        let mut replays = self.replays();
        if replays.clears() != since {
            return Err(ReplayError::Disabled);
        }
        Ok(replays.put(files, saved_at_ms))
    }

    /// Brings the recorder in line with `settings()`, read once every change
    /// before this one is done. A recorder started reads the soundboard's
    /// mix from the taps `mix` gives.
    #[cfg(windows)]
    fn follow(
        &self,
        settings: impl FnOnce() -> RecorderSettings,
        mix: impl Fn() -> Option<MixTap> + Send + 'static,
    ) {
        self.engine.follow(
            settings,
            capture::Engine::seconds,
            |seconds| capture::Engine::start(seconds, mix),
            |change| self.changed(change),
        );
    }

    #[cfg(not(windows))]
    fn follow(
        &self,
        _settings: impl FnOnce() -> RecorderSettings,
        _mix: impl Fn() -> Option<MixTap> + Send + 'static,
    ) {
    }

    /// After a change of the engine: a recorder turned off keeps nothing,
    /// not even the replay waiting for the board.
    #[cfg(any(windows, test))]
    fn changed(&self, change: EngineChange) {
        match change {
            EngineChange::Keep => {}
            EngineChange::Stop => {
                self.replays().clear();
                tracing::info!("enregistreur arrêté");
            }
            EngineChange::Start(seconds) => tracing::info!(seconds, "enregistreur démarré"),
        }
    }

    /// The replay waiting for the board, if any.
    pub fn pending_replay(&self) -> Option<ReplayInfo> {
        self.replays().pending()
    }

    /// File `index` of replay `id`, while it waits.
    pub fn replay_track(&self, id: u64, index: usize) -> Option<Vec<u8>> {
        self.replays().track(id, index).map(<[u8]>::to_vec)
    }

    /// Forgets replay `id` once the board has its files.
    pub fn discard_replay(&self, id: u64) -> bool {
        self.replays().discard(id)
    }

    /// What the settings page shows.
    pub fn status(&self) -> RecorderStatus {
        #[cfg(windows)]
        {
            match self.engine.running() {
                Some(engine) => RecorderStatus {
                    available: true,
                    running: true,
                    seconds: engine.seconds(),
                    lanes: engine
                        .lanes()
                        .into_iter()
                        .map(|lane| LaneView {
                            lane: lane.lane.name(),
                            label: lane.label,
                        })
                        .collect(),
                    memory_bytes: engine.memory_bytes(),
                },
                None => stopped(true),
            }
        }
        #[cfg(not(windows))]
        stopped(false)
    }
}

/// What the settings page shows of the recorder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecorderStatus {
    /// The recorder can run on this system (Windows).
    pub available: bool,
    pub running: bool,
    /// Seconds kept by the running recorder (0 when stopped).
    pub seconds: u32,
    /// The lanes in use, in lane order.
    pub lanes: Vec<LaneView>,
    /// Memory taken by the samples kept.
    pub memory_bytes: usize,
}

/// One lane in use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneView {
    /// `A1`…`A8`.
    pub lane: String,
    pub label: String,
}

/// What the recorder must do to follow its settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineChange {
    Keep,
    /// Start (again) with this length: what was kept is lost.
    Start(u32),
    Stop,
}

/// `running`: the length of the recorder running, if one runs.
pub fn engine_change(running: Option<u32>, settings: RecorderSettings) -> EngineChange {
    let mut wanted = settings;
    wanted.normalize();
    match (running, wanted.enabled) {
        (None, false) => EngineChange::Keep,
        (Some(_), false) => EngineChange::Stop,
        (Some(seconds), true) if seconds == wanted.seconds => EngineChange::Keep,
        (_, true) => EngineChange::Start(wanted.seconds),
    }
}

/// Brings the recorder in line with the saved settings: at launch, after
/// each settings change. Off the calling thread: stopping waits for the
/// capture threads. Each run reads the settings once the run before it is
/// done, so the last change saved always wins.
pub fn apply_settings(app: &AppHandle<Wry>) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let soundboard = app.clone();
        app.state::<RecorderState>().follow(
            || app.state::<AppState>().config_snapshot().recorder,
            move || crate::soundboard::mix_tap(&soundboard),
        );
    });
}

/// Stops the recorder when the overlay quits, after any change under way.
pub fn shutdown(app: &AppHandle<Wry>) {
    app.state::<RecorderState>().follow(
        || RecorderSettings {
            enabled: false,
            ..RecorderSettings::default()
        },
        || None,
    );
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Saves the replay of the last seconds, then announces it to the board.
pub fn save_and_announce(app: &AppHandle<Wry>) -> Result<ReplayInfo, ReplayError> {
    let info = app.state::<RecorderState>().save(unix_ms())?;
    tracing::info!(id = info.id, tracks = info.tracks.len(), "replay sauvé");
    if let Err(error) = crate::events::emit_recorder_replay(app, &info) {
        tracing::debug!(%error, "échec d'émission de overlay://recorder-replay");
    }
    Ok(info)
}

/// The « sauver le replay » shortcut: saves off the calling thread (encoding
/// takes a moment) and tells the board when it could not.
pub fn save_from_shortcut(app: &AppHandle<Wry>) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(error) = save_and_announce(&app) {
            tracing::info!(code = error.code(), "replay non sauvé par le raccourci");
            if let Err(emit) = crate::events::emit_recorder_save_failed(&app, error) {
                tracing::debug!(%emit, "échec d'émission de overlay://recorder-save-failed");
            }
        }
    });
}

fn stopped(available: bool) -> RecorderStatus {
    RecorderStatus {
        available,
        running: false,
        seconds: 0,
        lanes: Vec::new(),
        memory_bytes: 0,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    fn settings(enabled: bool, seconds: u32) -> RecorderSettings {
        RecorderSettings { enabled, seconds }
    }

    #[test]
    fn the_recorder_starts_and_stops_with_its_setting() {
        assert_eq!(engine_change(None, settings(false, 30)), EngineChange::Keep);
        assert_eq!(
            engine_change(None, settings(true, 30)),
            EngineChange::Start(30)
        );
        assert_eq!(
            engine_change(Some(30), settings(false, 30)),
            EngineChange::Stop
        );
        assert_eq!(
            engine_change(Some(30), settings(true, 30)),
            EngineChange::Keep
        );
    }

    #[test]
    fn a_new_length_restarts_the_recorder() {
        assert_eq!(
            engine_change(Some(30), settings(true, 60)),
            EngineChange::Start(60)
        );
        // Only a running recorder restarts; a stopped one stays stopped.
        assert_eq!(engine_change(None, settings(false, 60)), EngineChange::Keep);
        assert_eq!(
            engine_change(Some(30), settings(false, 60)),
            EngineChange::Stop
        );
    }

    #[test]
    fn the_length_followed_is_the_bounded_one() {
        assert_eq!(
            engine_change(None, settings(true, 500)),
            EngineChange::Start(120)
        );
        assert_eq!(
            engine_change(Some(120), settings(true, 500)),
            EngineChange::Keep
        );
        assert_eq!(
            engine_change(Some(5), settings(true, 0)),
            EngineChange::Keep
        );
    }

    #[test]
    fn a_stopped_recorder_reports_nothing_kept() {
        let status = stopped(true);
        assert!(status.available && !status.running);
        assert_eq!((status.seconds, status.memory_bytes), (0, 0));
        assert!(status.lanes.is_empty());
        let value = serde_json::to_value(stopped(false)).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "available": false,
                "running": false,
                "seconds": 0,
                "lanes": [],
                "memoryBytes": 0,
            })
        );
    }

    /// Half a second of a constant level on lane A1: never real sound.
    fn heard() -> Vec<Track> {
        vec![Track {
            lane: lc_recorder::Lane::MIC,
            label: lc_recorder::MIC_LABEL.to_owned(),
            channels: 1,
            samples: vec![8_000; 24_000],
        }]
    }

    #[test]
    fn a_replay_kept_waits_for_the_board_until_it_takes_it() {
        let state = RecorderState::default();
        assert_eq!(state.pending_replay(), None);
        let info = state.keep(&heard(), 1_234, 0).unwrap();
        assert_eq!((info.saved_at_ms, info.tracks.len()), (1_234, 1));
        assert_eq!(state.pending_replay(), Some(info.clone()));
        let file = state.replay_track(info.id, 0).unwrap();
        assert!(file.starts_with(b"fLaC"));
        assert_eq!(file.len(), info.tracks[0].bytes);
        // Reading a file does not take the replay away.
        assert_eq!(state.replay_track(info.id, 0), Some(file));
        assert_eq!(state.replay_track(info.id, 1), None);
        assert_eq!(state.replay_track(info.id + 1, 0), None);
        assert!(!state.discard_replay(info.id + 1));
        assert!(state.discard_replay(info.id));
        assert_eq!(state.pending_replay(), None);
        assert_eq!(state.replay_track(info.id, 0), None);
        assert!(!state.discard_replay(info.id));
    }

    #[test]
    fn a_replay_refused_leaves_the_one_waiting() {
        let state = RecorderState::default();
        let info = state.keep(&heard(), 1, 0).unwrap();
        assert_eq!(state.keep(&[], 2, 0), Err(ReplayError::NothingHeard));
        assert_eq!(state.pending_replay(), Some(info));
    }

    #[test]
    fn without_a_running_recorder_a_save_says_why() {
        let state = RecorderState::default();
        let expected = if cfg!(windows) {
            ReplayError::Disabled
        } else {
            ReplayError::Unavailable
        };
        assert_eq!(state.save(1), Err(expected));
        assert_eq!(state.pending_replay(), None);
        assert_eq!(state.status(), stopped(cfg!(windows)));
    }

    #[test]
    fn turning_the_recorder_off_forgets_the_replay_waiting() {
        let state = RecorderState::default();
        state.keep(&heard(), 1, 0).unwrap();
        state.changed(EngineChange::Keep);
        state.changed(EngineChange::Start(60));
        assert!(state.pending_replay().is_some(), "only stopping forgets it");
        state.changed(EngineChange::Stop);
        assert_eq!(state.pending_replay(), None);
    }

    #[test]
    fn a_save_that_ends_after_the_recorder_stopped_is_not_kept() {
        let state = RecorderState::default();
        let since = state.replays().clears();
        // Turned off while the save was encoding.
        state.changed(EngineChange::Stop);
        assert_eq!(state.keep(&heard(), 1, since), Err(ReplayError::Disabled));
        assert_eq!(state.pending_replay(), None);
        // A save begun after the stop is kept.
        let since = state.replays().clears();
        assert!(state.keep(&heard(), 2, since).is_ok());
        assert!(state.pending_replay().is_some());
    }

    /// An engine that does nothing; its stop may wait for the test.
    struct Fake {
        seconds: u32,
        /// Told when the stop begins, then waited on to end it.
        stop: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    }

    impl Fake {
        fn new(seconds: u32) -> Fake {
            Fake {
                seconds,
                stop: Mutex::new(None),
            }
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            if let Some((begun, end)) = lock(&self.stop).take() {
                let _ = begun.send(());
                let _ = end.recv();
            }
        }
    }

    fn seconds_of(engine: &Fake) -> u32 {
        engine.seconds
    }

    const PATIENCE: Duration = Duration::from_secs(5);

    #[test]
    fn the_engine_follows_the_settings() {
        let slot = EngineSlot::<Fake>::default();
        let mut seen = Vec::new();
        let mut follow = |settings: RecorderSettings| {
            slot.follow(
                || settings,
                seconds_of,
                Fake::new,
                |change| {
                    seen.push(change);
                },
            )
        };
        assert_eq!(follow(settings(true, 30)), EngineChange::Start(30));
        assert_eq!(follow(settings(true, 30)), EngineChange::Keep);
        assert_eq!(follow(settings(true, 60)), EngineChange::Start(60));
        assert_eq!(slot.running().map(|engine| engine.seconds), Some(60));
        assert_eq!(follow(settings(false, 60)), EngineChange::Stop);
        assert!(slot.running().is_none());
        assert_eq!(
            seen,
            [
                EngineChange::Start(30),
                EngineChange::Keep,
                EngineChange::Start(60),
                EngineChange::Stop
            ]
        );
    }

    #[test]
    fn each_change_reads_the_settings_once_the_one_before_is_done() {
        let slot = Arc::new(EngineSlot::<Fake>::default());
        let (starting, started) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let first = {
            let slot = Arc::clone(&slot);
            thread::spawn(move || {
                slot.follow(
                    || settings(true, 30),
                    seconds_of,
                    |seconds| {
                        starting.send(()).unwrap();
                        released.recv().unwrap();
                        Fake::new(seconds)
                    },
                    |_| {},
                )
            })
        };
        started.recv_timeout(PATIENCE).unwrap();
        let (reading, read) = mpsc::channel();
        let second = {
            let slot = Arc::clone(&slot);
            thread::spawn(move || {
                slot.follow(
                    move || {
                        reading.send(()).unwrap();
                        settings(true, 60)
                    },
                    seconds_of,
                    Fake::new,
                    |_| {},
                )
            })
        };
        assert_eq!(
            read.recv_timeout(Duration::from_millis(300)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "settings read while another change was under way"
        );
        release.send(()).unwrap();
        assert_eq!(first.join().unwrap(), EngineChange::Start(30));
        read.recv_timeout(PATIENCE).unwrap();
        // The second change saw the engine of the first one.
        assert_eq!(second.join().unwrap(), EngineChange::Start(60));
        assert_eq!(slot.running().map(|engine| engine.seconds), Some(60));
    }

    #[test]
    fn a_stop_under_way_never_holds_up_the_readers() {
        let slot = Arc::new(EngineSlot::<Fake>::default());
        slot.follow(|| settings(true, 30), seconds_of, Fake::new, |_| {});
        let (begun, stop_begun) = mpsc::channel();
        let (end, ended) = mpsc::channel();
        *lock(&slot.running().unwrap().stop) = Some((begun, ended));
        let stopping = {
            let slot = Arc::clone(&slot);
            thread::spawn(move || {
                slot.follow(|| settings(false, 30), seconds_of, Fake::new, |_| {})
            })
        };
        stop_begun.recv_timeout(PATIENCE).unwrap();
        let (answer, answered) = mpsc::channel();
        {
            let slot = Arc::clone(&slot);
            let _reader = thread::spawn(move || answer.send(slot.running().is_none()));
        }
        assert_eq!(
            answered.recv_timeout(Duration::from_secs(2)),
            Ok(true),
            "a reader waited for the capture threads to stop"
        );
        end.send(()).unwrap();
        assert_eq!(stopping.join().unwrap(), EngineChange::Stop);
    }

    #[test]
    fn the_save_time_is_milliseconds_since_the_epoch() {
        let ms = unix_ms();
        // 2023-11-14 and 2100-01-01.
        assert!(ms > 1_700_000_000_000 && ms < 4_102_444_800_000, "{ms}");
    }
}
