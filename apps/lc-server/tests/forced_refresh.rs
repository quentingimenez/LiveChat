//! A forced refresh replaces a media only once the new one is ready.
//!
//! The asset of a media is shared by every board that holds it: a refresh
//! that fails must leave it playing, and one that succeeds swaps it in place.
//! A first ingestion that fails still ends `FAILED`, without files.
//!
//! The tests of a `youtube.com` link resolve that host: the pipeline checks
//! where a link points before anything else (`guard::validate_target`).
//! Nothing else leaves the machine: `yt-dlp` is a script written by the test.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lc_db::{Db, DbConfig};
use lc_domain::entities::MediaAsset;
use lc_domain::enums::{MediaKind, MediaStatus};
use lc_domain::ids::MediaAssetId;
use lc_domain::SystemClock;
use lc_media::config::MediaConfig;
use lc_media::error::MediaErrorCode;
use lc_media::source::MediaSource;
use lc_media::storage::MediaStorage;
use lc_server::media::MediaService;
use time::{Duration, UtcDateTime};

/// A valid 1x1 image: stored as is, without ffmpeg.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04, 0x00, 0x00, 0x00, 0xB5, 0x1C, 0x0C,
    0x02, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x64, 0xF8, 0x0F, 0x00,
    0x01, 0x05, 0x01, 0x01, 0x27, 0x18, 0xE3, 0x66, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44,
    0xAE, 0x42, 0x60, 0x82,
];

/// Another picture: a swap made too early, or not made, shows.
fn other_png() -> Vec<u8> {
    let mut other = TINY_PNG.to_vec();
    other.extend_from_slice(b"other");
    other
}

/// A picture big enough for a downloaded media.
fn downloaded_png() -> Vec<u8> {
    let mut picture = TINY_PNG.to_vec();
    picture.resize(2048, 0);
    picture
}

struct Fixture {
    dir: tempfile::TempDir,
    db: Db,
    config: MediaConfig,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("temporary folder");
        let mut config = MediaConfig::default();
        config.storage.directory = dir.path().join("media");
        // The metadata of a link fails at once: nothing listens on the
        // discard port of the loopback.
        config.resolve.youtube_oembed_endpoint = "http://127.0.0.1:9/oembed".to_owned();
        Self {
            dir,
            db: Db::open_in_memory(&DbConfig::default())
                .await
                .expect("database"),
            config,
        }
    }

    fn service(&self) -> MediaService {
        MediaService::new(self.config.clone(), self.db.clone(), Arc::new(SystemClock))
            .expect("service")
    }

    fn file(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = self.dir.path().join(name);
        std::fs::write(&path, content).expect("file");
        path
    }

    async fn row(&self, asset_id: MediaAssetId) -> MediaAsset {
        self.db
            .media_assets()
            .get(asset_id)
            .await
            .expect("read")
            .expect("row")
    }

    async fn row_of(&self, source_hash: &str) -> MediaAsset {
        self.db
            .media_assets()
            .get_by_source_hash(source_hash)
            .await
            .expect("read")
            .expect("row")
    }

    /// Checks that the media still plays: same row, `READY`, same bytes.
    async fn assert_still_plays(&self, before: &MediaAsset, bytes: &[u8]) {
        let now = self.row(before.id).await;
        assert_eq!(now.status, MediaStatus::Ready, "row: {now:?}");
        assert_eq!(now.error, None);
        assert_eq!(now.storage_path, before.storage_path);
        assert_eq!(now.size_bytes, before.size_bytes);
        assert_eq!(
            std::fs::read(Path::new(&before.storage_path)).ok(),
            Some(bytes.to_vec()),
            "the stored file must not change"
        );
    }

    /// Names of the files in the storage root.
    fn stored_names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.config.storage.directory)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Path where the media of `source_hash` is stored with `extension`.
    fn variant(&self, source_hash: &str, extension: &str) -> PathBuf {
        MediaStorage::new(&self.config.storage).variant_path(source_hash, extension)
    }

    /// A `READY` video of `source`, with its file, as an earlier ingestion
    /// left it.
    async fn ready_video(&self, source: &MediaSource, bytes: &[u8]) -> MediaAsset {
        self.ready_video_as(source, bytes, |_| {}).await
    }

    /// [`Self::ready_video`], with its row changed by `tweak` before it is
    /// written.
    async fn ready_video_as(
        &self,
        source: &MediaSource,
        bytes: &[u8],
        tweak: impl FnOnce(&mut MediaAsset),
    ) -> MediaAsset {
        std::fs::create_dir_all(&self.config.storage.directory).expect("storage");
        let stored = self.variant(&source.source_hash, "mp4");
        std::fs::write(&stored, bytes).expect("stored file");
        let now = UtcDateTime::now();
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: source.source_hash.clone(),
            source_url: source.canonical_url.clone(),
            source_title: Some("Old title".to_owned()),
            kind: MediaKind::Video,
            mime: "video/mp4".to_owned(),
            duration_sec: Some(5),
            duration_cs: Some(500),
            width: None,
            height: None,
            is_vertical: false,
            crop: None,
            storage_path: stored.to_string_lossy().into_owned(),
            size_bytes: i64::try_from(bytes.len()).unwrap(),
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: now,
            expires_at: now + Duration::hours(1),
            created_at: now,
        };
        let mut asset = asset;
        tweak(&mut asset);
        self.db.media_assets().insert(&asset).await.expect("row");
        asset
    }
}

