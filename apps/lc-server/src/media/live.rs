//! Live relays: one per live being played, shared by every overlay.
//!
//! A live is never stored. While its job plays, the server reads the
//! platform's streams with ffmpeg (copied, never re-encoded, see
//! [`lc_media::live::relay_args`]) and hands the fragmented MP4 to every
//! overlay on `GET /overlay/live/{jobId}`: first the init segment and the
//! last [`JOIN_FRAGMENTS`] fragments, so a player that joins late starts at
//! once on a key frame with a few seconds in hand, then each new fragment as
//! it comes.
//!
//! * The hub starts a relay when the job is dispatched and stops it with the
//!   job ([`LiveRelays::ensure`], [`LiveRelays::stop`]). A request for a live
//!   whose relay is gone (server restarted, relay idle) starts it again.
//! * When ffmpeg stops, the live is probed again: still running, the relay
//!   starts over (each overlay reconnects and gets the new init segment);
//!   over, the live is marked `OFFLINE` and its job is stopped with
//!   `live_ended` through the [`LiveEnder`] installed by the router.
//! * A relay nobody reads for [`RELAY_IDLE_STOP`] stops; the next request
//!   starts it again. A player waiting for the first image counts as reading.
//! * A Twitch live is fed segment by segment: [`lc_media::twitch::feed_live`]
//!   reads its HLS playlist, leaves the stitched ads out and writes the
//!   live's own MPEG-TS segments to ffmpeg's standard input. The ads never
//!   reach the reader, and the switch from ad to live no longer kills ffmpeg.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use lc_db::Db;
use lc_domain::{Clock, GuildId, LiveStatus, MediaAssetId, PlaybackJobId, SystemClock};
use lc_media::config::MediaConfig;
use lc_media::live::{
    live_platform, probe_live, relay_args, relay_args_from_stdin, LivePlatform, LiveProbe,
    LiveStream, Mp4Chunk, Mp4FragmentSplitter,
};
use lc_media::twitch::feed_live;
use tokio::io::AsyncReadExt;
use tokio::sync::{broadcast, watch, Notify};
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::media::settings::media_config_with_runtime;
use crate::runtime::Runtime;

/// A probe made when the live was added or triggered is reused by the relay
/// for this long (the stream URLs it names stay valid much longer).
pub const PROBE_REUSE: Duration = Duration::from_secs(60);

/// A relay nobody reads or waits for this long stops.
#[cfg(not(test))]
pub const RELAY_IDLE_STOP: Duration = Duration::from_secs(120);
#[cfg(test)]
pub const RELAY_IDLE_STOP: Duration = Duration::from_millis(1_500);

/// How often a relay checks whether anybody still reads it.
#[cfg(not(test))]
const IDLE_CHECK: Duration = Duration::from_secs(5);
#[cfg(test)]
const IDLE_CHECK: Duration = Duration::from_millis(100);

/// Longest wait of a new reader for the init segment.
pub const INIT_WAIT: Duration = Duration::from_secs(45);

/// Fragments a joining player receives at once. The platforms deliver their
/// live in segments of a few seconds and ffmpeg cuts one fragment per key
/// frame, so fragments come in bursts (one every ~5 s on YouTube): with the
/// latest one only, a player ran dry before the next burst and froze. Three
/// put it a few fragments behind the live, with that much buffer.
const JOIN_FRAGMENTS: usize = 3;

/// Fragments kept for a reader that is behind; past this it is dropped and
/// its player reconnects.
const FRAGMENT_BACKLOG: usize = 32;

/// Restarts of ffmpeg in a row allowed while the platform still says the
/// live runs.
const MAX_RESTARTS: u32 = 5;

/// A run of ffmpeg this long was not a failed start: the restarts in a row
/// count again from zero.
#[cfg(not(test))]
const STABLE_RUN: Duration = Duration::from_secs(60);
#[cfg(test)]
const STABLE_RUN: Duration = Duration::from_millis(700);

/// Failed probes in a row before the relay gives up.
const MAX_PROBE_FAILURES: u32 = 3;

/// Pause before a restart.
#[cfg(not(test))]
const RESTART_DELAY: Duration = Duration::from_secs(2);
#[cfg(test)]
const RESTART_DELAY: Duration = Duration::from_millis(500);

/// Last bytes of ffmpeg's error output kept for the logs.
const STDERR_TAIL_BYTES: usize = 2_048;

/// Stops the job of a live that ended on its platform.
pub trait LiveEnder: Send + Sync {
    /// The live of `job_id` is over: stop the job everywhere.
    fn live_ended<'a>(
        &'a self,
        guild_id: &'a GuildId,
        job_id: PlaybackJobId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// Probes kept for the relay that follows (asset → probe, taken at).
static RECENT_PROBES: Mutex<Option<HashMap<MediaAssetId, (Instant, LiveStream)>>> =
    Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keeps a fresh probe of a live for the relay about to start.
pub fn remember_probe(asset_id: MediaAssetId, stream: LiveStream) {
    let mut probes = lock(&RECENT_PROBES);
    let probes = probes.get_or_insert_with(HashMap::new);
    probes.retain(|_, (taken_at, _)| taken_at.elapsed() < PROBE_REUSE);
    probes.insert(asset_id, (Instant::now(), stream));
}

/// A probe of this live made less than [`PROBE_REUSE`] ago (used once).
fn take_recent_probe(asset_id: MediaAssetId) -> Option<LiveStream> {
    let mut probes = lock(&RECENT_PROBES);
    let (taken_at, stream) = probes.as_mut()?.remove(&asset_id)?;
    (taken_at.elapsed() < PROBE_REUSE).then_some(stream)
}

/// What a relay is playing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveTarget {
    /// Guild of the job.
    pub guild_id: GuildId,
    /// Job playing the live.
    pub job_id: PlaybackJobId,
    /// Live asset.
    pub asset_id: MediaAssetId,
    /// Link of the live (probed again on every start).
    pub source_url: String,
}

/// Every running relay, by job.
pub struct LiveRelays {
    config: Arc<Config>,
    runtime: Arc<Runtime>,
    db: OnceLock<Db>,
    ender: OnceLock<Arc<dyn LiveEnder>>,
    relays: Mutex<HashMap<PlaybackJobId, Arc<Relay>>>,
}

impl std::fmt::Debug for LiveRelays {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LiveRelays")
            .field("relays", &lock(&self.relays).len())
            .finish_non_exhaustive()
    }
}

impl LiveRelays {
    /// No relay yet.
    pub fn new(config: Arc<Config>, runtime: Arc<Runtime>) -> Self {
        Self {
            config,
            runtime,
            db: OnceLock::new(),
            ender: OnceLock::new(),
            relays: Mutex::new(HashMap::new()),
        }
    }

    /// Database where the live status is written.
    pub fn install_db(&self, db: Db) {
        drop(self.db.set(db));
    }

    /// Who stops the job of a live that ended.
    pub fn install_ender(&self, ender: Arc<dyn LiveEnder>) {
        drop(self.ender.set(ender));
    }

