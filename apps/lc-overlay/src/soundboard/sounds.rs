//! The soundboard's sounds as this device sees them, with none of their
//! files: each sound is fetched while it plays ([`super::stream`]), and
//! nothing of it stays once it is over, on the disk or in memory.
//!
//! What is kept is small and about the sounds, not their content:
//!
//! - the last sync's sounds and the URL each plays from ([`Sounds::track`]),
//!   and the state the board shows: `ready` (it can be played), `pending`
//!   (the server still converts it) or `failed` (the server's import
//!   failed, or this build cannot read the file);
//! - the loudness each sound reached the microphone at, measured while it
//!   played whole (a number per sound, for the microphone's reference);
//! - the stops made so far, so that a sound whose start was on its way
//!   when the user stopped never starts after the stop.
//!
//! Earlier versions downloaded every sound into a cache folder: the folder
//! is deleted once ([`remove_leftover_cache`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::Serialize;

use super::stream::{PlayFailure, Played};
use super::sync::Snapshot;

/// The folder where earlier versions kept the sounds' files.
pub const CACHE_DIR_NAME: &str = "soundboard-cache";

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

/// The folder of earlier versions: next to the configuration of an
/// isolated instance, otherwise under `%LOCALAPPDATA%\<identifier>` (the
/// temporary folder without it), like the log folder.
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

/// Deletes the cache folder of earlier versions and everything in it;
/// `true` when there was one. Only a folder named [`CACHE_DIR_NAME`] is
/// ever deleted.
pub fn remove_leftover_cache(dir: &Path) -> bool {
    if dir.file_name().and_then(|name| name.to_str()) != Some(CACHE_DIR_NAME) || !dir.is_dir() {
        return false;
    }
    match std::fs::remove_dir_all(dir) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, dir = %dir.display(), "ancien cache de la soundboard non supprimé");
            false
        }
    }
}

/// One sound of the last sync.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tracked {
    item_id: String,
    asset_id: Option<String>,
    /// What it plays from: its sound alone, else its media.
    url: Option<String>,
    processing: bool,
    /// The server's import of the media failed.
    failed: bool,
}

#[derive(Debug, Default)]
struct Inner {
    items: Vec<Tracked>,
    /// Assets whose file this build cannot read (this run).
    unreadable: HashSet<String>,
    /// Loudness each asset reached the microphone at (LUFS), measured
    /// while it played whole. A silent asset has none.
    loudness: HashMap<String, f32>,
    /// Stops so far ([`Sounds::cancel_plays_then`]).
    cancels: u64,
}

/// What a play is asked to fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetch {
    pub asset_id: String,
    pub url: String,
    /// The stops made before it ([`Sounds::unless_cancelled`]).
    pub cancels: u64,
}

/// Why a sound cannot be played now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unplayable {
    /// Not in the last sync.
    Unknown,
    /// Not playable (yet): still converted, failed, or without a file.
    NotReady,
}

/// The sounds, shared by the sync, the commands and the plays.
#[derive(Debug, Default)]
pub struct Sounds {
    inner: Mutex<Inner>,
}

