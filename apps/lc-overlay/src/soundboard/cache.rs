//! The soundboard's files on this device: one file per board asset under
//! `%LOCALAPPDATA%\<identifier>\soundboard-cache`, downloaded once from the
//! signed URL of the last sync, then decoded in memory (a least recently
//! used set of clips within a budget) so a hotkey plays at once.
//!
//! An item is `ready` when its file is on disk, `pending` while the server
//! converts it or the file is on its way (a network failure is retried at
//! the next sync), and `failed` when the file cannot be had or decoded.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use lc_audio::decode::{decode_file, Clip};
use lc_audio::loudness::mic_loudness;
use serde::Serialize;
use tokio::io::AsyncWriteExt as _;

use super::sync::Snapshot;
use crate::net::fetch::{self, LinkError};

/// Folder of the cache, next to the log folder.
pub const CACHE_DIR_NAME: &str = "soundboard-cache";
/// Largest file downloaded (the board's own limit is lower).
const MAX_FILE_BYTES: usize = 500 * 1024 * 1024;
/// Disk the cache keeps; the oldest files of other soundboards go first.
pub const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Memory the decoded clips take (48 kHz stereo `f32`: about 23 min).
pub const CLIP_BUDGET_BYTES: usize = 512 * 1024 * 1024;
/// Longest asset id kept as a file name.
const MAX_NAME_CHARS: usize = 128;
/// Extension of a file being downloaded.
const PART_EXTENSION: &str = "part";

/// State of one item for the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemState {
    Ready,
    Pending,
    Failed,
}

/// `soundboard_cache_get` and `overlay://soundboard-cache`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CacheView {
    pub items: BTreeMap<String, ItemState>,
}

/// The cache folder: next to the configuration of an isolated instance,
/// otherwise under `%LOCALAPPDATA%\<identifier>` (the temporary folder
/// without it), like the log folder.
pub fn resolve_cache_dir(
    config_override: Option<&Path>,
    local_appdata: Option<&Path>,
    temp_dir: &Path,
    identifier: &str,
) -> PathBuf {
    if let Some(config_dir) = config_override.and_then(Path::parent) {
        return config_dir.join(CACHE_DIR_NAME);
    }
    local_appdata
        .unwrap_or(temp_dir)
        .join(identifier)
        .join(CACHE_DIR_NAME)
}

/// [`resolve_cache_dir`] from the environment.
pub fn cache_dir_from_env(identifier: &str) -> PathBuf {
    cache_dir_with(
        identifier,
        |name| std::env::var_os(name),
        &std::env::temp_dir(),
    )
}

/// [`resolve_cache_dir`] from the variables `env` gives: an empty one
/// counts as unset.
fn cache_dir_with(
    identifier: &str,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
    temp_dir: &Path,
) -> PathBuf {
    let env_path = |name: &str| {
        env(name)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
    };
    resolve_cache_dir(
        env_path(crate::config::CONFIG_PATH_ENV).as_deref(),
        env_path("LOCALAPPDATA").as_deref(),
        temp_dir,
        identifier,
    )
}

/// The file name of an asset: its id when it is made of ASCII letters,
/// digits, `-` and `_` only (the server's ids are), `None` otherwise, so
/// no id can reach outside the folder.
pub fn file_name_for(asset_id: &str) -> Option<String> {
    let valid = !asset_id.is_empty()
        && asset_id.len() <= MAX_NAME_CHARS
        && asset_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    valid.then(|| format!("{asset_id}.media"))
}

/// One file of the cache folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedFile {
    pub name: String,
    pub bytes: u64,
    pub modified: SystemTime,
}

/// The files to delete so the folder holds at most `max_bytes`: never one of
/// `keep` (the active soundboard's), the oldest first. Left-over `.part`
/// files always go.
pub fn plan_prune(files: &[CachedFile], keep: &HashSet<String>, max_bytes: u64) -> Vec<String> {
    let is_part = |file: &CachedFile| {
        Path::new(&file.name)
            .extension()
            .is_some_and(|extension| extension == PART_EXTENSION)
    };
    let mut doomed: Vec<String> = files
        .iter()
        .filter(|file| is_part(file))
        .map(|file| file.name.clone())
        .collect();
    let mut total: u64 = files
        .iter()
        .filter(|file| !is_part(file))
        .map(|file| file.bytes)
        .sum();
    let mut candidates: Vec<&CachedFile> = files
        .iter()
        .filter(|file| !is_part(file) && !keep.contains(&file.name))
        .collect();
    candidates.sort_by(|a, b| a.modified.cmp(&b.modified).then(a.name.cmp(&b.name)));
    for file in candidates {
        if total <= max_bytes {
            break;
        }
        total = total.saturating_sub(file.bytes);
        doomed.push(file.name.clone());
    }
    doomed
}

/// Decoded clips by asset, the least recently used leaving first when a new
/// one does not fit.
#[derive(Debug)]
pub struct ClipLru {
    budget: usize,
    used: usize,
    clips: VecDeque<(String, Arc<Clip>)>,
}

fn clip_bytes(clip: &Clip) -> usize {
    std::mem::size_of_val(clip.samples())
}

impl ClipLru {
    pub fn new(budget: usize) -> ClipLru {
        ClipLru {
            budget,
            used: 0,
            clips: VecDeque::new(),
        }
    }

    /// The clip of `asset_id`, now the most recently used.
    pub fn get(&mut self, asset_id: &str) -> Option<Arc<Clip>> {
        let index = self.clips.iter().position(|(id, _)| id == asset_id)?;
        let entry = self.clips.remove(index)?;
        let clip = Arc::clone(&entry.1);
        self.clips.push_back(entry);
        Some(clip)
    }

    pub fn contains(&self, asset_id: &str) -> bool {
        self.clips.iter().any(|(id, _)| id == asset_id)
    }