    /// Number of running relays.
    pub fn running(&self) -> usize {
        lock(&self.relays).len()
    }

    /// `true` when a relay plays this job.
    pub fn is_running(&self, job_id: PlaybackJobId) -> bool {
        lock(&self.relays).contains_key(&job_id)
    }

    /// The relay playing this job, if any.
    #[cfg(test)]
    pub(crate) fn relay(&self, job_id: PlaybackJobId) -> Option<Arc<Relay>> {
        lock(&self.relays).get(&job_id).cloned()
    }

    /// Starts the relay of a job unless it already runs.
    pub fn ensure(self: &Arc<Self>, target: LiveTarget) -> Arc<Relay> {
        let mut relays = lock(&self.relays);
        if let Some(relay) = relays.get(&target.job_id) {
            return Arc::clone(relay);
        }
        let relay = Arc::new(Relay::new(target.clone()));
        relays.insert(target.job_id, Arc::clone(&relay));
        drop(relays);
        info!(
            guild = target.guild_id.as_str(),
            job = %target.job_id,
            source = %target.source_url,
            "relais de direct démarré"
        );
        let relays = Arc::clone(self);
        let task_relay = Arc::clone(&relay);
        tokio::spawn(async move {
            relays.run(&task_relay).await;
            relays.forget(&task_relay);
        });
        relay
    }

    /// Stops the relay of a job (`None`: every relay of the guild).
    pub fn stop(&self, guild_id: &GuildId, job_id: Option<PlaybackJobId>) {
        let stopped: Vec<Arc<Relay>> = {
            let mut relays = lock(&self.relays);
            let ids: Vec<PlaybackJobId> = relays
                .values()
                .filter(|relay| {
                    relay.target.guild_id == *guild_id
                        && job_id.is_none_or(|job_id| relay.target.job_id == job_id)
                })
                .map(|relay| relay.target.job_id)
                .collect();
            ids.iter().filter_map(|id| relays.remove(id)).collect()
        };
        for relay in stopped {
            debug!(job = %relay.target.job_id, "relais de direct arrêté");
            relay.shut_down();
        }
    }

    /// Removes a relay whose task ended, unless another took its place.
    fn forget(&self, relay: &Arc<Relay>) {
        let mut relays = lock(&self.relays);
        if relays
            .get(&relay.target.job_id)
            .is_some_and(|current| Arc::ptr_eq(current, relay))
        {
            relays.remove(&relay.target.job_id);
        }
        drop(relays);
        relay.shut_down();
    }

    fn media_config(&self) -> MediaConfig {
        media_config_with_runtime(&self.config, &self.runtime)
    }

    /// Body of a relay: probe, copy, start over while the live runs.
    async fn run(&self, relay: &Arc<Relay>) {
        let target = &relay.target;
        let mut restarts = 0u32;
        let mut probe_failures = 0u32;
        let mut first = true;
        loop {
            if relay.is_stopped() {
                return;
            }
            let probe = match first.then(|| take_recent_probe(target.asset_id)).flatten() {
                Some(stream) => Ok(LiveProbe::Online(stream)),
                None => probe_live(&self.media_config(), &target.source_url).await,
            };
            first = false;
            if relay.is_stopped() {
                return;
            }
            let stream = match probe {
                Ok(LiveProbe::Online(stream)) => {
                    probe_failures = 0;
                    self.record_status(target.asset_id, LiveStatus::Online)
                        .await;
                    stream
                }
                Ok(LiveProbe::Offline) => {
                    info!(job = %target.job_id, "direct terminé sur sa plateforme");
                    self.end(target).await;
                    return;
                }
                Err(error) => {
                    probe_failures += 1;
                    warn!(
                        job = %target.job_id,
                        failures = probe_failures,
                        "sonde du direct en échec : {error}"
                    );
                    if probe_failures >= MAX_PROBE_FAILURES {
                        self.end(target).await;
                        return;
                    }
                    if !relay.pause(RESTART_DELAY).await {
                        return;
                    }
                    continue;
                }
            };
            let copy_started = Instant::now();
            match self.copy(relay, &stream).await {
                CopyEnd::Stopped => return,
                CopyEnd::Idle => {
                    info!(job = %target.job_id, "relais de direct sans lecteur : arrêt");
                    return;
                }
                CopyEnd::StreamEnded => {}
            }
            relay.restart_generation();
            if copy_started.elapsed() >= STABLE_RUN {
                restarts = 0;
            }
            restarts += 1;
            if restarts > MAX_RESTARTS {
                warn!(job = %target.job_id, "relais de direct relancé trop souvent : arrêt");
                self.end(target).await;
                return;
            }
            if !relay.pause(RESTART_DELAY).await {
                return;
            }
        }
    }

    /// The live is over: `OFFLINE`, and its job stops everywhere.
    async fn end(&self, target: &LiveTarget) {
        self.record_status(target.asset_id, LiveStatus::Offline)
            .await;
        if let Some(ender) = self.ender.get() {
            ender.live_ended(&target.guild_id, target.job_id).await;
        }
    }

    async fn record_status(&self, asset_id: MediaAssetId, status: LiveStatus) {
        let Some(db) = self.db.get() else {
            return;
        };
        if let Err(error) = db
            .media_assets()
            .set_live_status(asset_id, status, SystemClock.now())
            .await
        {
            warn!(asset = %asset_id, "statut du direct non enregistré : {error}");
        }
    }