/// A `READY` upload, stored by the real pipeline.
async fn ready_upload(fixture: &Fixture, digest: &str) -> MediaAsset {
    let input = fixture.file("first.png", TINY_PNG);
    let asset = fixture
        .service()
        .ingest_file_with_cache(&input, "first.png", Some("image/png"), digest, false)
        .await
        .expect("first upload");
    assert!(asset.is_ready());
    fixture.assert_still_plays(&asset, TINY_PNG).await;
    asset
}

/// A `yt-dlp` that "downloads" `picture`: it writes it next to its output
/// template (`-o`) and prints its name. Every other call (live probe,
/// metadata) names no output and fails, so the link goes without metadata.
fn ytdlp_downloading(dir: &Path, picture: &[u8]) -> PathBuf {
    let source = dir.join("picture-to-download.png");
    std::fs::write(&source, picture).expect("picture");
    #[cfg(windows)]
    {
        let path = dir.join("yt-dlp.cmd");
        let script = format!(
            "@echo off\r\n\
             echo %* | findstr /c:\"--dump-single-json\" > nul\r\n\
             if not errorlevel 1 exit /b 1\r\n\
             set \"OUTPUT=\"\r\n\
             :next\r\n\
             if \"%~1\"==\"\" goto copy\r\n\
             if \"%~1\"==\"-o\" set \"OUTPUT=%~2\"\r\n\
             shift\r\n\
             goto next\r\n\
             :copy\r\n\
             if not defined OUTPUT exit /b 1\r\n\
             for %%F in (\"%OUTPUT%\") do copy /y \"{}\" \"%%~dpFdownload.png\" > nul\r\n\
             echo download.png\r\n",
            source.display()
        );
        std::fs::write(&path, script).expect("script");
        path
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("yt-dlp");
        let script = format!(
            "#!/bin/sh\n\
             case \"$*\" in *--dump-single-json*) exit 1 ;; esac\n\
             output=\n\
             while [ \"$#\" -gt 0 ]; do\n\
             \x20 if [ \"$1\" = -o ]; then output=$2; fi\n\
             \x20 shift\n\
             done\n\
             [ -n \"$output\" ] || exit 1\n\
             cp '{}' \"$(dirname \"$output\")/download.png\"\n\
             echo download.png\n",
            source.display()
        );
        std::fs::write(&path, script).expect("script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("script");
        path
    }
}

/// A `yt-dlp` on a video link whose live has ended: the download says it
/// skipped a live, the probe that follows finds it offline.
fn ytdlp_on_an_ended_live(dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = dir.join("yt-dlp.cmd");
        let script = "@echo off\r\n\
                      echo %* | findstr /c:\"--dump-single-json\" > nul\r\n\
                      if errorlevel 1 goto download\r\n\
                      echo ERROR: [youtube] refreshEnded: The channel is not currently live 1>&2\r\n\
                      exit /b 1\r\n\
                      :download\r\n\
                      echo [lc-media] live_status=is_live\r\n";
        std::fs::write(&path, script).expect("script");
        path
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("yt-dlp");
        let script = "#!/bin/sh\n\
                      case \"$*\" in *--dump-single-json*)\n\
                      \x20 echo 'ERROR: [youtube] refreshEnded: The channel is not currently live' >&2\n\
                      \x20 exit 1 ;;\n\
                      esac\n\
                      echo '[lc-media] live_status=is_live'\n";
        std::fs::write(&path, script).expect("script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("script");
        path
    }
}

/// The test double of `yt-dlp` on a running live, shared with the unit tests.
fn ytdlp_on_a_live() -> PathBuf {
    let extension = if cfg!(windows) { "cmd" } else { "sh" };
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/media/fixtures")
        .join(format!("fake-ytdlp-probe-online.{extension}"))
}

#[tokio::test]
async fn an_upload_survives_a_refresh_whose_conversion_fails() {
    let fixture = Fixture::new().await;
    let digest = "a".repeat(64);
    let before = ready_upload(&fixture, &digest).await;
    let stored = fixture.stored_names();

    let unreadable = fixture.file("second.mp4", b"not a media");
    fixture
        .service()
        .ingest_file_with_cache(&unreadable, "second.mp4", Some("video/mp4"), &digest, true)
        .await
        .expect_err("an unreadable file must be refused");

    fixture.assert_still_plays(&before, TINY_PNG).await;
    assert_eq!(fixture.stored_names(), stored);
}

#[tokio::test]
async fn an_upload_survives_a_refresh_refused_by_the_cache_budget() {
    let mut fixture = Fixture::new().await;
    let digest = "b".repeat(64);
    let before = ready_upload(&fixture, &digest).await;
    let stored = fixture.stored_names();

    let input = fixture.file("second.png", &other_png());
    fixture.config.storage.cache_max_total_bytes = 1;
    let error = fixture
        .service()
        .ingest_file_with_cache(&input, "second.png", Some("image/png"), &digest, true)
        .await
        .expect_err("the budget must refuse the new file");
    assert_eq!(
        error.media_error().map(|error| error.code()),
        Some(MediaErrorCode::CacheStorageLimitReached)
    );

    fixture.assert_still_plays(&before, TINY_PNG).await;
    assert_eq!(fixture.stored_names(), stored);
}

#[tokio::test]
async fn a_forced_upload_replaces_the_media_in_place() {
    let fixture = Fixture::new().await;
    let digest = "c".repeat(64);
    let before = ready_upload(&fixture, &digest).await;

    let other = other_png();
    let input = fixture.file("second.png", &other);
    let after = fixture
        .service()
        .ingest_file_with_cache(&input, "second.png", Some("image/png"), &digest, true)
        .await
        .expect("refreshed");

    assert_eq!(after.id, before.id);
    assert_eq!(after.status, MediaStatus::Ready);
    assert_eq!(after.size_bytes, i64::try_from(other.len()).unwrap());
    assert_eq!(after.source_url, "upload:second.png");
    let row = fixture.row(before.id).await;
    assert_eq!(row.size_bytes, i64::try_from(other.len()).unwrap());
    assert_eq!(row.storage_path, after.storage_path);
    assert_eq!(std::fs::read(&after.storage_path).unwrap(), other);
    assert_eq!(
        fixture.stored_names().len(),
        1,
        "{:?}",
        fixture.stored_names()
    );
}

/// The file being replaced leaves the cache with the swap: it is not counted
/// against the new one.
#[tokio::test]
async fn a_refresh_is_not_refused_for_the_file_it_replaces() {
    let mut fixture = Fixture::new().await;
    let digest = "d".repeat(64);
    let before = ready_upload(&fixture, &digest).await;

    let other = other_png();
    let input = fixture.file("second.png", &other);
    fixture.config.storage.cache_max_total_bytes = u64::try_from(other.len()).unwrap();
    let after = fixture
        .service()
        .ingest_file_with_cache(&input, "second.png", Some("image/png"), &digest, true)
        .await
        .expect("the new file fits once the old one is gone");

    assert_eq!(after.id, before.id);
    assert_eq!(std::fs::read(&after.storage_path).unwrap(), other);
}

#[tokio::test]
async fn a_failed_first_upload_ends_failed_without_files() {
    let fixture = Fixture::new().await;
    let digest = "e".repeat(64);
    let source = MediaSource::from_upload("second.mp4", &digest);
    // Left by an earlier ingestion whose row is gone.
    std::fs::create_dir_all(&fixture.config.storage.directory).expect("storage");
    std::fs::write(fixture.variant(&source.source_hash, "png"), TINY_PNG).expect("leftover");

    let unreadable = fixture.file("second.mp4", b"not a media");
    fixture
        .service()
        .ingest_file_with_cache(&unreadable, "second.mp4", Some("video/mp4"), &digest, false)
        .await
        .expect_err("an unreadable file must be refused");

    let row = fixture.row_of(&source.source_hash).await;
    assert_eq!(row.status, MediaStatus::Failed);
    assert!(row.error.is_some());
    assert_eq!(fixture.stored_names(), Vec::<String>::new());
}

#[tokio::test]
async fn a_first_upload_refused_by_the_budget_ends_failed_without_files() {
    let mut fixture = Fixture::new().await;
    fixture.config.storage.cache_max_total_bytes = 1;
    let digest = "f".repeat(64);
    let input = fixture.file("first.png", TINY_PNG);

    let error = fixture
        .service()
        .ingest_file_with_cache(&input, "first.png", Some("image/png"), &digest, false)
        .await
        .expect_err("the budget must refuse the file");

    assert_eq!(
        error.media_error().map(|error| error.code()),
        Some(MediaErrorCode::CacheStorageLimitReached)
    );
    let source = MediaSource::from_upload("first.png", &digest);
    let row = fixture.row_of(&source.source_hash).await;
    assert_eq!(row.status, MediaStatus::Failed);
    assert_eq!(fixture.stored_names(), Vec::<String>::new());
}

#[tokio::test]
async fn a_link_survives_a_refresh_that_fails() {
    let fixture = Fixture::new().await;
    // Refused before any network access.
    let raw = "file:/missing/forced-refresh.mp4";
    let source = MediaSource::from_raw(raw).expect("source");
    let before = fixture.ready_video(&source, b"old video").await;

    fixture
        .service()
        .ingest(Some(raw), None, true)
        .await
        .expect_err("the link must be refused");

    fixture.assert_still_plays(&before, b"old video").await;
}

/// A refresh starts by touching the row, like a cache hit: the media it
/// keeps playing is evicted last and does not expire while it runs.
#[tokio::test]
async fn a_refresh_touches_the_media_it_keeps_playing() {
    let fixture = Fixture::new().await;
    let raw = "file:/missing/touched.mp4";
    let source = MediaSource::from_raw(raw).expect("source");
    let before = fixture
        .ready_video_as(&source, b"old video", |asset| {
            asset.last_accessed_at -= Duration::hours(2);
            asset.expires_at = asset.created_at + Duration::minutes(1);
        })
        .await;

    fixture
        .service()
        .ingest(Some(raw), None, true)
        .await
        .expect_err("the link must be refused");

    let after = fixture.row(before.id).await;
    assert!(
        after.last_accessed_at > before.last_accessed_at,
        "{after:?}"
    );
    assert!(after.expires_at > before.expires_at, "{after:?}");
    fixture.assert_still_plays(&before, b"old video").await;
}

/// A video link found to be a live that has ended since: the refresh fails,
/// and the video it was meant to replace still plays.
#[tokio::test]
async fn a_link_survives_a_refresh_that_finds_an_ended_live() {
    let mut fixture = Fixture::new().await;
    fixture.config.tools.ytdlp = ytdlp_on_an_ended_live(fixture.dir.path());
    let raw = "https://www.youtube.com/watch?v=refreshEnded";
    let source = MediaSource::from_raw(raw).expect("source");
    let before = fixture.ready_video(&source, b"old video").await;
    let stored = fixture.stored_names();

    let error = fixture
        .service()
        .ingest(Some(raw), None, true)
        .await
        .expect_err("an ended live must be refused");

    assert_eq!(
        error.media_error().map(|error| error.code()),
        Some(MediaErrorCode::LiveOffline),
        "{error:?}"
    );
    fixture.assert_still_plays(&before, b"old video").await;
    assert_eq!(fixture.stored_names(), stored);
}

#[tokio::test]
async fn a_link_survives_a_refresh_refused_by_the_cache_budget() {
    let mut fixture = Fixture::new().await;
    fixture.config.tools.ytdlp = ytdlp_downloading(fixture.dir.path(), &downloaded_png());
    let raw = "https://www.youtube.com/watch?v=refreshFull";
    let source = MediaSource::from_raw(raw).expect("source");
    let before = fixture.ready_video(&source, b"old video").await;
    let stored = fixture.stored_names();
    fixture.config.storage.cache_max_total_bytes = 1;

    let error = fixture
        .service()
        .ingest(Some(raw), None, true)
        .await
        .expect_err("the budget must refuse the new file");

    assert_eq!(
        error.media_error().map(|error| error.code()),
        Some(MediaErrorCode::CacheStorageLimitReached),
        "{error:?}"
    );
    fixture.assert_still_plays(&before, b"old video").await;
    assert_eq!(fixture.stored_names(), stored);
}

#[tokio::test]
async fn a_forced_link_replaces_the_media_in_place() {
    let mut fixture = Fixture::new().await;
    let picture = downloaded_png();
    fixture.config.tools.ytdlp = ytdlp_downloading(fixture.dir.path(), &picture);
    let raw = "https://www.youtube.com/watch?v=refreshDone";
    let source = MediaSource::from_raw(raw).expect("source");
    let before = fixture.ready_video(&source, b"old video").await;

    let after = fixture
        .service()
        .ingest(Some(raw), None, true)
        .await
        .expect("refreshed");

    assert_eq!(after.id, before.id);
    assert_eq!(after.status, MediaStatus::Ready);
    assert_eq!(after.kind, MediaKind::Image);
    assert_eq!(after.size_bytes, i64::try_from(picture.len()).unwrap());
    assert_eq!(std::fs::read(&after.storage_path).unwrap(), picture);
    // The old video went with the swap.
    assert!(!Path::new(&before.storage_path).exists());
    assert_eq!(
        fixture.stored_names(),
        vec![format!(
            "{}.png",
            lc_media::storage::sanitize_hash(&source.source_hash)
        )]
    );
}

/// A playable video link that turns out to be a running live becomes it: a
/// live keeps no file.
#[tokio::test]
async fn a_forced_link_found_live_replaces_the_video() {
    let mut fixture = Fixture::new().await;
    fixture.config.tools.ytdlp = ytdlp_on_a_live();
    let raw = "https://www.youtube.com/watch?v=refreshLive";
    let source = MediaSource::from_raw(raw).expect("source");
    let before = fixture.ready_video(&source, b"old video").await;

    let after = fixture
        .service()
        .ingest(Some(raw), None, true)
        .await
        .expect("a running live");

    assert_eq!(after.id, before.id);
    assert_eq!(after.kind, MediaKind::Live);
    assert_eq!(after.status, MediaStatus::Ready);
    assert_eq!(fixture.stored_names(), Vec::<String>::new());
}