    /// `true` when `bytes` more fit without letting any clip go.
    pub fn has_room(&self, bytes: usize) -> bool {
        self.used.saturating_add(bytes) <= self.budget
    }

    /// Keeps `clip`, letting the least recently used go until it fits. A
    /// clip larger than the whole budget is not kept.
    pub fn insert(&mut self, asset_id: &str, clip: Arc<Clip>) {
        self.remove(asset_id);
        let bytes = clip_bytes(&clip);
        if bytes > self.budget {
            return;
        }
        while !self.has_room(bytes) {
            let Some((_, gone)) = self.clips.pop_front() else {
                break;
            };
            self.used = self.used.saturating_sub(clip_bytes(&gone));
        }
        self.used = self.used.saturating_add(bytes);
        self.clips.push_back((asset_id.to_owned(), clip));
    }

    pub fn remove(&mut self, asset_id: &str) {
        if let Some(index) = self.clips.iter().position(|(id, _)| id == asset_id) {
            if let Some((_, gone)) = self.clips.remove(index) {
                self.used = self.used.saturating_sub(clip_bytes(&gone));
            }
        }
    }

    pub fn used(&self) -> usize {
        self.used
    }
}

/// One sound of the last sync, as the cache sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tracked {
    item_id: String,
    asset_id: Option<String>,
    url: Option<String>,
    processing: bool,
    /// The server's import of the media failed.
    failed: bool,
}

/// Work of the decoding thread.
#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    /// Decode if needed, then play (or preview).
    Play {
        item_id: String,
        asset_id: String,
        gain: f32,
        /// A preview of the settings, not a sound of the board.
        preview: bool,
    },
    /// Decode ahead while the budget has room.
    Preload { asset_id: String },
}

/// What a job gave.
#[derive(Debug, Clone)]
pub enum Delivery {
    Play {
        item_id: String,
        clip: Arc<Clip>,
        gain: f32,
        /// A preview of the settings, not a sound of the board.
        preview: bool,
        /// The cancels made before it was decoded ([`Cache::unless_cancelled`]).
        cancels: u64,
    },
    /// The file could not be decoded: it was deleted.
    Failed { asset_id: String },
}

/// A play request's answer.
#[derive(Debug, Clone)]
pub enum Lookup {
    /// Decoded already: play now.
    Clip(Arc<Clip>),
    /// On disk: a [`Job::Play`] was queued.
    Queued,
    /// Not on disk (yet).
    NotCached,
}

#[derive(Debug)]
struct Inner {
    items: Vec<Tracked>,
    /// Assets whose file is on disk.
    ready: HashSet<String>,
    /// Assets that cannot be had this run (refused download, broken file).
    failed: HashSet<String>,
    /// Assets whose download met a network failure: retried at the next sync.
    retry: HashSet<String>,
    /// The asset being downloaded.
    downloading: Option<String>,
    /// A download task runs.
    downloader: bool,
    clips: ClipLru,
    /// Loudness each decoded asset reaches the microphone at (LUFS),
    /// measured once on the decoding thread; kept when its clip leaves
    /// memory. A silent asset has none.
    loudness: HashMap<String, f32>,
    jobs: VecDeque<Job>,
    /// The job the decoding thread took is a play (or a preview)...
    play_in_flight: bool,
    /// ...that a [`Cache::cancel_plays`] cancelled since.
    in_flight_cancelled: bool,
    /// [`Cache::cancel_plays`] calls so far.
    cancels: u64,
    stopped: bool,
}

impl Inner {
    /// The play being processed was cancelled (once: the flag is spent).
    fn take_cancelled(&mut self) -> bool {
        self.play_in_flight = false;
        std::mem::take(&mut self.in_flight_cancelled)
    }
}

/// The cache, shared by the sync, the commands and the decoding thread.
#[derive(Debug)]
pub struct Cache {
    dir: PathBuf,
    /// Largest file downloaded: [`MAX_FILE_BYTES`], lower in tests.
    max_file_bytes: usize,
    inner: Mutex<Inner>,
    wake: Condvar,
}

impl Cache {
    pub fn new(dir: PathBuf, clip_budget: usize) -> Cache {
        Cache {
            dir,
            max_file_bytes: MAX_FILE_BYTES,
            inner: Mutex::new(Inner {
                items: Vec::new(),
                ready: HashSet::new(),
                failed: HashSet::new(),
                retry: HashSet::new(),
                downloading: None,
                downloader: false,
                clips: ClipLru::new(clip_budget),
                loudness: HashMap::new(),
                jobs: VecDeque::new(),
                play_in_flight: false,
                in_flight_cancelled: false,
                cancels: 0,
                stopped: false,
            }),
            wake: Condvar::new(),
        }
    }