    /// Runs ffmpeg on the live's streams and hands its fragments out.
    async fn copy(&self, relay: &Arc<Relay>, stream: &LiveStream) -> CopyEnd {
        let ffmpeg = self.media_config().tools.ffmpeg;
        // A Twitch live comes with stitched ads that kill ffmpeg when the
        // stream switches back to the live: read its playlist ourselves and
        // feed only the live's own segments on ffmpeg's standard input.
        let feed = live_platform(&relay.target.source_url) == Some(LivePlatform::Twitch)
            && stream.inputs.len() == 1;
        let args = if feed {
            relay_args_from_stdin()
        } else {
            relay_args(&stream.inputs)
        };
        let stdin = if feed { Stdio::piped() } else { Stdio::null() };
        let mut child = match tokio::process::Command::new(&ffmpeg)
            .args(args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                warn!(job = %relay.target.job_id, "ffmpeg du relais introuvable : {error}");
                return CopyEnd::StreamEnded;
            }
        };
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take())
        else {
            return CopyEnd::StreamEnded;
        };
        // The feeder owns the pipe: when it ends, stdin is dropped, ffmpeg
        // sees EOF and the copy ends as `CopyEnd::StreamEnded`.
        let feeder = if feed {
            match child.stdin.take() {
                Some(mut stdin) => {
                    let job_id = relay.target.job_id;
                    let url = stream.inputs[0].url.clone();
                    let headers = stream.inputs[0].headers.clone();
                    Some(tokio::spawn(async move {
                        let client = reqwest::Client::new();
                        match feed_live(&client, &url, &headers, &mut stdin).await {
                            Ok(()) => info!(job = %job_id, "flux Twitch terminé"),
                            Err(error) => {
                                warn!(job = %job_id, "flux Twitch interrompu : {error}")
                            }
                        }
                    }))
                }
                None => return CopyEnd::StreamEnded,
            }
        } else {
            None
        };
        let stderr_tail = tokio::spawn(async move {
            let mut tail = Vec::new();
            let mut chunk = [0u8; 1_024];
            while let Ok(read) = stderr.read(&mut chunk).await {
                if read == 0 {
                    break;
                }
                tail.extend_from_slice(&chunk[..read]);
                let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                tail.drain(..excess);
            }
            String::from_utf8_lossy(&tail).into_owned()
        });
        let mut splitter = Mp4FragmentSplitter::new();
        let mut buffer = vec![0u8; 64 * 1_024];
        let mut stop = relay.stop_rx.clone();
        let mut idle_check = tokio::time::interval(IDLE_CHECK);
        let end = loop {
            tokio::select! {
                _ = stop.changed() => break CopyEnd::Stopped,
                _ = idle_check.tick() => {
                    if relay.idle_for() >= RELAY_IDLE_STOP {
                        break CopyEnd::Idle;
                    }
                }
                read = stdout.read(&mut buffer) => {
                    let read = match read {
                        Ok(0) | Err(_) => break CopyEnd::StreamEnded,
                        Ok(read) => read,
                    };
                    match splitter.push(&buffer[..read]) {
                        Ok(chunks) => {
                            for chunk in chunks {
                                relay.publish(chunk);
                            }
                        }
                        Err(error) => {
                            warn!(job = %relay.target.job_id, "flux du relais illisible : {error}");
                            break CopyEnd::StreamEnded;
                        }
                    }
                }
            }
        };
        if let Some(feeder) = feeder {
            feeder.abort();
        }
        drop(child.kill().await);
        if end == CopyEnd::StreamEnded {
            let tail = stderr_tail.await.unwrap_or_default();
            info!(
                job = %relay.target.job_id,
                ffmpeg = tail.trim(),
                "flux du direct interrompu"
            );
        } else {
            stderr_tail.abort();
        }
        end
    }
}

/// Why a copy stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyEnd {
    /// The relay was stopped (job over).
    Stopped,
    /// Nobody read or waited for the relay for [`RELAY_IDLE_STOP`].
    Idle,
    /// ffmpeg stopped: the stream broke or the live ended.
    StreamEnded,
}

/// One live being relayed.
pub struct Relay {
    target: LiveTarget,
    state: Mutex<RelayState>,
    changed: Notify,
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
}

struct RelayState {
    /// Init segment of the current ffmpeg run.
    init: Option<Bytes>,
    /// Last complete fragments (at most [`JOIN_FRAGMENTS`]), sent first to
    /// a new reader.
    recent: VecDeque<Bytes>,
    /// New fragments of the current run (`None` once stopped).
    fragments: Option<broadcast::Sender<Bytes>>,
    /// `subscribe` calls waiting for the init segment: a player waiting for
    /// the first image keeps the relay alive.
    waiting: usize,
    /// Readers connected.
    readers: usize,
    /// Since when nobody reads (start of the relay included); ignored by
    /// [`Relay::idle_for`] while somebody waits for the init.
    unread_since: Option<Instant>,
}

/// Keeps a [`Relay::subscribe`] call counted as waiting however it ends:
/// reader, relay stopped, timeout or cancelled future.
struct WaitingGuard<'a> {
    relay: &'a Relay,
}

impl Drop for WaitingGuard<'_> {
    fn drop(&mut self) {
        self.relay.waiter_left();
    }
}

impl Relay {
    fn new(target: LiveTarget) -> Self {
        let (stop_tx, stop_rx) = watch::channel(false);
        Self {
            target,
            state: Mutex::new(RelayState {
                init: None,
                recent: VecDeque::with_capacity(JOIN_FRAGMENTS),
                fragments: Some(broadcast::channel(FRAGMENT_BACKLOG).0),
                waiting: 0,
                readers: 0,
                unread_since: Some(Instant::now()),
            }),
            changed: Notify::new(),
            stop_tx,
            stop_rx,
        }
    }

    /// What the relay plays.
    pub fn target(&self) -> &LiveTarget {
        &self.target
    }

    fn is_stopped(&self) -> bool {
        *self.stop_rx.borrow()
    }

    /// Stops the relay: ffmpeg is killed and every reader's response ends.
    fn shut_down(&self) {
        self.stop_tx.send_replace(true);
        let mut state = lock(&self.state);
        state.init = None;
        state.recent.clear();
        state.fragments = None;
        drop(state);
        self.changed.notify_waiters();
    }

    /// Waits `delay` unless the relay stops first (`false`).
    async fn pause(&self, delay: Duration) -> bool {
        let mut stop = self.stop_rx.clone();
        tokio::select! {
            _ = stop.changed() => false,
            () = tokio::time::sleep(delay) => !self.is_stopped(),
        }
    }

    /// A new ffmpeg run: readers of the previous one end and reconnect.
    fn restart_generation(&self) {
        let mut state = lock(&self.state);
        state.init = None;
        state.recent.clear();
        if state.fragments.is_some() {
            state.fragments = Some(broadcast::channel(FRAGMENT_BACKLOG).0);
        }
        drop(state);
        self.changed.notify_waiters();
    }

    fn publish(&self, chunk: Mp4Chunk) {
        let mut state = lock(&self.state);
        match chunk {
            Mp4Chunk::Init(bytes) => {
                state.init = Some(Bytes::from(bytes));
                drop(state);
                self.changed.notify_waiters();
            }
            Mp4Chunk::Fragment(bytes) => {
                let bytes = Bytes::from(bytes);
                if state.recent.len() == JOIN_FRAGMENTS {
                    state.recent.pop_front();
                }
                state.recent.push_back(bytes.clone());
                if let Some(fragments) = &state.fragments {
                    // No reader is not an error.
                    drop(fragments.send(bytes));
                }
            }
        }
    }

    fn idle_for(&self) -> Duration {
        let state = lock(&self.state);
        if state.waiting > 0 {
            return Duration::ZERO;
        }
        state
            .unread_since
            .map_or(Duration::ZERO, |since| since.elapsed())
    }