impl Sounds {
    pub fn new() -> Sounds {
        Sounds::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Follows the sounds of a sync (`None`: no soundboard). A sound that
    /// left takes its loudness with it.
    pub fn track(&self, snapshot: Option<&Snapshot>) {
        let items: Vec<Tracked> = snapshot
            .map(|snapshot| {
                snapshot
                    .entries
                    .iter()
                    .map(|entry| Tracked {
                        item_id: entry.item_id.clone(),
                        asset_id: entry.asset_id.clone(),
                        url: entry.audio_url.clone().or_else(|| entry.media_url.clone()),
                        processing: entry.processing,
                        failed: entry.failed,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let on_board: HashSet<&str> = items
            .iter()
            .filter_map(|item| item.asset_id.as_deref())
            .collect();
        let mut inner = self.lock();
        inner
            .loudness
            .retain(|asset_id, _| on_board.contains(asset_id.as_str()));
        inner
            .unreadable
            .retain(|asset_id| on_board.contains(asset_id.as_str()));
        inner.items = items;
    }

    fn state(inner: &Inner, item: &Tracked) -> ItemState {
        match item.asset_id.as_deref() {
            _ if item.failed => ItemState::Failed,
            Some(asset_id) if inner.unreadable.contains(asset_id) => ItemState::Failed,
            _ if item.processing => ItemState::Pending,
            Some(_) if item.url.is_some() => ItemState::Ready,
            // No file to fetch: a live, or an item without asset.
            _ => ItemState::Failed,
        }
    }

    /// The state of each sound of the last sync.
    pub fn view(&self) -> CacheView {
        let inner = self.lock();
        let items = inner
            .items
            .iter()
            .map(|item| (item.item_id.clone(), Sounds::state(&inner, item)))
            .collect();
        CacheView { items }
    }

    /// What to fetch to play `item_id`.
    pub fn fetch(&self, item_id: &str) -> Result<Fetch, Unplayable> {
        let inner = self.lock();
        let item = inner
            .items
            .iter()
            .find(|item| item.item_id == item_id)
            .ok_or(Unplayable::Unknown)?;
        if Sounds::state(&inner, item) != ItemState::Ready {
            return Err(Unplayable::NotReady);
        }
        match (item.asset_id.clone(), item.url.clone()) {
            (Some(asset_id), Some(url)) => Ok(Fetch {
                asset_id,
                url,
                cancels: inner.cancels,
            }),
            _ => Err(Unplayable::NotReady),
        }
    }

    /// Loudness in the microphone of the last sync's sounds that were
    /// measured (LUFS), one per asset.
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

    /// Keeps what a play of `asset_id` taught; `true` when the board's view
    /// changed (a file this build cannot read).
    pub fn record(&self, asset_id: &str, outcome: &Result<Played, PlayFailure>) -> bool {
        let mut inner = self.lock();
        match outcome {
            Ok(Played {
                loudness: Some(lufs),
                ..
            }) => {
                inner.loudness.insert(asset_id.to_owned(), *lufs);
                false
            }
            Ok(_) | Err(PlayFailure::Fetch(_)) => false,
            Err(PlayFailure::Decode(_)) => inner.unreadable.insert(asset_id.to_owned()),
        }
    }

    /// A stop (`soundboard_stop`): the sounds whose start is on its way do
    /// not start; then `then` (the stop sent to the engine), under the lock
    /// [`Sounds::unless_cancelled`] takes, so a start is either handed over
    /// before both, or never.
    pub fn cancel_plays_then<R>(&self, then: impl FnOnce() -> R) -> R {
        let mut inner = self.lock();
        inner.cancels += 1;
        then()
    }

    /// Runs `send` (the sound handed to the engine) unless a stop came
    /// since the fetch stamped `cancels`; `None` when one did.
    pub fn unless_cancelled<R>(&self, cancels: u64, send: impl FnOnce() -> R) -> Option<R> {
        let inner = self.lock();
        (inner.cancels == cancels).then(send)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::soundboard::stream::FetchError;
    use crate::soundboard::sync::parse_snapshot;
    use lc_audio::decode::DecodeError;

    fn snapshot(entries: serde_json::Value) -> Snapshot {
        parse_snapshot(&json!({ "guildId": "1", "categories": [], "entries": entries })).unwrap()
    }

    fn played(loudness: Option<f32>) -> Result<Played, PlayFailure> {
        Ok(Played {
            started: true,
            loudness,
            whole: loudness.is_some(),
        })
    }

    #[test]
    fn the_cache_folder_of_earlier_versions_is_where_it_was() {
        let dir = |path: &'static str| Path::new(path);
        assert_eq!(
            resolve_cache_dir(None, Some(dir("local")), dir("tmp"), "com.livechat"),
            Path::new("local").join("com.livechat").join(CACHE_DIR_NAME)
        );
        assert_eq!(
            resolve_cache_dir(None, None, dir("tmp"), "com.livechat"),
            Path::new("tmp").join("com.livechat").join(CACHE_DIR_NAME)
        );
        assert_eq!(
            resolve_cache_dir(
                Some(dir("isolated/config.json")),
                Some(dir("local")),
                dir("tmp"),
                "com.livechat"
            ),
            Path::new("isolated").join(CACHE_DIR_NAME)
        );
        let empty = |_: &str| Some(std::ffi::OsString::new());
        assert_eq!(
            cache_dir_with("com.livechat", empty, dir("tmp")),
            Path::new("tmp").join("com.livechat").join(CACHE_DIR_NAME)
        );
    }

    #[test]
    fn the_leftover_cache_is_deleted_and_nothing_else() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join(CACHE_DIR_NAME);
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("a.media"), b"sound").unwrap();
        std::fs::write(cache.join("b.media.part"), b"half").unwrap();
        let other = root.path().join("logs");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("overlay.log"), b"kept").unwrap();
        assert!(!remove_leftover_cache(&other), "another folder");
        assert!(other.join("overlay.log").is_file());
        assert!(remove_leftover_cache(&cache));
        assert!(!cache.exists());
        assert!(!remove_leftover_cache(&cache), "already gone");
    }

    #[test]
    fn a_sound_plays_from_its_sound_alone_else_from_its_media() {
        let sounds = Sounds::new();
        sounds.track(Some(&snapshot(json!([
            { "itemId": "video", "item": { "assetId": "v",
                "mediaUrl": "https://x/v", "audioUrl": "https://x/v/audio" } },
            { "itemId": "old", "item": { "assetId": "o", "mediaUrl": "https://x/o" } },
        ]))));
        assert_eq!(sounds.fetch("video").unwrap().url, "https://x/v/audio");
        assert_eq!(sounds.fetch("old").unwrap().url, "https://x/o");
        assert_eq!(sounds.fetch("nope"), Err(Unplayable::Unknown));
    }

    #[test]
    fn each_sound_says_whether_it_can_play() {
        let sounds = Sounds::new();
        sounds.track(Some(&snapshot(json!([
            { "itemId": "ready", "item": { "assetId": "a", "mediaUrl": "https://x/a" } },
            { "itemId": "converting", "item": { "assetId": "b", "processing": true } },
            { "itemId": "broken", "item": { "assetId": "c", "failed": true, "mediaUrl": "https://x/c" } },
            { "itemId": "live", "item": { "title": "no file" } },
        ]))));
        let view = sounds.view().items;
        assert_eq!(view["ready"], ItemState::Ready);
        assert_eq!(view["converting"], ItemState::Pending);
        assert_eq!(view["broken"], ItemState::Failed);
        assert_eq!(view["live"], ItemState::Failed);
        assert_eq!(sounds.fetch("converting"), Err(Unplayable::NotReady));
        assert_eq!(sounds.fetch("broken"), Err(Unplayable::NotReady));
        sounds.track(None);
        assert!(sounds.view().items.is_empty());
    }

    #[test]
    fn a_file_this_build_cannot_read_fails_and_a_network_failure_does_not() {
        let sounds = Sounds::new();
        let board = snapshot(json!([
            { "itemId": "ia", "item": { "assetId": "a", "mediaUrl": "https://x/a" } },
        ]));
        sounds.track(Some(&board));
        let unreachable = Err(PlayFailure::Fetch(FetchError::Unreachable));
        assert!(!sounds.record("a", &unreachable));
        assert_eq!(sounds.view().items["ia"], ItemState::Ready);
        let unreadable = Err(PlayFailure::Decode(DecodeError::Unsupported));
        assert!(sounds.record("a", &unreadable));
        assert!(!sounds.record("a", &unreadable), "told once");
        assert_eq!(sounds.view().items["ia"], ItemState::Failed);
        // The sound leaves the board, comes back: tried again.
        sounds.track(None);
        sounds.track(Some(&board));
        assert_eq!(sounds.view().items["ia"], ItemState::Ready);
    }

    #[test]
    fn the_loudness_of_whole_plays_is_kept_while_the_sound_stays() {
        let sounds = Sounds::new();
        let board = snapshot(json!([
            { "itemId": "ia", "item": { "assetId": "a", "mediaUrl": "https://x/a" } },
            { "itemId": "ib", "item": { "assetId": "a", "mediaUrl": "https://x/a" } },
        ]));
        sounds.track(Some(&board));
        assert!(sounds.sound_loudness().is_empty());
        // A play cut short teaches nothing.
        sounds.record("a", &played(None));
        assert!(sounds.sound_loudness().is_empty());
        sounds.record("a", &played(Some(-14.0)));
        // Two items of one asset: counted once.
        assert_eq!(sounds.sound_loudness(), [-14.0]);
        sounds.track(Some(&snapshot(json!([]))));
        sounds.track(Some(&board));
        assert!(sounds.sound_loudness().is_empty(), "it left in between");
    }

    #[test]
    fn a_stop_wins_over_a_start_on_its_way() {
        let sounds = Sounds::new();
        sounds.track(Some(&snapshot(json!([
            { "itemId": "ia", "item": { "assetId": "a", "mediaUrl": "https://x/a" } },
        ]))));
        let fetch = sounds.fetch("ia").unwrap();
        assert_eq!(sounds.unless_cancelled(fetch.cancels, || 1), Some(1));
        assert_eq!(sounds.cancel_plays_then(|| "stopped"), "stopped");
        assert_eq!(sounds.unless_cancelled(fetch.cancels, || 1), None);
        // A play asked for after the stop starts.
        let later = sounds.fetch("ia").unwrap();
        assert_eq!(sounds.unless_cancelled(later.cancels, || 2), Some(2));
    }
}