    #[cfg(test)]
    fn with_max_file_bytes(mut self, max_file_bytes: usize) -> Cache {
        self.max_file_bytes = max_file_bytes;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn path_of(&self, asset_id: &str) -> Option<PathBuf> {
        file_name_for(asset_id).map(|name| self.dir.join(name))
    }

    /// Follows the sounds of a sync (`None`: no soundboard): looks for their
    /// files on disk, forgets the network failures (retried now) and queues
    /// the decoding of the files on disk, in the member's order.
    pub fn track(&self, snapshot: Option<&Snapshot>) {
        let items: Vec<Tracked> = snapshot
            .map(|snapshot| {
                snapshot
                    .entries
                    .iter()
                    .map(|entry| Tracked {
                        item_id: entry.item_id.clone(),
                        asset_id: entry.asset_id.clone(),
                        url: entry.media_url.clone(),
                        processing: entry.processing,
                        failed: entry.failed,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let on_disk: Vec<String> = items
            .iter()
            .filter_map(|item| item.asset_id.clone())
            .filter(|asset_id| self.path_of(asset_id).is_some_and(|path| path.is_file()))
            .collect();
        let mut inner = self.lock();
        inner.retry.clear();
        inner.items = items;
        for asset_id in on_disk {
            if !inner.clips.contains(&asset_id) {
                inner.jobs.push_back(Job::Preload {
                    asset_id: asset_id.clone(),
                });
            }
            inner.ready.insert(asset_id);
        }
        drop(inner);
        self.wake.notify_all();
    }

    /// The state of each sound of the last sync.
    pub fn view(&self) -> CacheView {
        let inner = self.lock();
        let items = inner
            .items
            .iter()
            .map(|item| {
                let state = match item.asset_id.as_deref() {
                    Some(asset_id) if inner.ready.contains(asset_id) => ItemState::Ready,
                    Some(asset_id) if inner.failed.contains(asset_id) => ItemState::Failed,
                    // The server will never have its file: not waited for.
                    _ if item.failed => ItemState::Failed,
                    Some(asset_id) if file_name_for(asset_id).is_none() => ItemState::Failed,
                    // Processing, on its way, or retried at the next sync.
                    Some(_) if item.processing || item.url.is_some() => ItemState::Pending,
                    Some(asset_id) if inner.retry.contains(asset_id) => ItemState::Pending,
                    // No file to fetch: a live, or an item without asset.
                    _ if item.processing => ItemState::Pending,
                    _ => ItemState::Failed,
                };
                (item.item_id.clone(), state)
            })
            .collect();
        CacheView { items }
    }

    /// Loudness in the microphone of the last sync's sounds that were
    /// decoded (LUFS), one per asset.
    pub fn sound_loudness(&self) -> Vec<f32> {
        let inner = self.lock();
        let mut seen = HashSet::new();
        inner
            .items
            .iter()
            .filter_map(|item| item.asset_id.as_deref())
            .filter(|asset_id| seen.insert(*asset_id))
            .filter_map(|asset_id| inner.loudness.get(asset_id).copied())
            .collect()
    }

    /// `true` when the caller must start the download task (none runs).
    pub fn claim_downloader(&self) -> bool {
        let mut inner = self.lock();
        !std::mem::replace(&mut inner.downloader, true)
    }

    /// The next file to download, in the member's order; `None` ends the
    /// download task.
    pub fn next_download(&self) -> Option<(String, String)> {
        let mut inner = self.lock();
        let next = inner.items.iter().find_map(|item| {
            let asset_id = item.asset_id.as_deref()?;
            let url = item.url.as_deref()?;
            let wanted = !item.processing
                && !item.failed
                && file_name_for(asset_id).is_some()
                && !inner.ready.contains(asset_id)
                && !inner.failed.contains(asset_id)
                && !inner.retry.contains(asset_id);
            wanted.then(|| (asset_id.to_owned(), url.to_owned()))
        });
        inner.downloading = next.as_ref().map(|(asset_id, _)| asset_id.clone());
        if next.is_none() {
            inner.downloader = false;
        }
        next
    }

    /// Records a download's end; a file on disk is queued for decoding.
    pub(crate) fn finish_download(&self, asset_id: &str, result: Result<(), LinkError>) {
        let mut inner = self.lock();
        inner.downloading = None;
        match result {
            Ok(()) => {
                inner.ready.insert(asset_id.to_owned());
                inner.jobs.push_back(Job::Preload {
                    asset_id: asset_id.to_owned(),
                });
            }
            // The network, or the server for a while: next sync.
            Err(LinkError::Unreachable | LinkError::Io) => {
                inner.retry.insert(asset_id.to_owned());
            }
            Err(LinkError::Http(status)) if status >= 500 || status == 429 => {
                inner.retry.insert(asset_id.to_owned());
            }
            // An expired signature: the next sync signs it again.
            Err(LinkError::Http(403)) => {
                inner.retry.insert(asset_id.to_owned());
            }
            Err(_) => {
                inner.failed.insert(asset_id.to_owned());
            }
        }
        drop(inner);
        self.wake.notify_all();
    }

    /// Downloads one asset to its file (through a `.part` file).
    pub(crate) async fn download(&self, asset_id: &str, url: &str) -> Result<(), LinkError> {
        let name = file_name_for(asset_id).ok_or(LinkError::Invalid)?;
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|_| LinkError::Io)?;
        let target = self.dir.join(&name);
        let part = self.dir.join(format!("{name}.{PART_EXTENSION}"));
        let mut response = fetch::get(url).await?;
        if response
            .content_length()
            .is_some_and(|length| length > self.max_file_bytes as u64)
        {
            return Err(LinkError::TooLarge);
        }
        let mut file = tokio::fs::File::create(&part)
            .await
            .map_err(|_| LinkError::Io)?;
        let written = write_body(&mut file, &mut response, self.max_file_bytes).await;
        drop(file);
        if let Err(error) = written {
            drop(tokio::fs::remove_file(&part).await);
            return Err(error);
        }
        tokio::fs::rename(&part, &target).await.map_err(|_| {
            drop(std::fs::remove_file(&part));
            LinkError::Io
        })
    }

    /// A clip for `item_id` (played or, when `preview`, previewed): decoded
    /// already, queued for decoding, or not on disk.
    pub fn lookup(&self, item_id: &str, asset_id: &str, gain: f32, preview: bool) -> Lookup {
        let mut inner = self.lock();
        if let Some(clip) = inner.clips.get(asset_id) {
            return Lookup::Clip(clip);
        }
        if !inner.ready.contains(asset_id) {
            return Lookup::NotCached;
        }
        inner.jobs.push_front(Job::Play {
            item_id: item_id.to_owned(),
            asset_id: asset_id.to_owned(),
            gain,
            preview,
        });
        drop(inner);
        self.wake.notify_all();
        Lookup::Queued
    }

    /// The next job, waiting for one; `None` once stopped.
    pub fn wait_job(&self) -> Option<Job> {
        let mut inner = self.lock();
        loop {
            if inner.stopped {
                return None;
            }
            if let Some(job) = inner.jobs.pop_front() {
                inner.play_in_flight = matches!(job, Job::Play { .. });
                inner.in_flight_cancelled = false;
                return Some(job);
            }
            inner = self
                .wake
                .wait(inner)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The jobs queued now, without waiting (the tests run them by hand).
    #[cfg(test)]
    pub fn take_jobs(&self) -> Vec<Job> {
        self.lock().jobs.drain(..).collect()
    }

    /// Forgets the plays and previews waiting for their decoding, the one
    /// being decoded included (`soundboard_stop`): their clips are still
    /// kept, nothing plays.
    pub fn cancel_plays(&self) {
        self.cancel_plays_then(|| ());
    }

    /// [`Cache::cancel_plays`], then `then` (the stop sent to the engine),
    /// under the lock [`Cache::unless_cancelled`] takes: a clip decoded
    /// just before is either handed over before both, or never.
    pub fn cancel_plays_then<R>(&self, then: impl FnOnce() -> R) -> R {
        let mut inner = self.lock();
        inner.jobs.retain(|job| !matches!(job, Job::Play { .. }));
        inner.in_flight_cancelled = inner.play_in_flight;
        inner.cancels += 1;
        then()
    }

    /// Runs `send` (the clip handed to the engine) unless a cancel came
    /// since the delivery stamped `cancels`; `None` when one did.
    pub fn unless_cancelled<R>(&self, cancels: u64, send: impl FnOnce() -> R) -> Option<R> {
        let inner = self.lock();
        (inner.cancels == cancels).then(send)
    }

    /// Ends [`Cache::wait_job`].
    pub fn stop(&self) {
        self.lock().stopped = true;
        self.wake.notify_all();
    }

    /// Runs one job (decoding off the lock).
    pub fn process(&self, job: Job) -> Option<Delivery> {
        let (asset_id, play) = match job {
            Job::Play {
                item_id,
                asset_id,
                gain,
                preview,
            } => (asset_id, Some((item_id, gain, preview))),
            Job::Preload { asset_id } => (asset_id, None),
        };
        {
            let mut inner = self.lock();
            if let Some(clip) = inner.clips.get(&asset_id) {
                let play = play.filter(|_| !inner.take_cancelled());
                return play.map(|(item_id, gain, preview)| Delivery::Play {
                    item_id,
                    clip,
                    gain,
                    preview,
                    cancels: inner.cancels,
                });
            }
            // A preload never pushes a clip out; a file gone is no job.
            if (play.is_none() && !inner.clips.has_room(1)) || !inner.ready.contains(&asset_id) {
                return None;
            }
        }
        let path = self.path_of(&asset_id)?;
        match decode_file(&path) {
            Ok(clip) => {
                let lufs = mic_loudness(&clip);
                let clip = Arc::new(clip);
                let mut inner = self.lock();
                if let Some(lufs) = lufs {
                    inner.loudness.insert(asset_id.clone(), lufs);
                }
                let fits = inner.clips.has_room(clip_bytes(&clip));
                if play.is_some() || fits {
                    inner.clips.insert(&asset_id, Arc::clone(&clip));
                }
                let play = play.filter(|_| !inner.take_cancelled());
                let cancels = inner.cancels;
                drop(inner);
                play.map(|(item_id, gain, preview)| Delivery::Play {
                    item_id,
                    clip,
                    gain,
                    preview,
                    cancels,
                })
            }
            Err(error) => {
                tracing::warn!(asset_id, %error, "son de la soundboard illisible");
                drop(std::fs::remove_file(&path));
                let mut inner = self.lock();
                inner.ready.remove(&asset_id);
                inner.failed.insert(asset_id.clone());
                Some(Delivery::Failed { asset_id })
            }
        }
    }

    /// Deletes what [`plan_prune`] picks, keeping the last sync's files.
    pub fn prune(&self) {
        let keep: HashSet<String> = self
            .lock()
            .items
            .iter()
            .filter_map(|item| item.asset_id.as_deref().and_then(file_name_for))
            .collect();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let files: Vec<CachedFile> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let metadata = entry
                    .metadata()
                    .ok()
                    .filter(|metadata| metadata.is_file())?;
                Some(CachedFile {
                    name: entry.file_name().to_string_lossy().into_owned(),
                    bytes: metadata.len(),
                    modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                })
            })
            .collect();
        let downloading = self
            .lock()
            .downloading
            .clone()
            .and_then(|id| file_name_for(&id));
        for name in plan_prune(&files, &keep, MAX_CACHE_BYTES) {
            // The file being written now is no left-over.
            if downloading
                .as_ref()
                .is_some_and(|current| name == format!("{current}.{PART_EXTENSION}"))
            {
                continue;
            }
            if let Err(error) = std::fs::remove_file(self.dir.join(&name)) {
                tracing::debug!(%error, name, "fichier du cache non supprimé");
            }
        }
    }
}

/// Writes the body to `file`, refused beyond `max_bytes`.
async fn write_body(
    file: &mut tokio::fs::File,
    response: &mut reqwest::Response,
    max_bytes: usize,
) -> Result<(), LinkError> {
    let mut written = 0usize;
    while let Some(chunk) = response.chunk().await.map_err(|_| LinkError::Unreachable)? {
        written = written.saturating_add(chunk.len());
        if written > max_bytes {
            return Err(LinkError::TooLarge);
        }
        file.write_all(&chunk).await.map_err(|_| LinkError::Io)?;
    }
    if written == 0 {
        return Err(LinkError::Empty);
    }
    file.flush().await.map_err(|_| LinkError::Io)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{json, Value};

    use super::*;
    use crate::soundboard::sync::parse_snapshot;

    /// A real board file: the decoder's own fixture.
    fn fixture() -> Vec<u8> {
        std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../crates/lc-audio/tests/fixtures/tone-440-mono-44k1.mp3"),
        )
        .unwrap()
    }

    fn snapshot(entries: serde_json::Value) -> Snapshot {
        parse_snapshot(&json!({ "guildId": "1", "entries": entries })).unwrap()
    }

    fn entry(item: &str, asset: Option<&str>, url: Option<&str>, processing: bool) -> Value {
        json!({ "itemId": item, "item": {
            "title": item, "assetId": asset, "mediaUrl": url, "processing": processing
        } })
    }

    #[test]
    fn the_folder_follows_the_log_folder() {
        let local = Path::new("local");
        let temp = Path::new("temp");
        assert_eq!(
            resolve_cache_dir(None, Some(local), temp, "com.livechat"),
            local.join("com.livechat").join(CACHE_DIR_NAME)
        );
        assert_eq!(
            resolve_cache_dir(None, None, temp, "com.livechat"),
            temp.join("com.livechat").join(CACHE_DIR_NAME)
        );
        let config = Path::new("isolated").join("config.json");
        assert_eq!(
            resolve_cache_dir(Some(&config), Some(local), temp, "com.livechat"),
            Path::new("isolated").join(CACHE_DIR_NAME)
        );
    }

    #[test]
    fn an_empty_variable_counts_as_unset() {
        let dir = |config: &'static str, local: &'static str| {
            cache_dir_with(
                "com.livechat",
                |name| match name {
                    crate::config::CONFIG_PATH_ENV => Some(config.into()),
                    "LOCALAPPDATA" => Some(local.into()),
                    _ => None,
                },
                Path::new("temp"),
            )
        };
        let under = |root: &str| Path::new(root).join("com.livechat").join(CACHE_DIR_NAME);
        assert_eq!(dir("", ""), under("temp"));
        assert_eq!(dir("", "local"), under("local"));
        assert_eq!(
            dir("isolated/config.json", ""),
            Path::new("isolated").join(CACHE_DIR_NAME)
        );
        // The real environment, whatever it holds.
        assert!(cache_dir_from_env("com.livechat").ends_with(CACHE_DIR_NAME));
    }

    #[test]
    fn the_limits_keep_a_long_video_and_about_twenty_minutes_decoded() {
        // A ten-minute clip (the decoder's cap) at 5 Mbit/s fits in a file.
        let long_video = lc_audio::decode::MAX_CLIP_SECONDS * 5_000_000 / 8;
        assert!(MAX_FILE_BYTES as u64 >= long_video, "{MAX_FILE_BYTES}");
        // Four of the largest files fit on disk.
        assert!(
            MAX_CACHE_BYTES >= 4 * MAX_FILE_BYTES as u64,
            "{MAX_CACHE_BYTES}"
        );
        // 20 to 25 minutes of 48 kHz stereo f32 in memory.
        let minute = 60 * lc_audio::RATE as usize * lc_audio::CHANNELS * 4;
        assert!(
            (20 * minute..=25 * minute).contains(&CLIP_BUDGET_BYTES),
            "{CLIP_BUDGET_BYTES}"
        );
    }

    #[test]
    fn only_plain_asset_ids_become_file_names() {
        assert_eq!(
            file_name_for("3f1c-AB_9").as_deref(),
            Some("3f1c-AB_9.media")
        );
        let long = "a".repeat(MAX_NAME_CHARS);
        assert!(file_name_for(&long).is_some());
        for bad in [
            "",
            "..",
            "../config",
            "a/b",
            "a\\b",
            "C:x",
            "é",
            "a.b",
            "a b",
            &"a".repeat(MAX_NAME_CHARS + 1),
        ] {
            assert_eq!(file_name_for(bad), None, "{bad:?}");
        }
    }

    fn file(name: &str, bytes: u64, age_s: u64) -> CachedFile {
        CachedFile {
            name: name.to_owned(),
            bytes,
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 - age_s),
        }
    }

    #[test]
    fn pruning_lets_the_oldest_other_files_go_until_it_fits() {
        let files = [
            file("old.media", 40, 900),
            file("kept-old.media", 50, 950),
            file("mid.media", 30, 500),
            file("new.media", 20, 10),
            file("half.media.part", 5, 1),
        ];
        let keep: HashSet<String> = ["kept-old.media".to_owned()].into();
        // 140 bytes of files: 60 must go, the oldest not kept first.
        assert_eq!(
            plan_prune(&files, &keep, 80),
            ["half.media.part", "old.media", "mid.media"]
        );
        // Room for all: only the left-over part goes.
        assert_eq!(plan_prune(&files, &keep, 140), ["half.media.part"]);
        // The kept files alone are over: they stay all the same.
        assert_eq!(
            plan_prune(&files, &keep, 10),
            ["half.media.part", "old.media", "mid.media", "new.media"]
        );
        assert!(plan_prune(&[], &keep, 0).is_empty());
    }

    fn clip(frames: usize) -> Arc<Clip> {
        Arc::new(Clip::from_stereo(vec![0.0; frames * 2]))
    }

    #[test]
    fn the_least_recently_used_clip_leaves_first() {
        // Room for 300 frames (8 bytes each).
        let mut lru = ClipLru::new(300 * 8);
        lru.insert("a", clip(100));
        lru.insert("b", clip(100));
        lru.insert("c", clip(100));
        assert_eq!(lru.used(), 2_400);
        assert!(!lru.has_room(1));
        assert!(lru.get("a").is_some(), "a is now the most recent");
        lru.insert("d", clip(100));
        assert!(!lru.contains("b"), "b was the least recently used");
        assert!(lru.contains("a") && lru.contains("c") && lru.contains("d"));
        // Replacing a clip counts it once.
        lru.insert("d", clip(50));
        assert_eq!(lru.used(), 2_000);
        // Larger than everything: not kept, nothing lost for it.
        lru.insert("huge", clip(400));
        assert!(!lru.contains("huge"));
        assert_eq!(lru.used(), 2_000);
        lru.remove("a");
        assert_eq!(lru.used(), 1_200);
        assert!(lru.get("a").is_none());
        // Exactly the whole budget: kept, alone.
        lru.insert("whole", clip(300));
        assert!(lru.contains("whole"));
        assert_eq!(lru.used(), 2_400);
        assert!(!lru.contains("c") && !lru.contains("d"));
    }

    #[test]
    fn states_follow_the_sync_and_the_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES);
        std::fs::write(dir.path().join("on-disk.media"), fixture()).unwrap();
        cache.track(Some(&snapshot(json!([
            entry("i-disk", Some("on-disk"), Some("https://x/1"), false),
            entry("i-new", Some("new"), Some("https://x/2"), false),
            entry("i-conv", Some("conv"), None, true),
            entry("i-live", None, None, false),
            entry("i-bad", Some("../bad"), Some("https://x/3"), false),
            entry("i-net", Some("net"), Some("https://x/4"), false),
            entry("i-gone", Some("gone"), Some("https://x/5"), false),
        ]))));
        let states = |cache: &Cache| cache.view().items;
        let initial = states(&cache);
        assert_eq!(initial["i-disk"], ItemState::Ready);
        assert_eq!(initial["i-new"], ItemState::Pending);
        assert_eq!(initial["i-conv"], ItemState::Pending);
        assert_eq!(initial["i-live"], ItemState::Failed);
        assert_eq!(initial["i-bad"], ItemState::Failed);

        // Downloads in the member's order, skipping what needs none.
        assert!(cache.claim_downloader());
        assert!(!cache.claim_downloader(), "one download task at a time");
        assert_eq!(
            cache.next_download(),
            Some(("new".to_owned(), "https://x/2".to_owned()))
        );
        cache.finish_download("new", Ok(()));
        assert_eq!(
            cache.next_download().map(|next| next.0).as_deref(),
            Some("net")
        );
        cache.finish_download("net", Err(LinkError::Unreachable));
        assert_eq!(
            cache.next_download().map(|next| next.0).as_deref(),
            Some("gone")
        );
        cache.finish_download("gone", Err(LinkError::Http(404)));
        assert_eq!(cache.next_download(), None);
        assert!(
            cache.claim_downloader(),
            "the task ended: a new one may start"
        );

        let after = states(&cache);
        assert_eq!(after["i-new"], ItemState::Ready);
        assert_eq!(
            after["i-net"],
            ItemState::Pending,
            "retried at the next sync"
        );
        assert_eq!(after["i-gone"], ItemState::Failed);

        // The next sync retries the network failure only.
        cache.track(Some(&snapshot(json!([
            entry("i-net", Some("net"), Some("https://x/4b"), false),
            entry("i-gone", Some("gone"), Some("https://x/5b"), false),
        ]))));
        assert_eq!(
            cache.next_download(),
            Some(("net".to_owned(), "https://x/4b".to_owned()))
        );
        assert_eq!(cache.view().items.len(), 2, "only the last sync's sounds");
        cache.track(None);
        assert!(cache.view().items.is_empty());
    }