    /// Registers this call as waiting for the init segment; the guard
    /// unregisters it whenever the call ends.
    fn start_waiting(&self) -> WaitingGuard<'_> {
        lock(&self.state).waiting += 1;
        WaitingGuard { relay: self }
    }

    /// A waiting call ended without becoming a reader: once the last one is
    /// gone and no reader remains, the idle delay counts from now.
    fn waiter_left(&self) {
        let mut state = lock(&self.state);
        state.waiting = state.waiting.saturating_sub(1);
        if state.waiting == 0 && state.readers == 0 {
            state.unread_since = Some(Instant::now());
        }
    }

    /// A new reader: the init segment and recent fragments once available,
    /// then every new fragment. `None` when the relay stopped or produced
    /// nothing within [`INIT_WAIT`]. The call is counted as a waiting player
    /// until it ends, so the relay is not idle while it waits.
    pub async fn subscribe(self: &Arc<Self>) -> Option<LiveReader> {
        let _waiting = self.start_waiting();
        let deadline = tokio::time::Instant::now() + INIT_WAIT;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = lock(&self.state);
                let fragments = state.fragments.as_ref()?;
                if let Some(init) = state.init.clone() {
                    let receiver = fragments.subscribe();
                    let mut head = init.to_vec();
                    for fragment in &state.recent {
                        head.extend_from_slice(fragment);
                    }
                    state.readers += 1;
                    state.unread_since = None;
                    return Some(LiveReader {
                        relay: Arc::clone(self),
                        head: Some(Bytes::from(head)),
                        receiver,
                    });
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }

    fn reader_left(&self) {
        let mut state = lock(&self.state);
        state.readers = state.readers.saturating_sub(1);
        if state.readers == 0 {
            state.unread_since = Some(Instant::now());
        }
    }
}

/// One overlay reading a relay.
pub struct LiveReader {
    relay: Arc<Relay>,
    head: Option<Bytes>,
    receiver: broadcast::Receiver<Bytes>,
}

impl LiveReader {
    /// Next bytes for this overlay; `None` ends its response (relay stopped
    /// or restarted, or this reader fell too far behind).
    pub async fn next(&mut self) -> Option<Bytes> {
        if let Some(head) = self.head.take() {
            return Some(head);
        }
        self.receiver.recv().await.ok()
    }
}

impl Drop for LiveReader {
    fn drop(&mut self) {
        self.relay.reader_left();
    }
}