    /// A media whose import failed (`failed` in the sync) will never be
    /// ready: it is not waited for, nor fetched, unless this device already
    /// holds its file.
    #[test]
    fn a_failed_import_is_not_waited_for_nor_fetched() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES);
        std::fs::write(dir.path().join("kept.media"), fixture()).unwrap();
        let failed = |item: &str, asset: &str, url: &str| {
            json!({ "itemId": item, "item": {
                "title": item, "assetId": asset, "mediaUrl": url,
                "processing": false, "failed": true
            } })
        };
        cache.track(Some(&snapshot(json!([
            failed("i-failed", "failed", "https://x/f"),
            failed("i-kept", "kept", "https://x/k"),
            entry("i-next", Some("next"), Some("https://x/n"), false),
        ]))));
        let states = cache.view().items;
        assert_eq!(states["i-failed"], ItemState::Failed, "not pending");
        assert_eq!(states["i-kept"], ItemState::Ready, "its file is here");
        assert!(cache.claim_downloader());
        assert_eq!(
            cache.next_download(),
            Some(("next".to_owned(), "https://x/n".to_owned())),
            "no request for a media that does not exist"
        );
    }

    #[test]
    fn an_item_with_no_way_to_its_file_fails_unless_it_is_on_its_way() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES);
        cache.track(Some(&snapshot(json!([
            entry("i-link", Some("shared"), Some("https://x/s"), false),
            entry("i-twin", Some("shared"), None, false),
            entry("i-nolink", Some("nolink"), None, false),
            entry("i-conv", None, None, true),
        ]))));
        let states = cache.view().items;
        assert_eq!(states["i-nolink"], ItemState::Failed, "no file, no link");
        assert_eq!(states["i-conv"], ItemState::Pending, "being converted");
        assert!(cache.claim_downloader());
        assert_eq!(
            cache.next_download().map(|next| next.0).as_deref(),
            Some("shared")
        );
        cache.finish_download("shared", Err(LinkError::Unreachable));
        // Its file is retried at the next sync, by the item that has a link.
        assert_eq!(cache.view().items["i-twin"], ItemState::Pending);
        assert_eq!(cache.view().items["i-nolink"], ItemState::Failed);
    }

    #[test]
    fn a_failed_download_is_retried_only_when_it_may_work_later() {
        let cases = [
            (LinkError::Unreachable, ItemState::Pending),
            (LinkError::Io, ItemState::Pending),
            (LinkError::Http(500), ItemState::Pending),
            (LinkError::Http(503), ItemState::Pending),
            (LinkError::Http(429), ItemState::Pending),
            // An expired signature: signed again by the next sync.
            (LinkError::Http(403), ItemState::Pending),
            (LinkError::Http(499), ItemState::Failed),
            (LinkError::Http(404), ItemState::Failed),
            (LinkError::TooLarge, ItemState::Failed),
            (LinkError::Empty, ItemState::Failed),
        ];
        for (error, state) in cases {
            let dir = tempfile::tempdir().unwrap();
            let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES);
            let sync = snapshot(json!([entry("i", Some("a"), Some("https://x/a"), false)]));
            cache.track(Some(&sync));
            assert_eq!(
                cache.next_download().map(|next| next.0).as_deref(),
                Some("a")
            );
            cache.finish_download("a", Err(error));
            assert_eq!(cache.view().items["i"], state, "{error:?}");
            assert_eq!(cache.next_download(), None, "{error:?}: not before a sync");
            // The next sync fetches again only what may work now.
            cache.track(Some(&sync));
            let again = cache.next_download().is_some();
            assert_eq!(again, state == ItemState::Pending, "{error:?}");
        }
    }

    #[test]
    fn a_job_for_a_file_not_on_disk_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES);
        cache.track(Some(&snapshot(json!([entry(
            "i",
            Some("away"),
            Some("https://x/a"),
            false
        )]))));
        let play = Job::Play {
            item_id: "i".into(),
            asset_id: "away".into(),
            gain: 1.0,
            preview: false,
        };
        assert!(cache.process(play).is_none());
        let preload = Job::Preload {
            asset_id: "away".into(),
        };
        assert!(cache.process(preload).is_none());
        assert_eq!(
            cache.view().items["i"],
            ItemState::Pending,
            "still to fetch"
        );
    }

    /// The files of `dir`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Answers every request with `reply`, on 127.0.0.1.
    async fn serving(reply: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
        crate::net::test_support::serve(move |_| reply.clone()).await
    }

    /// A body read until the connection closes: no length announced.
    fn unannounced(body: &[u8]) -> Vec<u8> {
        let mut reply = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n".to_vec();
        reply.extend_from_slice(body);
        reply
    }

    #[tokio::test]
    async fn a_download_lands_whole_in_its_file_up_to_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES).with_max_file_bytes(64);
        let body: Vec<u8> = (0..64u8).collect();
        // Announced, exactly the cap.
        let announced = crate::net::test_support::http_response("200 OK", &[], &body);
        let (url, task) = serving(announced).await;
        assert_eq!(cache.download("a", &format!("{url}/a")).await, Ok(()));
        task.abort();
        // Counted while it arrives, exactly the cap.
        let (url, task) = serving(unannounced(&body)).await;
        assert_eq!(cache.download("b", &format!("{url}/b")).await, Ok(()));
        task.abort();
        for name in ["a.media", "b.media"] {
            assert_eq!(
                std::fs::read(dir.path().join(name)).unwrap(),
                body,
                "{name}"
            );
        }
        assert_eq!(names(dir.path()), ["a.media", "b.media"], "no part file");
    }

    #[tokio::test]
    async fn a_download_past_the_cap_or_empty_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES).with_max_file_bytes(64);
        let download = |asset_id: &'static str, url: String| {
            let cache = &cache;
            async move { cache.download(asset_id, &format!("{url}/{asset_id}")).await }
        };
        // Announced past the cap: refused before its body is read (none
        // comes; reading it would fail as unreachable).
        let head = b"HTTP/1.1 200 OK\r\ncontent-length: 65\r\nconnection: close\r\n\r\n";
        let (url, task) = serving(head.to_vec()).await;
        assert_eq!(download("a", url).await, Err(LinkError::TooLarge));
        task.abort();
        // Not announced: counted while it arrives.
        let (url, task) = serving(unannounced(&[7; 65])).await;
        assert_eq!(download("b", url).await, Err(LinkError::TooLarge));
        task.abort();
        let (url, task) = serving(unannounced(b"")).await;
        assert_eq!(download("c", url).await, Err(LinkError::Empty));
        task.abort();
        let missing = crate::net::test_support::http_response("404 Not Found", &[], b"");
        let (url, task) = serving(missing).await;
        assert_eq!(download("d", url).await, Err(LinkError::Http(404)));
        task.abort();
        assert!(names(dir.path()).is_empty(), "{:?}", names(dir.path()));
    }

    #[test]
    fn a_play_decodes_once_then_plays_from_memory() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES);
        std::fs::write(dir.path().join("tone.media"), fixture()).unwrap();
        assert!(matches!(
            cache.lookup("i", "tone", 1.0, false),
            Lookup::NotCached
        ));
        cache.track(Some(&snapshot(json!([entry(
            "i",
            Some("tone"),
            Some("https://x/1"),
            false
        )]))));
        // The sync queued its decoding; a play goes ahead of it.
        assert!(matches!(
            cache.lookup("i", "tone", 0.5, false),
            Lookup::Queued
        ));
        let job = cache.wait_job().unwrap();
        assert_eq!(
            job,
            Job::Play {
                item_id: "i".into(),
                asset_id: "tone".into(),
                gain: 0.5,
                preview: false,
            }
        );
        let Some(Delivery::Play {
            item_id,
            clip,
            gain,
            preview,
            ..
        }) = cache.process(job)
        else {
            panic!("no play");
        };
        assert_eq!((item_id.as_str(), gain, preview), ("i", 0.5, false));
        assert!(
            (950..=1_100).contains(&clip.duration_ms()),
            "{}",
            clip.duration_ms()
        );
        // The preload finds it decoded: nothing to do.
        let preload = cache.wait_job().unwrap();
        assert!(matches!(preload, Job::Preload { .. }));
        assert!(cache.process(preload).is_none());
        assert!(matches!(
            cache.lookup("i", "tone", 1.0, false),
            Lookup::Clip(_)
        ));
        cache.stop();
        assert_eq!(cache.wait_job(), None);
    }

    #[test]
    fn a_preview_waits_for_its_decoding_as_a_preview() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES);
        std::fs::write(dir.path().join("tone.media"), fixture()).unwrap();
        cache.track(Some(&snapshot(json!([entry(
            "i",
            Some("tone"),
            Some("https://x/1"),
            false
        )]))));
        assert!(matches!(
            cache.lookup("i", "tone", 0.5, true),
            Lookup::Queued
        ));
        let job = cache.wait_job().unwrap();
        assert_eq!(
            job,
            Job::Play {
                item_id: "i".into(),
                asset_id: "tone".into(),
                gain: 0.5,
                preview: true,
            }
        );
        assert!(matches!(
            cache.process(job),
            Some(Delivery::Play {
                preview: true,
                gain: 0.5,
                ..
            })
        ));
        // Decoded already: the same job is a preview still.
        let again = Job::Play {
            item_id: "i".into(),
            asset_id: "tone".into(),
            gain: 1.0,
            preview: true,
        };
        assert!(matches!(
            cache.process(again),
            Some(Delivery::Play { preview: true, .. })
        ));
        cache.stop();
    }

    #[test]
    fn a_cancel_drops_the_plays_waiting_for_their_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES);
        std::fs::write(dir.path().join("tone.media"), fixture()).unwrap();
        cache.track(Some(&snapshot(json!([entry(
            "i",
            Some("tone"),
            Some("https://x/1"),
            false
        )]))));
        // One being decoded, two waiting: a play and a preview.
        assert!(matches!(
            cache.lookup("i", "tone", 1.0, false),
            Lookup::Queued
        ));
        let decoding = cache.wait_job().unwrap();
        assert!(matches!(decoding, Job::Play { .. }));
        assert!(matches!(
            cache.lookup("i", "tone", 1.0, false),
            Lookup::Queued
        ));
        assert!(matches!(
            cache.lookup("i", "tone", 1.0, true),
            Lookup::Queued
        ));
        cache.cancel_plays();
        let left = cache.take_jobs();
        assert!(
            left.iter().all(|job| matches!(job, Job::Preload { .. })),
            "{left:?}"
        );
        // The decoding ends: the clip is kept, nothing plays.
        assert!(cache.process(decoding).is_none(), "a cancelled play");
        assert!(matches!(
            cache.lookup("i", "tone", 1.0, false),
            Lookup::Clip(_)
        ));
        // A play asked after the cancel goes through.
        let after = Job::Play {
            item_id: "i".into(),
            asset_id: "tone".into(),
            gain: 1.0,
            preview: false,
        };
        assert!(cache.process(after).is_some());
        cache.stop();
    }

    #[test]
    fn a_broken_file_is_deleted_and_marked_failed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES);
        let path = dir.path().join("junk.media");
        std::fs::write(&path, b"not a media file at all").unwrap();
        cache.track(Some(&snapshot(json!([entry(
            "i",
            Some("junk"),
            Some("https://x/1"),
            false
        )]))));
        assert_eq!(cache.view().items["i"], ItemState::Ready);
        let job = cache.wait_job().unwrap();
        assert!(matches!(
            cache.process(job),
            Some(Delivery::Failed { asset_id }) if asset_id == "junk"
        ));
        assert!(!path.exists());
        assert_eq!(cache.view().items["i"], ItemState::Failed);
        assert!(matches!(
            cache.lookup("i", "junk", 1.0, false),
            Lookup::NotCached
        ));
        assert_eq!(cache.next_download(), None, "not fetched again this run");
    }

    #[test]
    fn a_preload_never_pushes_a_clip_out() {
        let dir = tempfile::tempdir().unwrap();
        // Room for a little less than two decoded copies of the fixture.
        let one = Clip::from_stereo(vec![0.0; 48_000 * 2]);
        let cache = Cache::new(dir.path().to_path_buf(), clip_bytes(&one) * 3 / 2);
        for name in ["a", "b"] {
            std::fs::write(dir.path().join(format!("{name}.media")), fixture()).unwrap();
        }
        cache.track(Some(&snapshot(json!([
            entry("ia", Some("a"), Some("https://x/a"), false),
            entry("ib", Some("b"), Some("https://x/b"), false),
        ]))));
        let first = cache.wait_job().unwrap();
        assert!(cache.process(first).is_none());
        let second = cache.wait_job().unwrap();
        assert!(cache.process(second).is_none());
        assert!(matches!(
            cache.lookup("ia", "a", 1.0, false),
            Lookup::Clip(_)
        ));
        // b did not fit beside a: a play decodes it and lets a go.
        assert!(matches!(
            cache.lookup("ib", "b", 1.0, false),
            Lookup::Queued
        ));
        let job = cache.wait_job().unwrap();
        assert!(matches!(cache.process(job), Some(Delivery::Play { .. })));
        assert!(matches!(
            cache.lookup("ib", "b", 1.0, false),
            Lookup::Clip(_)
        ));
        assert!(matches!(
            cache.lookup("ia", "a", 1.0, false),
            Lookup::Queued
        ));
    }

    #[test]
    fn pruning_spares_the_active_soundboard_and_the_download_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), CLIP_BUDGET_BYTES);
        std::fs::write(dir.path().join("kept.media"), b"x").unwrap();
        std::fs::write(dir.path().join("left.media.part"), b"x").unwrap();
        std::fs::write(dir.path().join("now.media.part"), b"x").unwrap();
        cache.track(Some(&snapshot(json!([
            entry("i", Some("kept"), Some("https://x/1"), false),
            entry("j", Some("now"), Some("https://x/2"), false),
        ]))));
        assert_eq!(
            cache.next_download().map(|next| next.0).as_deref(),
            Some("now")
        );
        cache.prune();
        assert!(dir.path().join("kept.media").exists());
        assert!(dir.path().join("now.media.part").exists());
        assert!(!dir.path().join("left.media.part").exists());
        // A missing folder is no error.
        Cache::new(dir.path().join("absent"), 1).prune();
    }
}