/// Fake yt-dlp and ffmpeg for relay tests: copies of the scripts of
/// `src/media/fixtures` in a folder of their own, steered by flag files.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod fake_tools {
    use std::path::{Path, PathBuf};

    /// Init segment of the fake stream (`ftyp` + `moov`).
    pub const INIT: &[u8] = b"\0\0\0\x0cftypisom\0\0\0\x10moovMOOVMOOV";
    /// First fragment of the fake stream.
    pub const FRAGMENT_1: &[u8] = b"\0\0\0\x10moofAAAAAAAA\0\0\0\x0cmdatAAAA";
    /// Second fragment of the fake stream.
    pub const FRAGMENT_2: &[u8] = b"\0\0\0\x10moofBBBBBBBB\0\0\0\x0cmdatBBBB";
    /// A local port nothing listens on, so a relay that reads it fails at
    /// once, without a DNS lookup.
    pub const STREAM_URL: &str = "http://127.0.0.1:9/live.m3u8";

    /// A folder holding a fake yt-dlp and a fake ffmpeg.
    pub struct FakeLiveTools {
        dir: tempfile::TempDir,
    }

    impl FakeLiveTools {
        /// The live runs; ffmpeg writes the stream and exits.
        pub fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/media/fixtures");
            let extension = if cfg!(windows) { "cmd" } else { "sh" };
            for (name, copy) in [
                ("fake-ytdlp-live", "yt-dlp"),
                ("fake-ffmpeg-relay", "ffmpeg"),
            ] {
                let from = fixtures.join(format!("{name}.{extension}"));
                let to = dir.path().join(format!("{copy}.{extension}"));
                // Not `std::fs::copy` on Unix: see `test_script`.
                #[cfg(unix)]
                crate::test_script::write_script(&to, &std::fs::read_to_string(from).unwrap());
                #[cfg(not(unix))]
                std::fs::copy(from, &to).unwrap();
            }
            let stream = [INIT, FRAGMENT_1, FRAGMENT_2].concat();
            std::fs::write(dir.path().join("stream.mp4"), stream).unwrap();
            // The Linux script copies its standard input with `cat`.
            if cfg!(windows) {
                install_copier();
            }
            let tools = Self { dir };
            tools.set_stream_url(STREAM_URL);
            tools
        }

        /// Points the fake live at `url` (the stream the fake ffmpeg reads).
        pub fn set_stream_url(&self, url: &str) {
            // No HTTP headers: a .cmd refuses the line break of ffmpeg's.
            std::fs::write(
                self.dir.path().join("probe.json"),
                format!(r#"{{"live_status": "is_live", "url": "{url}"}}"#),
            )
            .unwrap();
        }

        fn tool(&self, name: &str) -> PathBuf {
            let extension = if cfg!(windows) { "cmd" } else { "sh" };
            self.dir.path().join(format!("{name}.{extension}"))
        }

        /// Server settings that use these tools.
        pub fn config_pairs(&self) -> Vec<(String, String)> {
            vec![
                (
                    "YTDLP_BINARY".to_owned(),
                    self.tool("yt-dlp").display().to_string(),
                ),
                (
                    "FFMPEG_BINARY".to_owned(),
                    self.tool("ffmpeg").display().to_string(),
                ),
            ]
        }

        /// Turns a flag on or off: `hold` (ffmpeg keeps running), `brief`
        /// (ffmpeg runs a second), `pipe` (ffmpeg copies its standard input),
        /// `offline` (the live is over), `broken` (the probe fails).
        pub fn set(&self, flag: &str, on: bool) {
            let path = self.dir.path().join(flag);
            if on {
                std::fs::write(path, b"").unwrap();
            } else {
                drop(std::fs::remove_file(path));
            }
        }

        /// Runs of ffmpeg so far.
        pub fn ffmpeg_runs(&self) -> usize {
            self.lines("runs.log")
        }

        /// Arguments of each ffmpeg run so far, in order.
        pub fn ffmpeg_args(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("runs.log"))
                .map(|text| {
                    text.lines()
                        .filter(|line| !line.trim().is_empty())
                        .map(|line| {
                            line.strip_prefix("run")
                                .unwrap_or(line)
                                .trim_start()
                                .to_owned()
                        })
                        .collect()
                })
                .unwrap_or_default()
        }

        /// Probes of yt-dlp so far.
        pub fn probes(&self) -> usize {
            self.lines("probes.log")
        }

        fn lines(&self, log: &str) -> usize {
            std::fs::read_to_string(self.dir.path().join(log))
                .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
                .unwrap_or(0)
        }
    }

    impl Drop for FakeLiveTools {
        fn drop(&mut self) {
            // A held ffmpeg ends its wait.
            self.set("hold", false);
        }
    }

    /// Command the Windows fake ffmpeg runs to copy its standard input:
    /// this test binary on `tests::copy_stdin_for_the_fake_ffmpeg`.
    const COPIER_ENV: &str = "LC_FAKE_FFMPEG_COPIER";
    /// Set by the fake ffmpeg for the copy it runs, and only there.
    pub(crate) const COPY_ENV: &str = "LC_FAKE_FFMPEG_COPY";
    /// Full name of the ignored test that copies (classified `local` in
    /// `scripts/release/ignored-nightly-tests.json`).
    const COPIER_TEST: &str = "media::live::tests::copy_stdin_for_the_fake_ffmpeg";

    /// Names the copier in the environment the relay's ffmpeg inherits.
    /// Stock Windows has no command that copies binary input as it comes, and
    /// PowerShell, used before, took seconds to start on a loaded machine:
    /// the relays fed on standard input waited that long for their first image.
    fn install_copier() {
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        INSTALLED.call_once(|| {
            let mut command = std::ffi::OsString::from("\"");
            command.push(std::env::current_exe().unwrap());
            command.push(format!("\" --exact {COPIER_TEST} --ignored"));
            // Sound on Windows whatever the other threads do (documentation
            // of `set_var`); the Linux script needs no copier.
            std::env::set_var(COPIER_ENV, command);
        });
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    use lc_domain::{MediaAsset, MediaKind, MediaStatus};

    use super::fake_tools::{FakeLiveTools, COPY_ENV, FRAGMENT_1, FRAGMENT_2, INIT, STREAM_URL};

    /// Longest wait of a relay test for what it expects.
    const WAIT: Duration = Duration::from_secs(20);

    /// Not a test: the copy of the Windows fake ffmpeg, as `cat` makes it on
    /// Linux. Only that script runs it with [`COPY_ENV`] set; a runner that
    /// takes the ignored tests finds nothing to copy and returns. The copy goes
    /// to standard error because libtest prints its own lines on standard
    /// output.
    #[ignore = "copy of the Windows fake ffmpeg, run by that script only"]
    #[test]
    fn copy_stdin_for_the_fake_ffmpeg() {
        if std::env::var_os(COPY_ENV).is_none() {
            return;
        }
        // The relay may stop reading first: a refused write ends the copy.
        drop(std::io::copy(
            &mut std::io::stdin().lock(),
            &mut std::io::stderr().lock(),
        ));
    }

    #[derive(Default)]
    struct RecordingEnder {
        ended: Mutex<Vec<(GuildId, PlaybackJobId)>>,
    }

    impl LiveEnder for RecordingEnder {
        fn live_ended<'a>(
            &'a self,
            guild_id: &'a GuildId,
            job_id: PlaybackJobId,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            lock(&self.ended).push((guild_id.clone(), job_id));
            Box::pin(async {})
        }
    }

    /// Link of the Twitch live the bench plays by default.
    const TWITCH_SOURCE: &str = "https://www.twitch.tv/somechannel";

    struct Bench {
        tools: FakeLiveTools,
        relays: Arc<LiveRelays>,
        ender: Arc<RecordingEnder>,
        db: Db,
        target: LiveTarget,
        _db_dir: tempfile::TempDir,
    }

    impl Bench {
        async fn new(tools: FakeLiveTools) -> Self {
            Self::with_source(tools, TWITCH_SOURCE).await
        }

        /// The same bench for a live found at `source_url`: its platform
        /// decides how the relay reads it.
        async fn with_source(tools: FakeLiveTools, source_url: &str) -> Self {
            let mut pairs = tools.config_pairs();
            pairs.push(("API_URL".to_owned(), "http://127.0.0.1:3000".to_owned()));
            let config = Arc::new(Config::from_pairs(pairs).unwrap());
            let runtime = Arc::new(Runtime::new(Arc::clone(&config)));
            let relays = Arc::new(LiveRelays::new(config, runtime));
            let db_dir = tempfile::tempdir().unwrap();
            let db = Db::open(
                db_dir.path().join("live.sqlite3").as_path(),
                &lc_db::DbConfig::default(),
            )
            .await
            .unwrap();
            let target = target_at(source_url);
            let now = SystemClock.now();
            db.media_assets()
                .insert(&MediaAsset {
                    id: target.asset_id,
                    source_hash: format!("hash-{}", target.asset_id),
                    source_url: target.source_url.clone(),
                    source_title: None,
                    kind: MediaKind::Live,
                    mime: "video/mp4".to_owned(),
                    duration_sec: None,
                    duration_cs: None,
                    width: None,
                    height: None,
                    is_vertical: false,
                    crop: None,
                    storage_path: String::new(),
                    size_bytes: 0,
                    status: MediaStatus::Ready,
                    error: None,
                    last_accessed_at: now,
                    expires_at: now + time::Duration::hours(1),
                    created_at: now,
                })
                .await
                .unwrap();
            relays.install_db(db.clone());
            let ender = Arc::new(RecordingEnder::default());
            relays.install_ender(Arc::clone(&ender) as Arc<dyn LiveEnder>);
            Self {
                tools,
                relays,
                ender,
                db,
                target,
                _db_dir: db_dir,
            }
        }

        async fn status(&self) -> Option<LiveStatus> {
            self.db
                .media_assets()
                .live_status(self.target.asset_id)
                .await
                .unwrap()
                .map(|(status, _)| status)
        }

        fn ended(&self) -> Vec<(GuildId, PlaybackJobId)> {
            lock(&self.ender.ended).clone()
        }
    }

    /// Waits until `condition` holds (panics after [`WAIT`]).
    async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !condition() {
            assert!(Instant::now() < deadline, "attendu en vain : {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A probe as the board's launch leaves it for the relay.
    fn launch_probe(target: &LiveTarget) {
        remember_probe(target.asset_id, live_stream(super::fake_tools::STREAM_URL));
    }

    fn live_stream(url: &str) -> LiveStream {
        let json = format!(r#"{{"live_status": "is_live", "url": "{url}"}}"#);
        match lc_media::live::parse_probe(&json).unwrap() {
            LiveProbe::Online(stream) => stream,
            LiveProbe::Offline => panic!("direct attendu"),
        }
    }

    async fn next(reader: &mut LiveReader) -> Option<Bytes> {
        tokio::time::timeout(WAIT, reader.next())
            .await
            .expect("le lecteur reçoit quelque chose")
    }

    /// A player that joins as soon as the relay starts, as an overlay does
    /// when its job plays: it waits for the first image, then reads, so the
    /// relay is never idle while ffmpeg starts, however long a loaded machine
    /// takes. A test that only watched the relay's state raced its idle stop
    /// ([`RELAY_IDLE_STOP`]): with ffmpeg slower than that, the relay stopped
    /// for want of readers before the second fragment.
    async fn first_player(relay: &Arc<Relay>) -> LiveReader {
        tokio::time::timeout(WAIT, relay.subscribe())
            .await
            .expect("la première image arrive")
            .expect("un lecteur dès le départ")
    }

    fn fragment_2_published(relay: &Relay) -> bool {
        lock(&relay.state).recent.back().map(|bytes| bytes.as_ref()) == Some(FRAGMENT_2)
    }

    #[tokio::test]
    async fn a_relay_hands_out_the_stream_of_ffmpeg_until_its_job_stops() {
        let tools = FakeLiveTools::new();
        tools.set("hold", true);
        let bench = Bench::new(tools).await;
        launch_probe(&bench.target);

        let relay = bench.relays.ensure(bench.target.clone());
        let again = bench.relays.ensure(bench.target.clone());
        assert!(Arc::ptr_eq(&relay, &again), "un seul relais par job");
        assert_eq!(bench.relays.running(), 1);
        assert!(bench.relays.is_running(bench.target.job_id));
        assert!(!bench.relays.is_running(PlaybackJobId::new_v4()));
        assert!(format!("{:?}", bench.relays).contains("relays: 1"));

        let _watching = first_player(&relay).await;
        eventually("le second fragment", || fragment_2_published(&relay)).await;
        // A player that joins late starts with the init and recent fragments.
        let mut reader = relay.subscribe().await.expect("lecteur");
        assert_eq!(
            next(&mut reader).await.unwrap(),
            Bytes::from([INIT, FRAGMENT_1, FRAGMENT_2].concat())
        );
        assert_eq!(bench.status().await, Some(LiveStatus::Online));
        assert_eq!(bench.tools.ffmpeg_runs(), 1);
        assert_eq!(bench.tools.probes(), 0, "la sonde du lancement sert");

        // Another guild, another job: nothing stops.
        let other_guild = GuildId::parse("223456789012345678").unwrap();
        bench.relays.stop(&other_guild, None);
        bench.relays.stop(&other_guild, Some(bench.target.job_id));
        bench
            .relays
            .stop(&bench.target.guild_id, Some(PlaybackJobId::new_v4()));
        assert!(bench.relays.is_running(bench.target.job_id));

        bench
            .relays
            .stop(&bench.target.guild_id, Some(bench.target.job_id));
        assert_eq!(bench.relays.running(), 0);
        assert_eq!(next(&mut reader).await, None, "le flux se ferme");
        assert!(relay.is_stopped());
        assert!(
            bench.ended().is_empty(),
            "un arrêt n'est pas une fin du direct"
        );
    }

    /// A Twitch playlist that only carries the opening ad.
    const TWITCH_AD_PLAYLIST: &str = "#EXTM3U\n\
        #EXT-X-TARGETDURATION:2\n\
        #EXT-X-MEDIA-SEQUENCE:0\n\
        #EXTINF:2.000,Amazon|1\n\
        ad\n";

    /// A Twitch playlist with an opening ad, then the live's two segments.
    const TWITCH_PLAYLIST: &str = "#EXTM3U\n\
        #EXT-X-TARGETDURATION:2\n\
        #EXT-X-MEDIA-SEQUENCE:0\n\
        #EXTINF:2.000,Amazon|1\n\
        ad\n\
        #EXT-X-DISCONTINUITY\n\
        #EXTINF:2.000,live\n\
        l1\n\
        #EXTINF:2.000,live\n\
        l2\n";

    /// An MP4-looking box a reader must never receive.
    const AD_BYTES: &[u8] = b"\0\0\0\x10moofADADADAD\0\0\0\x0cmdatADAD";

    /// A tiny HTTP server: `/live.m3u8` serves [`TWITCH_AD_PLAYLIST`] for
    /// `ad_only` counted from the first request, then [`TWITCH_PLAYLIST`];
    /// `/ad` the ad bytes, `/l1` and `/l2` the fake stream's segments.
    async fn serve_twitch_live(ad_only: Duration) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut ad_since: Option<Instant> = None;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut request = vec![0u8; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let body = match path.as_str() {
                    "/live.m3u8" => {
                        let since = *ad_since.get_or_insert_with(Instant::now);
                        let playlist = if since.elapsed() < ad_only {
                            TWITCH_AD_PLAYLIST
                        } else {
                            TWITCH_PLAYLIST
                        };
                        playlist.as_bytes().to_vec()
                    }
                    "/ad" => AD_BYTES.to_vec(),
                    "/l1" => [INIT, FRAGMENT_1].concat(),
                    "/l2" => FRAGMENT_2.to_vec(),
                    _ => Vec::new(),
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                drop(socket.write_all(head.as_bytes()).await);
                drop(socket.write_all(&body).await);
            }
        });
        format!("http://{addr}/live.m3u8")
    }

    #[tokio::test]
    async fn a_twitch_relay_leaves_the_ads_out() {
        let url = serve_twitch_live(Duration::ZERO).await;
        let tools = FakeLiveTools::new();
        tools.set("pipe", true);
        tools.set_stream_url(&url);
        let bench = Bench::new(tools).await;
        remember_probe(bench.target.asset_id, live_stream(&url));

        let relay = bench.relays.ensure(bench.target.clone());
        let _watching = first_player(&relay).await;
        eventually("le second fragment", || fragment_2_published(&relay)).await;
        let mut reader = relay.subscribe().await.expect("lecteur");
        assert_eq!(
            next(&mut reader).await.unwrap(),
            Bytes::from([INIT, FRAGMENT_1, FRAGMENT_2].concat()),
            "les publicités ne passent pas par le relais"
        );
        assert_eq!(bench.tools.ffmpeg_runs(), 1);
        let runs = bench.tools.ffmpeg_args();
        let last = runs.last().expect("ffmpeg a tourné");
        assert!(
            last.split_whitespace().any(|argument| argument == "pipe:0"),
            "le direct Twitch est lu sur l'entrée standard : {last}"
        );

        bench
            .relays
            .stop(&bench.target.guild_id, Some(bench.target.job_id));
        assert_eq!(next(&mut reader).await, None, "le flux se ferme");
    }

    /// A live of another platform is read straight from its streams: ffmpeg
    /// gets the live's URL, not a Twitch playlist on its standard input.
    #[tokio::test]
    async fn a_live_of_another_platform_reads_its_stream_directly() {
        let tools = FakeLiveTools::new();
        tools.set("hold", true);
        let bench = Bench::with_source(tools, "https://www.youtube.com/@somechannel/live").await;
        launch_probe(&bench.target);

        let relay = bench.relays.ensure(bench.target.clone());
        let _watching = first_player(&relay).await;
        eventually("le second fragment", || fragment_2_published(&relay)).await;

        let runs = bench.tools.ffmpeg_args();
        let last = runs.last().expect("ffmpeg a tourné");
        let arguments: Vec<&str> = last.split_whitespace().collect();
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair[0] == "-i" && pair[1] == STREAM_URL),
            "ffmpeg lit le direct à sa source : {last}"
        );
        assert!(
            !last.contains("pipe:0"),
            "un direct d'une autre plateforme ne passe pas par l'entrée standard : {last}"
        );

        bench
            .relays
            .stop(&bench.target.guild_id, Some(bench.target.job_id));
    }

    /// A player that arrives during the opening ad waits for the first image:
    /// its wait is a reason to keep the relay alive, not inactivity.
    #[tokio::test]
    async fn a_player_waiting_for_the_first_image_keeps_the_relay_alive() {
        // Twice the idle stop: the relay would stop before ffmpeg's first
        // image if a waiting subscriber did not count as reading.
        let ad_only = RELAY_IDLE_STOP * 2;
        let url = serve_twitch_live(ad_only).await;
        let tools = FakeLiveTools::new();
        tools.set("pipe", true);
        tools.set_stream_url(&url);
        let bench = Bench::new(tools).await;
        remember_probe(bench.target.asset_id, live_stream(&url));

        let started = Instant::now();
        let relay = bench.relays.ensure(bench.target.clone());
        let mut reader = tokio::time::timeout(WAIT, relay.subscribe())
            .await
            .expect("le relais survit à l'attente")
            .expect("attendre la première image ne doit pas tuer le relais");
        assert!(
            started.elapsed() >= ad_only,
            "le lecteur a attendu la fin de la publicité"
        );
        assert!(
            bench.relays.is_running(bench.target.job_id),
            "le relais tourne encore après l'attente"
        );
        assert_eq!(bench.tools.ffmpeg_runs(), 1);

        let full = [INIT, FRAGMENT_1, FRAGMENT_2].concat();
        let mut head = next(&mut reader).await.unwrap().to_vec();
        let init_and_first = [INIT, FRAGMENT_1].concat();
        assert!(
            head.starts_with(&init_and_first),
            "le lecteur démarre sur le direct, pas sur la publicité"
        );
        assert!(
            !head
                .windows(AD_BYTES.len())
                .any(|window| window == AD_BYTES),
            "les octets de la publicité ne passent pas"
        );
        if head.len() < full.len() {
            head.extend_from_slice(&next(&mut reader).await.unwrap());
        }
        assert_eq!(
            head, full,
            "le lecteur reçoit le direct entier, sans la publicité"
        );

        bench
            .relays
            .stop(&bench.target.guild_id, Some(bench.target.job_id));
        assert_eq!(next(&mut reader).await, None, "le flux se ferme");
    }

    #[tokio::test]
    async fn every_relay_of_a_guild_stops_with_its_playback() {
        let tools = FakeLiveTools::new();
        tools.set("hold", true);
        let bench = Bench::new(tools).await;
        let relay = bench.relays.ensure(bench.target.clone());
        bench.relays.stop(&bench.target.guild_id, None);
        assert_eq!(bench.relays.running(), 0);
        assert!(relay.is_stopped());
    }

    #[tokio::test]
    async fn a_live_over_on_its_platform_ends_its_job() {
        let tools = FakeLiveTools::new();
        tools.set("offline", true);
        let bench = Bench::new(tools).await;
        launch_probe(&bench.target);

        let relay = bench.relays.ensure(bench.target.clone());
        // A player waits from the start (see `first_player`), but the relay
        // may end before it reads: its wait may end without a reader.
        let _watching = tokio::spawn({
            let relay = Arc::clone(&relay);
            async move { relay.subscribe().await }
        });
        eventually("la fin du direct", || !bench.ended().is_empty()).await;
        assert_eq!(
            bench.ended(),
            vec![(bench.target.guild_id.clone(), bench.target.job_id)]
        );
        assert_eq!(bench.status().await, Some(LiveStatus::Offline));
        assert_eq!(bench.tools.ffmpeg_runs(), 1);
        assert_eq!(bench.tools.probes(), 1, "sondé à la fin du flux");
        eventually("le relais oublié", || bench.relays.running() == 0).await;
        assert!(relay.is_stopped());
    }

    #[tokio::test]
    async fn a_relay_restarts_while_the_live_runs_then_gives_up() {
        let bench = Bench::new(FakeLiveTools::new()).await;
        let started = Instant::now();
        let relay = bench.relays.ensure(bench.target.clone());
        // Watched all along: the relay never stops for want of readers.
        let _reader = relay.subscribe().await.expect("lecteur");
        eventually("l'abandon du relais", || !bench.ended().is_empty()).await;
        let runs = usize::try_from(MAX_RESTARTS).unwrap() + 1;
        assert_eq!(bench.tools.ffmpeg_runs(), runs);
        assert_eq!(bench.tools.probes(), runs, "sondé avant chaque lancement");
        assert!(
            started.elapsed() >= RESTART_DELAY * MAX_RESTARTS,
            "une pause avant chaque relance"
        );
        assert_eq!(bench.status().await, Some(LiveStatus::Offline));
        eventually("le relais oublié", || bench.relays.running() == 0).await;
    }

    /// Breaks spread over a long live never add up to an end: only restarts
    /// in a row, each after a short run, count.
    #[tokio::test]
    async fn a_relay_that_ran_a_while_starts_its_restart_count_over() {
        let tools = FakeLiveTools::new();
        tools.set("brief", true);
        let bench = Bench::new(tools).await;
        let relay = bench.relays.ensure(bench.target.clone());
        let _reader = relay.subscribe().await.expect("lecteur");
        let runs = usize::try_from(MAX_RESTARTS).unwrap() + 3;
        eventually("des relances au-delà du plafond", || {
            bench.tools.ffmpeg_runs() >= runs || !bench.ended().is_empty()
        })
        .await;
        assert!(bench.ended().is_empty(), "le direct continue");
        assert!(bench.relays.is_running(bench.target.job_id));
        bench
            .relays
            .stop(&bench.target.guild_id, Some(bench.target.job_id));
    }

    #[tokio::test]
    async fn a_relay_whose_probe_keeps_failing_ends_the_live() {
        let tools = FakeLiveTools::new();
        tools.set("broken", true);
        let bench = Bench::new(tools).await;
        let started = Instant::now();
        bench.relays.ensure(bench.target.clone());
        eventually("l'abandon du relais", || !bench.ended().is_empty()).await;
        let failures = MAX_PROBE_FAILURES;
        assert_eq!(bench.tools.probes(), usize::try_from(failures).unwrap());
        assert!(started.elapsed() >= RESTART_DELAY * (failures - 1));
        assert_eq!(bench.tools.ffmpeg_runs(), 0);
        eventually("le relais oublié", || bench.relays.running() == 0).await;
    }

    #[tokio::test]
    async fn a_restarted_stream_sends_its_readers_to_the_new_one() {
        let tools = FakeLiveTools::new();
        tools.set("hold", true);
        let bench = Bench::new(tools).await;
        launch_probe(&bench.target);
        let relay = bench.relays.ensure(bench.target.clone());
        let _watching = first_player(&relay).await;
        eventually("le second fragment", || fragment_2_published(&relay)).await;
        let mut reader = relay.subscribe().await.expect("lecteur");
        assert!(next(&mut reader).await.is_some());

        // ffmpeg stops while the live runs: the relay starts over.
        bench.tools.set("hold", false);
        assert_eq!(next(&mut reader).await, None, "le lecteur se reconnecte");
        let mut reader = relay.subscribe().await.expect("nouveau lecteur");
        assert!(next(&mut reader).await.unwrap().starts_with(INIT));
        assert!(bench.tools.ffmpeg_runs() >= 2);
        bench
            .relays
            .stop(&bench.target.guild_id, Some(bench.target.job_id));
    }

    #[tokio::test]
    async fn a_relay_nobody_reads_stops_on_its_own() {
        let tools = FakeLiveTools::new();
        tools.set("hold", true);
        let bench = Bench::new(tools).await;
        launch_probe(&bench.target);
        let relay = bench.relays.ensure(bench.target.clone());
        let first = first_player(&relay).await;
        eventually("le flux", || fragment_2_published(&relay)).await;

        // Two readers, one leaves: the relay keeps running.
        let second = relay.subscribe().await.expect("lecteur");
        drop(first);
        tokio::time::sleep(RELAY_IDLE_STOP * 2).await;
        assert!(
            bench.relays.is_running(bench.target.job_id),
            "un lecteur reste"
        );

        drop(second);
        eventually("l'arrêt sans lecteur", || bench.relays.running() == 0).await;
        assert!(relay.is_stopped());
        assert!(bench.ended().is_empty(), "le direct n'est pas fini");
        assert_eq!(bench.status().await, Some(LiveStatus::Online));
    }

    #[tokio::test]
    async fn a_pause_waits_unless_the_relay_stops() {
        let relay = Arc::new(Relay::new(target()));
        let started = Instant::now();
        assert!(relay.pause(Duration::from_millis(50)).await);
        assert!(started.elapsed() >= Duration::from_millis(50));

        let pausing = {
            let relay = Arc::clone(&relay);
            tokio::spawn(async move { relay.pause(Duration::from_secs(30)).await })
        };
        tokio::task::yield_now().await;
        relay.shut_down();
        let resumed = tokio::time::timeout(Duration::from_secs(5), pausing)
            .await
            .expect("la pause s'interrompt")
            .unwrap();
        assert!(!resumed, "relais arrêté pendant la pause");
    }

    #[test]
    fn a_new_probe_keeps_the_fresh_probes_of_other_lives() {
        let first = MediaAssetId::new_v4();
        remember_probe(first, live_stream("https://a.example/1.m3u8"));
        remember_probe(
            MediaAssetId::new_v4(),
            live_stream("https://a.example/2.m3u8"),
        );
        assert_eq!(
            take_recent_probe(first),
            Some(live_stream("https://a.example/1.m3u8"))
        );
    }

    fn target() -> LiveTarget {
        target_at(TWITCH_SOURCE)
    }

    /// A live target reached at `source_url`.
    fn target_at(source_url: &str) -> LiveTarget {
        LiveTarget {
            guild_id: GuildId::parse("123456789012345678").unwrap(),
            job_id: PlaybackJobId::new_v4(),
            asset_id: MediaAssetId::new_v4(),
            source_url: source_url.to_owned(),
        }
    }

    #[tokio::test]
    async fn a_late_reader_gets_init_and_recent_fragments_then_new_ones() {
        let relay = Arc::new(Relay::new(target()));
        relay.publish(Mp4Chunk::Init(b"INIT".to_vec()));
        relay.publish(Mp4Chunk::Fragment(b"F1".to_vec()));
        relay.publish(Mp4Chunk::Fragment(b"F2".to_vec()));
        // Fewer fragments than the join backlog: all of them.
        let mut early = relay.subscribe().await.unwrap();
        assert_eq!(early.next().await.unwrap(), Bytes::from_static(b"INITF1F2"));
        relay.publish(Mp4Chunk::Fragment(b"F3".to_vec()));
        relay.publish(Mp4Chunk::Fragment(b"F4".to_vec()));
        // A player joins with the last JOIN_FRAGMENTS fragments: a buffer that
        // outlasts the gap between the platform's segments.
        let mut reader = relay.subscribe().await.unwrap();
        assert_eq!(JOIN_FRAGMENTS, 3);
        assert_eq!(
            reader.next().await.unwrap(),
            Bytes::from_static(b"INITF2F3F4")
        );
        relay.publish(Mp4Chunk::Fragment(b"F5".to_vec()));
        assert_eq!(reader.next().await.unwrap(), Bytes::from_static(b"F5"));
        drop(early);
        assert_eq!(relay.idle_for(), Duration::ZERO, "un lecteur est connecté");
        drop(reader);
        assert!(lock(&relay.state).unread_since.is_some());
    }

    #[tokio::test]
    async fn a_reader_waits_for_the_init_segment() {
        let relay = Arc::new(Relay::new(target()));
        let waiting = {
            let relay = Arc::clone(&relay);
            tokio::spawn(async move { relay.subscribe().await.map(|_| ()) })
        };
        tokio::task::yield_now().await;
        relay.publish(Mp4Chunk::Init(b"INIT".to_vec()));
        assert!(waiting.await.unwrap().is_some());
    }

    /// A `subscribe` future that is cancelled while it waits releases its
    /// wait: the relay is idle only once nobody waits any more, and the idle
    /// delay then counts from that moment.
    #[tokio::test]
    async fn a_dropped_waiter_starts_the_idle_delay_over() {
        let relay = Arc::new(Relay::new(target()));
        let before = lock(&relay.state).unread_since.expect("relais neuf");
        let mut waiting = Box::pin(relay.subscribe());
        tokio::select! {
            result = &mut waiting => panic!("sans init, l'attente dure déjà : {}", result.is_some()),
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        assert_eq!(
            lock(&relay.state).waiting,
            1,
            "une attente en cours est comptée"
        );
        assert_eq!(
            relay.idle_for(),
            Duration::ZERO,
            "attendre la première image n'est pas de l'inactivité"
        );

        drop(waiting);
        {
            let state = lock(&relay.state);
            assert_eq!(state.waiting, 0, "l'attente abandonnée n'est plus comptée");
            assert!(
                state.unread_since.is_some_and(|since| since > before),
                "l'inactivité repart de la fin de l'attente"
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            relay.idle_for() > Duration::ZERO,
            "l'attente finie, le délai d'inactivité court"
        );
    }

    #[tokio::test]
    async fn a_restart_or_a_stop_ends_every_reader() {
        let relay = Arc::new(Relay::new(target()));
        relay.publish(Mp4Chunk::Init(b"INIT".to_vec()));
        let mut reader = relay.subscribe().await.unwrap();
        assert!(reader.next().await.is_some());
        relay.restart_generation();
        assert_eq!(
            reader.next().await,
            None,
            "nouvelle init : le lecteur se reconnecte"
        );

        relay.publish(Mp4Chunk::Init(b"INIT2".to_vec()));
        let mut reader = relay.subscribe().await.unwrap();
        assert_eq!(reader.next().await.unwrap(), Bytes::from_static(b"INIT2"));
        relay.shut_down();
        assert_eq!(reader.next().await, None);
        assert!(relay.subscribe().await.is_none(), "relais arrêté");
        assert!(relay.is_stopped());
    }

    #[test]
    fn a_recent_probe_is_used_once() {
        let asset = MediaAssetId::new_v4();
        let stream = LiveStream {
            title: None,
            channel: None,
            thumbnail_url: None,
            width: None,
            height: None,
            inputs: Vec::new(),
        };
        remember_probe(asset, stream.clone());
        assert_eq!(take_recent_probe(asset), Some(stream));
        assert_eq!(take_recent_probe(asset), None);
    }
}
