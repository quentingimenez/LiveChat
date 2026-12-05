//! Uploads that play while they are received (see `media_upload_stream`), with
//! a stream opener that reads the uploaded file without ffmpeg.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use axum::body::Body;
use axum::http::StatusCode;
use axum::Router;
use lc_db::Db;
use lc_domain::{
    MediaAsset, MediaAssetId, MediaBoardItemId, MediaStatus, OverlayClient, OverlaySessionMode,
};
use lc_media::acquire::BorrowedFile;
use lc_media::config::MediaConfig;
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::growing::GrowingFile;
use lc_media::progressive_head::ProgressiveHead;
use lc_media::resolve::ResolvedMedia;
use lc_media::source::MediaSource;
use lc_protocol::{BoardChange, ServerMessage};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use crate::app::AppState;
use crate::ingestions::{IngestionEntry, IngestionSource, MAX_PROCESSING_PER_CLIENT};
use crate::media::progressive::{ProgressiveOpener, ProgressiveSource};

use super::media_upload_tests::{
    attach_member, cancel_request, complete_request, create_request, guild, harness,
    insert_board_item_for, insert_cached_upload, insert_client, open_part, open_upload,
    part_request, send_json, upload_file, wait_finished, wait_until, RecordingHub, TINY_PNG, TOKEN,
};

/// Long enough for the rule to pass with the first bytes.
const LONG: f64 = 1_000_000.0;
/// Too short for the rule to ever pass.
const SHORT: f64 = 1.0;
/// Bytes of the first half of [`file_bytes`].
const HALF: usize = 1_000;

/// A file the ordinary path can ingest without ffmpeg.
fn file_bytes() -> Vec<u8> {
    let mut bytes = TINY_PNG.to_vec();
    bytes.resize(2 * HALF, 7);
    bytes
}

fn file_hash() -> String {
    format!("{:x}", Sha256::digest(file_bytes()))
}

fn file_key() -> String {
    format!("upload:sha256:{}", file_hash())
}

fn closed() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(0))
}

fn open() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(Semaphore::MAX_PERMITS))
}

/// Opener of uploads: its streams end with their file.
struct UploadOpener {
    /// Duration of the file; `None` when it cannot be read from its start.
    duration: Option<Option<f64>>,
    fail_open: bool,
    probe_gate: Arc<Semaphore>,
    open_gate: Arc<Semaphore>,
    finish_gate: Arc<Semaphore>,
    /// A permit breaks the stream, whatever its file becomes.
    broken: Arc<Semaphore>,
    probes: AtomicUsize,
    opens: AtomicUsize,
    titles: AtomicUsize,
    aborted: Mutex<Vec<Arc<AtomicBool>>>,
}

impl UploadOpener {
    fn new(duration: Option<Option<f64>>) -> Self {
        Self {
            duration,
            fail_open: false,
            probe_gate: open(),
            open_gate: open(),
            finish_gate: open(),
            broken: closed(),
            probes: AtomicUsize::new(0),
            opens: AtomicUsize::new(0),
            titles: AtomicUsize::new(0),
            aborted: Mutex::new(Vec::new()),
        }
    }

    fn lasting(duration: f64) -> Self {
        Self::new(Some(Some(duration)))
    }

    /// Keeps the end of the streams until the test lets it go.
    fn unfinished(mut self) -> Self {
        self.finish_gate = closed();
        self
    }

    /// Keeps the opening of the streams until the test lets it go.
    fn unopened(mut self) -> Self {
        self.open_gate = closed();
        self
    }

    fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    fn probes(&self) -> usize {
        self.probes.load(Ordering::SeqCst)
    }

    /// Whether each stream was aborted, in opening order.
    fn aborted(&self) -> Vec<bool> {
        self.aborted
            .lock()
            .unwrap()
            .iter()
            .map(|flag| flag.load(Ordering::SeqCst))
            .collect()
    }
}

struct UploadSource {
    head: ProgressiveHead,
    spool: PathBuf,
    input: BorrowedFile,
    finish_gate: Arc<Semaphore>,
    broken: Arc<Semaphore>,
    aborted: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl ProgressiveSource for UploadSource {
    fn head(&self) -> &ProgressiveHead {
        &self.head
    }

    fn spool_path(&self) -> &Path {
        &self.spool
    }

    fn received_bytes(&self) -> u64 {
        self.input.file.received()
    }

    fn is_finished(&self) -> bool {
        self.input.file.is_finished()
    }

    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        self.input.file.read_at(offset, max).await
    }

    async fn finish(&self) -> MediaResult<u64> {
        let received = tokio::select! {
            _broken = self.broken.acquire() => Err(failure("the stream broke")),
            received = self.input.file.wait_finished() => received,
        }?;
        // The conversion can still break once the whole file is here.
        tokio::select! {
            _broken = self.broken.acquire() => Err(failure("the stream broke")),
            _permit = self.finish_gate.acquire() => Ok(received),
        }
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        let _removed = std::fs::remove_file(&self.spool);
    }

    fn whole_upload(&self) -> Option<BorrowedFile> {
        self.input.whole()
    }
}

fn failure(message: &str) -> MediaError {
    MediaError::new(MediaErrorCode::UnsupportedSource, message)
}

#[async_trait::async_trait]
impl ProgressiveOpener for UploadOpener {
    async fn open(
        &self,
        _config: &MediaConfig,
        _source: &MediaSource,
        _resolved: Option<&ResolvedMedia>,
        _spool_dir: &Path,
    ) -> MediaResult<Arc<dyn ProgressiveSource>> {
        Err(failure("an upload is not a link"))
    }

    async fn open_file(
        &self,
        _config: &MediaConfig,
        input: BorrowedFile,
        spool_dir: &Path,
    ) -> MediaResult<Arc<dyn ProgressiveSource>> {
        let index = self.opens.fetch_add(1, Ordering::SeqCst);
        let _permit = self.open_gate.acquire().await.unwrap();
        if self.fail_open {
            return Err(failure("refused"));
        }
        std::fs::create_dir_all(spool_dir).unwrap();
        let spool = spool_dir.join(format!("progressive-upload-{index}.mp4"));
        std::fs::write(&spool, TINY_PNG).unwrap();
        let aborted = Arc::new(AtomicBool::new(false));
        self.aborted.lock().unwrap().push(Arc::clone(&aborted));
        Ok(Arc::new(UploadSource {
            head: ProgressiveHead {
                content_type: "video/mp4".to_owned(),
                total_bytes: None,
                duration_cs: Some(4_200),
                width: Some(1_280),
                height: Some(720),
                crop: None,
            },
            spool,
            input,
            finish_gate: Arc::clone(&self.finish_gate),
            broken: Arc::clone(&self.broken),
            aborted,
        }))
    }

    async fn declared_duration(
        &self,
        _config: &MediaConfig,
        _file: &GrowingFile,
    ) -> MediaResult<Option<f64>> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        let _permit = self.probe_gate.acquire().await.unwrap();
        self.duration.ok_or_else(|| failure("unreadable"))
    }

    async fn title(&self, _config: &MediaConfig, _source: &MediaSource) -> Option<String> {
        self.titles.fetch_add(1, Ordering::SeqCst);
        None
    }
}

struct Scene {
    dir: TempDir,
    app: Router,
    db: Db,
    state: AppState,
    hub: Arc<RecordingHub>,
    client: OverlayClient,
    opener: Arc<UploadOpener>,
}

/// An upload whose first part is still being received.
struct HalfSent {
    id: String,
    sender: UnboundedSender<Vec<u8>>,
    part: JoinHandle<(StatusCode, Value)>,
}

impl Scene {
    async fn new(opener: UploadOpener) -> Self {
        let dir = TempDir::new().unwrap();
        let (_app, db, state, hub) = harness(&dir.path().join("media"), 4).await;
        std::fs::create_dir_all(dir.path().join("media")).unwrap();
        let opener = Arc::new(opener);
        let state = state.with_progressive_opener(opener.clone());
        let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
        Self {
            dir,
            app: crate::app::router(state.clone()),
            db,
            state,
            hub,
            client,
            opener,
        }
    }

    fn client_id(&self) -> uuid::Uuid {
        self.client.id.as_uuid()
    }

    fn description(&self) -> Value {
        json!({"filename": "clip.mp4", "size": file_bytes().len(), "title": "Holiday"})
    }

    fn play_once(&self) -> Value {
        json!({
            "filename": "clip.mp4",
            "size": file_bytes().len(),
            "playOnce": true,
            "message": "Hi",
        })
    }

    /// Opens an upload and sends its first half.
    async fn send_half(&self, description: Value) -> HalfSent {
        let id = open_upload(&self.app, TOKEN, description).await;
        let file = self.state.uploads.file(&id).expect("upload file");
        let (sender, part) = open_part(&self.app, &id, 0);
        sender.send(file_bytes()[..HALF].to_vec()).unwrap();
        wait_until("the first half never came", || {
            file.received() == HALF as u64
        })
        .await;
        HalfSent { id, sender, part }
    }

    /// Sends the other half and completes the upload.
    async fn send_rest(&self, half: HalfSent) -> (StatusCode, Value) {
        half.sender.send(file_bytes()[HALF..].to_vec()).unwrap();
        drop(half.sender);
        let (status, body) = half.part.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        send_json(&self.app, complete_request(TOKEN, &half.id)).await
    }

    /// Sends the other half, completes and waits for the ingestion.
    async fn finish(&self, half: HalfSent) -> IngestionEntry {
        let (status, body) = self.send_rest(half).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["ingestionId"].as_str().unwrap().to_owned();
        wait_finished(&self.state, self.client_id(), &id).await
    }

    async fn cancel(&self, half: &HalfSent) {
        let (status, _) = send_json(&self.app, cancel_request(TOKEN, &half.id)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    /// Media the server already knows, with the bytes of [`file_bytes`].
    async fn insert_known_file(&self) -> MediaAsset {
        insert_cached_upload(&self.db, &self.dir.path().join("media"), &file_hash()).await
    }

    /// Cards of the board, oldest first: their id and media.
    async fn cards(&self) -> Vec<(String, MediaAsset)> {
        self.media_of("SELECT id, media_asset_id FROM media_board_items ORDER BY rowid")
            .await
    }

    /// Playback jobs, oldest first: their id and media.
    async fn jobs(&self) -> Vec<(String, MediaAsset)> {
        self.media_of("SELECT id, media_asset_id FROM playback_jobs ORDER BY rowid")
            .await
    }

    async fn media_of(&self, query: &'static str) -> Vec<(String, MediaAsset)> {
        let rows = sqlx::query_as::<_, (String, String)>(query)
            .fetch_all(self.db.pool())
            .await
            .unwrap();
        let mut media = Vec::new();
        for (id, asset_id) in rows {
            let asset_id = MediaAssetId::parse(&asset_id).unwrap();
            media.push((id, self.asset(asset_id).await));
        }
        media
    }

    async fn asset(&self, id: MediaAssetId) -> MediaAsset {
        self.db.media_assets().get(id).await.unwrap().unwrap()
    }

    /// Waits for a card on the board; returns the newest.
    async fn wait_card(&self) -> (String, MediaAsset) {
        for _ in 0..1_000 {
            if let Some(card) = self.cards().await.pop() {
                return card;
            }
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
        panic!("no card was added");
    }

    async fn wait_job(&self) -> (String, MediaAsset) {
        for _ in 0..1_000 {
            if let Some(job) = self.jobs().await.pop() {
                return job;
            }
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
        panic!("nothing was played");
    }

    async fn wait_no_card(&self) {
        for _ in 0..1_000 {
            if self.cards().await.is_empty() {
                return;
            }
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
        panic!("the card was kept");
    }

    async fn wait_status(&self, id: MediaAssetId, status: MediaStatus) {
        for _ in 0..1_000 {
            if self.asset(id).await.status == status {
                return;
            }
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
        panic!("the media never became {status:?}");
    }

    /// Free places of the normalizing pipelines.
    fn free_pipelines(&self) -> usize {
        self.state
            .progressive
            .limits()
            .pipelines
            .available_permits()
    }

    fn changes(&self, change: BoardChange) -> Vec<String> {
        self.hub
            .guild_messages(&guild())
            .into_iter()
            .filter_map(|message| match message {
                ServerMessage::BoardChanged(payload) if payload.change == change => {
                    Some(payload.item_id)
                }
                _ => None,
            })
            .collect()
    }

    async fn wait_change(&self, change: BoardChange, items: &[String]) {
        wait_until("a board change is missing", || {
            self.changes(change) == items
        })
        .await;
    }

    async fn has_imported(&self, key: &str) -> bool {
        self.db
            .guild_upload_cache()
            .contains(&guild(), key)
            .await
            .unwrap()
    }
}

/// Time for the watcher to look at its upload several times.
async fn some_looks() {
    tokio::time::sleep(StdDuration::from_millis(800)).await;
}

/// Makes `duration` pass at once for everything that waits.
async fn pass(duration: StdDuration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
}

#[tokio::test]
async fn an_upload_plays_before_its_end() {
    let scene = Scene::new(UploadOpener::lasting(LONG)).await;
    let half = scene.send_half(scene.description()).await;

    let (card, asset) = scene.wait_card().await;

    assert!(!half.part.is_finished(), "the upload should still run");
    assert_eq!(asset.status, MediaStatus::Processing);
    assert_eq!(asset.source_hash, format!("upload:pending:{}", half.id));
    assert_eq!(asset.source_url, "upload:clip.mp4");
    assert!(scene.state.progressive.is_active(&asset.id).await);
    let item = scene
        .db
        .media_board()
        .get(MediaBoardItemId::parse(&card).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.title.as_deref(), Some("Holiday"));
    assert_eq!(item.message, None);
    scene.wait_change(BoardChange::Added, &[card]).await;
    // The ingestion is only reported once the upload is complete.
    assert!(scene.hub.client_messages(scene.client_id()).is_empty());
}

#[tokio::test]
async fn a_play_once_upload_plays_before_its_end() {
    let scene = Scene::new(UploadOpener::lasting(LONG)).await;
    let half = scene.send_half(scene.play_once()).await;

    let (_job, asset) = scene.wait_job().await;

    assert!(!half.part.is_finished(), "the upload should still run");
    assert_eq!(asset.status, MediaStatus::Processing);
    assert!(scene.cards().await.is_empty());
    assert!(scene.changes(BoardChange::Added).is_empty());
}

/// Before the rule passes nothing is opened: a slow upload never takes the
/// place of a link.
#[tokio::test]
async fn a_slow_upload_does_not_play_before_its_end() {
    let scene = Scene::new(UploadOpener::lasting(SHORT)).await;
    let free = scene.free_pipelines();
    let half = scene.send_half(scene.description()).await;

    some_looks().await;

    assert!(!half.part.is_finished());
    assert_eq!(scene.opener.probes(), 1);
    assert_eq!(scene.opener.opens(), 0);
    assert_eq!(scene.free_pipelines(), free);
    assert!(scene.cards().await.is_empty());
}

#[tokio::test]
async fn an_unreadable_file_takes_the_ordinary_path() {
    let scene = Scene::new(UploadOpener::new(None)).await;
    let half = scene.send_half(scene.description()).await;
    some_looks().await;

    let entry = scene.finish(half).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(scene.opener.opens(), 0, "no stream was expected");
    let (_card, asset) = scene.wait_card().await;
    assert_eq!(asset.source_hash, file_key());
    assert_eq!(asset.status, MediaStatus::Ready);
}

/// A file that states no duration still streams once it is complete.
#[tokio::test]
async fn a_file_without_duration_streams_once_complete() {
    let scene = Scene::new(UploadOpener::new(Some(None)).unfinished()).await;
    let half = scene.send_half(scene.description()).await;
    some_looks().await;
    assert_eq!(scene.opener.opens(), 0);

    let entry = scene.finish(half).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(scene.opener.opens(), 1);
    assert_eq!(scene.wait_card().await.1.status, MediaStatus::Processing);
}

#[tokio::test]
async fn only_videos_and_sounds_that_join_the_board_or_play_once_are_watched() {
    let scene = Scene::new(UploadOpener::lasting(LONG)).await;
    // A card of this client, that it may replace.
    attach_member(&scene.db, &scene.client).await;
    let photo = json!({"filename": "photo.png"});
    let (status, body) = upload_file(&scene.app, TOKEN, photo, TINY_PNG).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (item, _) = scene.wait_card().await;
    let size = file_bytes().len();
    for (description, watched) in [
        (json!({"filename": "photo.png", "size": size}), false),
        (json!({"filename": "loop.gif", "size": size}), false),
        (json!({"filename": "clip", "size": size}), false),
        (
            json!({"filename": "clip.mp4", "size": size, "replaceItemId": item}),
            false,
        ),
        (
            json!({"filename": "clip.mp4", "size": size, "purpose": "montage"}),
            false,
        ),
        (
            json!({"filename": "clip.mp4", "size": size, "forceRefresh": true}),
            false,
        ),
        (json!({"filename": "clip.mp4", "size": size}), true),
        (
            json!({"filename": "SONG.MP3", "size": size, "playOnce": true}),
            true,
        ),
    ] {
        let before = scene.opener.probes();
        let (status, body) = send_json(&scene.app, create_request(TOKEN, &description)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        if watched {
            wait_until("the upload was not watched", || {
                scene.opener.probes() > before
            })
            .await;
        } else {
            tokio::time::sleep(StdDuration::from_millis(50)).await;
        }
        assert_eq!(
            scene.opener.probes() - before,
            usize::from(watched),
            "{description}"
        );
        let id = body["uploadId"].as_str().unwrap();
        send_json(&scene.app, cancel_request(TOKEN, id)).await;
    }
}

/// The opening takes time: an upload that stopped meanwhile must wait.
#[tokio::test]
async fn the_rule_is_checked_again_after_the_opening() {
    let scene = Scene::new(UploadOpener::lasting(40.0).unopened()).await;
    let half = scene.send_half(scene.description()).await;
    wait_until("the stream was not opened", || scene.opener.opens() == 1).await;

    pass(StdDuration::from_secs(10)).await;
    scene.opener.open_gate.add_permits(8);
    some_looks().await;
    assert!(
        scene.cards().await.is_empty(),
        "the rule was not checked again"
    );

    let entry = scene.finish(half).await;
    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(scene.cards().await.len(), 1);
    assert_eq!(scene.opener.opens(), 1, "the open stream was not used");
}

/// A stream opened for an upload that then stops gives its place back.
#[tokio::test]
async fn an_upload_that_stops_before_the_play_frees_its_pipeline() {
    let scene = Scene::new(UploadOpener::lasting(40.0).unopened()).await;
    let free = scene.free_pipelines();
    let half = scene.send_half(scene.description()).await;
    wait_until("the stream was not opened", || scene.opener.opens() == 1).await;
    pass(StdDuration::from_secs(10)).await;
    scene.opener.open_gate.add_permits(8);
    wait_until("the stream did not open", || {
        scene.opener.aborted() == [false]
    })
    .await;
    some_looks().await;
    assert_eq!(scene.free_pipelines(), free - 1);

    pass(StdDuration::from_secs(60)).await;

    wait_until("the stream was kept", || scene.opener.aborted() == [true]).await;
    wait_until("the pipeline was kept", || scene.free_pipelines() == free).await;
    assert!(scene.cards().await.is_empty());
    // The upload itself goes on.
    let entry = scene.finish(half).await;
    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(scene.cards().await.len(), 1);
}

/// What arrives during the opening is not a silence.
#[tokio::test]
async fn bytes_received_during_the_opening_count() {
    let scene = Scene::new(UploadOpener::lasting(36.0).unopened()).await;
    let half = scene.send_half(scene.description()).await;
    let file = scene.state.uploads.file(&half.id).unwrap();
    wait_until("the stream was not opened", || scene.opener.opens() == 1).await;
    for step in 1..=4 {
        let sent = HALF + step * 200;
        half.sender
            .send(file_bytes()[sent - 200..sent].to_vec())
            .unwrap();
        wait_until("bytes are missing", || file.received() == sent as u64).await;
        pass(StdDuration::from_secs(3)).await;
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }

    scene.opener.open_gate.add_permits(8);

    scene.wait_card().await;
    assert!(!half.part.is_finished());
}

#[tokio::test]
async fn an_upload_cancelled_before_its_duration_is_known_leaves_nothing() {
    let mut opener = UploadOpener::lasting(LONG);
    opener.probe_gate = closed();
    let scene = Scene::new(opener).await;
    let half = scene.send_half(scene.description()).await;
    let file = scene.state.uploads.file(&half.id).unwrap();
    let directory = file.path().parent().unwrap().to_path_buf();
    wait_until("the file was not read", || scene.opener.probes() == 1).await;

    scene.cancel(&half).await;

    wait_until("the received file was kept", || !directory.exists()).await;
    assert_eq!(scene.opener.opens(), 0);
}

#[tokio::test]
async fn an_upload_cancelled_before_the_play_leaves_nothing() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unopened()).await;
    let free = scene.free_pipelines();
    let half = scene.send_half(scene.description()).await;
    wait_until("the stream was not opened", || scene.opener.opens() == 1).await;

    scene.cancel(&half).await;
    scene.opener.open_gate.add_permits(8);

    wait_until("the stream was kept", || scene.opener.aborted() == [true]).await;
    wait_until("the pipeline was kept", || scene.free_pipelines() == free).await;
    assert!(scene.cards().await.is_empty());
    assert!(scene.changes(BoardChange::Added).is_empty());
}

#[tokio::test]
async fn an_upload_cancelled_after_the_play_removes_its_card() {
    let scene = Scene::new(UploadOpener::lasting(LONG)).await;
    let free = scene.free_pipelines();
    let half = scene.send_half(scene.description()).await;
    let (card, asset) = scene.wait_card().await;

    scene.cancel(&half).await;

    scene.wait_no_card().await;
    scene.wait_status(asset.id, MediaStatus::Failed).await;
    scene.wait_change(BoardChange::Deleted, &[card]).await;
    wait_until("the pipeline was kept", || scene.free_pipelines() == free).await;
}

/// A lost connection would leave the overlays frozen: the play ends. The upload
/// itself is only slow, maybe: it may still come back.
#[tokio::test]
async fn a_stalled_upload_ends_its_play_but_not_its_upload() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unfinished()).await;
    let half = scene.send_half(scene.description()).await;
    let (card, asset) = scene.wait_card().await;
    some_looks().await;
    pass(StdDuration::from_secs(25)).await;
    some_looks().await;
    assert_eq!(
        scene.cards().await.len(),
        1,
        "a short silence is not a stall"
    );

    pass(StdDuration::from_secs(30)).await;

    scene.wait_no_card().await;
    scene.wait_status(asset.id, MediaStatus::Failed).await;
    let entry = scene.finish(half).await;
    assert!(entry.error.is_none(), "{:?}", entry.error);
    let (second, ready) = scene.wait_card().await;
    assert_ne!(second, card);
    assert_eq!(ready.status, MediaStatus::Ready);
    assert_eq!(ready.source_hash, file_key());

    // The play ended on purpose: its file, now here, is not converted again.
    scene.opener.broken.add_permits(1);
    some_looks().await;
    assert_eq!(scene.asset(asset.id).await.status, MediaStatus::Failed);
}

/// A connection that paused before the play may pause twice as long after it.
#[tokio::test]
async fn a_play_bears_the_silences_its_upload_had_before() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unopened()).await;
    let half = scene.send_half(scene.description()).await;
    let file = scene.state.uploads.file(&half.id).unwrap();
    wait_until("the stream was not opened", || scene.opener.opens() == 1).await;
    some_looks().await;
    pass(StdDuration::from_secs(20)).await;
    some_looks().await;
    let sent = HALF + 200;
    half.sender.send(file_bytes()[HALF..sent].to_vec()).unwrap();
    wait_until("bytes are missing", || file.received() == sent as u64).await;
    scene.opener.open_gate.add_permits(8);
    let (_card, asset) = scene.wait_card().await;
    some_looks().await;

    pass(StdDuration::from_secs(50)).await;
    some_looks().await;

    assert_eq!(
        scene.cards().await.len(),
        1,
        "a silence shorter than twice the one before the play is not a stall"
    );
    pass(StdDuration::from_secs(25)).await;
    scene.wait_no_card().await;
    scene.wait_status(asset.id, MediaStatus::Failed).await;
}

#[tokio::test]
async fn an_upload_never_looks_up_a_title() {
    let scene = Scene::new(UploadOpener::lasting(LONG)).await;
    let half = scene.send_half(scene.description()).await;
    let (_card, asset) = scene.wait_card().await;

    scene.finish(half).await;

    scene.wait_status(asset.id, MediaStatus::Ready).await;
    assert_eq!(scene.opener.titles.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn complete_reports_the_card_already_playing() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unfinished()).await;
    let half = scene.send_half(scene.description()).await;
    let (card, asset) = scene.wait_card().await;

    let entry = scene.finish(half).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(entry.item_id.as_deref(), Some(card.as_str()));
    assert_eq!(entry.created, Some(true));
    assert_eq!(scene.opener.opens(), 1);
    assert_eq!(scene.cards().await.len(), 1);
    assert_eq!(
        scene.changes(BoardChange::Added),
        std::slice::from_ref(&card)
    );
    // The media is now known by its content, by this guild too.
    assert_eq!(scene.asset(asset.id).await.source_hash, file_key());
    assert!(scene.has_imported(&file_key()).await);
    let messages = scene.hub.client_messages(scene.client_id());
    let [ServerMessage::MediaIngestion(report)] = messages.as_slice() else {
        panic!("one report was expected: {messages:?}");
    };
    assert!(report.ok);
    assert_eq!(report.item_id.as_deref(), Some(card.as_str()));

    scene.opener.finish_gate.add_permits(1);
    scene.wait_status(asset.id, MediaStatus::Ready).await;
    scene.wait_change(BoardChange::Updated, &[card]).await;
}

#[tokio::test]
async fn complete_reports_the_play_once_already_playing() {
    let scene = Scene::new(UploadOpener::lasting(LONG)).await;
    let half = scene.send_half(scene.play_once()).await;
    let (job, asset) = scene.wait_job().await;

    let entry = scene.finish(half).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(entry.job_id.as_deref(), Some(job.as_str()));
    assert_eq!(scene.jobs().await.len(), 1);
    assert!(scene.cards().await.is_empty());
    assert_eq!(scene.asset(asset.id).await.source_hash, file_key());
    assert!(scene.has_imported(&file_key()).await);
}

#[tokio::test]
async fn complete_during_the_opening_plays_once() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unopened().unfinished()).await;
    let half = scene.send_half(scene.description()).await;
    wait_until("the stream was not opened", || scene.opener.opens() == 1).await;

    let (status, body) = scene.send_rest(half).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    some_looks().await;
    assert!(scene.cards().await.is_empty());
    scene.opener.open_gate.add_permits(8);
    let id = body["ingestionId"].as_str().unwrap();
    let entry = wait_finished(&scene.state, scene.client_id(), id).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(scene.opener.opens(), 1, "the file was opened twice");
    let cards = scene.cards().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(entry.item_id.as_deref(), Some(cards[0].0.as_str()));
    assert_eq!(cards[0].1.source_hash, file_key());
}

/// A file too small or too slow for the rule plays at its end, without waiting
/// for the conversion.
#[tokio::test]
async fn a_small_upload_streams_from_its_complete_file() {
    let scene = Scene::new(UploadOpener::lasting(SHORT).unfinished()).await;
    let half = scene.send_half(scene.description()).await;

    let entry = scene.finish(half).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(entry.created, Some(true));
    assert_eq!(scene.opener.opens(), 1);
    let (card, asset) = scene.wait_card().await;
    assert_eq!(asset.source_hash, file_key());
    assert_eq!(asset.status, MediaStatus::Processing);
    assert_eq!(scene.changes(BoardChange::Added), [card]);
    assert!(scene.has_imported(&file_key()).await);

    scene.opener.finish_gate.add_permits(1);
    scene.wait_status(asset.id, MediaStatus::Ready).await;
}

#[tokio::test]
async fn an_upload_whose_stream_is_refused_takes_the_ordinary_path() {
    let mut opener = UploadOpener::lasting(LONG);
    opener.fail_open = true;
    let scene = Scene::new(opener).await;
    let half = scene.send_half(scene.description()).await;
    wait_until("the stream was not tried", || scene.opener.opens() == 1).await;
    some_looks().await;

    let entry = scene.finish(half).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(scene.opener.opens(), 1, "a refused stream was tried again");
    let (_card, asset) = scene.wait_card().await;
    assert_eq!(asset.source_hash, file_key());
    assert_eq!(asset.status, MediaStatus::Ready);
}

/// The pipeline may fail while the upload is fine: the file is not lost.
#[tokio::test]
async fn a_broken_stream_does_not_lose_the_upload() {
    let scene = Scene::new(UploadOpener::lasting(LONG)).await;
    let half = scene.send_half(scene.description()).await;
    let (card, asset) = scene.wait_card().await;
    scene.opener.broken.add_permits(1);
    scene.wait_no_card().await;

    let entry = scene.finish(half).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    let (second, ready) = scene.wait_card().await;
    assert_ne!(second, card);
    assert_eq!(entry.item_id.as_deref(), Some(second.as_str()));
    assert_ne!(ready.id, asset.id);
    assert_eq!(ready.source_hash, file_key());
    assert_eq!(ready.status, MediaStatus::Ready);
}

/// The conversion may also fail once the whole file is here: the file is then
/// converted the ordinary way, under the same card.
#[tokio::test]
async fn a_stream_broken_after_complete_converts_the_file_again() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unfinished()).await;
    let half = scene.send_half(scene.description()).await;
    let (card, streamed) = scene.wait_card().await;
    let entry = scene.finish(half).await;
    assert_eq!(entry.item_id.as_deref(), Some(card.as_str()));

    scene.opener.broken.add_permits(1);

    scene.wait_status(streamed.id, MediaStatus::Ready).await;
    let cards = scene.cards().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, card);
    assert_eq!(cards[0].1.source_hash, file_key());
    assert!(scene.changes(BoardChange::Deleted).is_empty());
}

/// A media of the same file that can no longer be used (failed, or expired and
/// not purged yet) gives its key: the file is not converted twice.
#[tokio::test]
async fn a_dead_media_of_the_same_file_gives_its_key_to_the_stream() {
    for dead in [
        "UPDATE media_assets SET status = 'FAILED' WHERE id = ?",
        "UPDATE media_assets SET expires_at = 0 WHERE id = ?",
    ] {
        let scene = Scene::new(UploadOpener::lasting(LONG)).await;
        let known = scene.insert_known_file().await;
        sqlx::query(dead)
            .bind(known.id.to_canonical())
            .execute(scene.db.pool())
            .await
            .unwrap();
        let half = scene.send_half(scene.description()).await;
        let (card, streamed) = scene.wait_card().await;

        let entry = scene.finish(half).await;

        assert!(entry.error.is_none(), "{dead}: {:?}", entry.error);
        assert_eq!(entry.item_id.as_deref(), Some(card.as_str()), "{dead}");
        assert_eq!(scene.opener.opens(), 1, "{dead}: converted twice");
        let cards = scene.cards().await;
        assert_eq!(cards.len(), 1, "{dead}");
        assert_eq!(cards[0].1.id, streamed.id, "{dead}");
        assert_eq!(cards[0].1.source_hash, file_key(), "{dead}");
    }
}

/// A card that could not be added is not played: `complete` says why.
#[tokio::test]
async fn an_upload_refused_by_the_board_frees_its_stream() {
    let scene = Scene::new(UploadOpener::lasting(LONG)).await;
    let free = scene.free_pipelines();
    sqlx::query(
        "CREATE TRIGGER no_cards BEFORE INSERT ON media_board_items \
         BEGIN SELECT RAISE(ABORT, 'closed'); END",
    )
    .execute(scene.db.pool())
    .await
    .unwrap();
    let half = scene.send_half(scene.description()).await;

    wait_until("the stream was kept", || scene.opener.aborted() == [true]).await;
    wait_until("the pipeline was kept", || scene.free_pipelines() == free).await;
    let entry = scene.finish(half).await;

    assert!(entry.error.is_some(), "the refusal was not reported");
    assert!(scene.cards().await.is_empty());
}

/// The same file sent before: the board keeps one media for both.
#[tokio::test]
async fn a_known_file_moves_its_card_to_the_known_media() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unfinished()).await;
    let known = scene.insert_known_file().await;
    let half = scene.send_half(scene.description()).await;
    let (card, streamed) = scene.wait_card().await;
    let pending = format!("upload:pending:{}", half.id);

    let entry = scene.finish(half).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(entry.item_id.as_deref(), Some(card.as_str()));
    assert_eq!(entry.created, Some(true));
    let cards = scene.cards().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, card);
    assert_eq!(cards[0].1.id, known.id);
    assert_eq!(
        scene.changes(BoardChange::Updated),
        std::slice::from_ref(&card)
    );
    assert!(scene.has_imported(&file_key()).await);
    // What already plays is not touched.
    assert_eq!(scene.asset(streamed.id).await.source_hash, pending);
    assert!(scene.state.progressive.is_active(&streamed.id).await);
    assert_eq!(scene.opener.opens(), 1);

    scene.opener.finish_gate.add_permits(1);
    scene.wait_status(streamed.id, MediaStatus::Ready).await;
    assert_eq!(scene.cards().await[0].1.id, known.id);
}

#[tokio::test]
async fn a_file_already_on_the_board_gives_its_card_back() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unfinished()).await;
    let known = scene.insert_known_file().await;
    insert_board_item_for(&scene.db, &guild(), known.id).await;
    let (older, _) = scene.wait_card().await;
    let half = scene.send_half(scene.description()).await;
    wait_until("the upload was not played", || {
        scene.changes(BoardChange::Added).len() == 1
    })
    .await;
    let added = scene.changes(BoardChange::Added);

    let entry = scene.finish(half).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(entry.item_id.as_deref(), Some(older.as_str()));
    assert_eq!(entry.created, Some(false));
    let cards = scene.cards().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, older);
    assert_eq!(scene.changes(BoardChange::Deleted), added);
}

#[tokio::test]
async fn a_known_play_once_goes_on() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unfinished()).await;
    scene.insert_known_file().await;
    let half = scene.send_half(scene.play_once()).await;
    let (job, streamed) = scene.wait_job().await;

    let entry = scene.finish(half).await;

    assert_eq!(entry.job_id.as_deref(), Some(job.as_str()));
    assert_eq!(scene.jobs().await.len(), 1);
    assert!(scene.state.progressive.is_active(&streamed.id).await);
    assert!(scene.has_imported(&file_key()).await);
    assert_eq!(scene.opener.opens(), 1);
}

/// A card whose media cannot be moved keeps the one that plays.
#[tokio::test]
async fn a_card_that_cannot_move_keeps_the_media_it_plays() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unfinished()).await;
    let known = scene.insert_known_file().await;
    let half = scene.send_half(scene.description()).await;
    let (card, streamed) = scene.wait_card().await;
    // An image cannot take the place of a video.
    sqlx::query("UPDATE media_assets SET kind = 'IMAGE' WHERE id = ?")
        .bind(known.id.to_canonical())
        .execute(scene.db.pool())
        .await
        .unwrap();

    let entry = scene.finish(half).await;

    assert!(entry.error.is_none(), "{:?}", entry.error);
    assert_eq!(entry.item_id.as_deref(), Some(card.as_str()));
    assert_eq!(entry.created, Some(true));
    let cards = scene.cards().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].1.id, streamed.id);
    assert!(scene.changes(BoardChange::Updated).is_empty());
}

/// The same file sent twice at once: the second one joins the first.
#[tokio::test]
async fn the_same_file_sent_twice_at_once_has_one_card() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unfinished()).await;
    let first = scene.send_half(scene.description()).await;
    let (card, streamed) = scene.wait_card().await;
    let second = scene.send_half(scene.description()).await;
    wait_until("the second file was not played", || {
        scene.changes(BoardChange::Added).len() == 2
    })
    .await;

    let first = scene.finish(first).await;
    let second = scene.finish(second).await;

    assert_eq!(first.item_id.as_deref(), Some(card.as_str()));
    assert_eq!(first.created, Some(true));
    assert_eq!(second.item_id.as_deref(), Some(card.as_str()));
    assert_eq!(second.created, Some(false));
    assert_eq!(scene.opener.opens(), 2);
    scene.opener.finish_gate.add_permits(8);
    scene.wait_status(streamed.id, MediaStatus::Ready).await;
    let cards = scene.cards().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].1.id, streamed.id);
}

/// The known media is itself a stream that fails later: the moved card goes
/// with it.
#[tokio::test]
async fn a_card_moved_to_a_stream_waits_for_its_end() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unfinished()).await;
    let first = scene.send_half(scene.play_once()).await;
    let (_job, streamed) = scene.wait_job().await;
    let second = scene.send_half(scene.description()).await;
    let (card, _) = scene.wait_card().await;
    scene.finish(first).await;

    let second = scene.finish(second).await;

    assert_eq!(second.item_id.as_deref(), Some(card.as_str()));
    assert_eq!(second.created, Some(true));
    assert_eq!(scene.cards().await[0].1.id, streamed.id);
    let waiters = scene.state.progressive.waiters(&streamed.id).await;
    assert!(
        waiters
            .iter()
            .any(|(_, item)| item.is_some_and(|item| item.id.to_canonical() == card)),
        "the moved card does not wait for its media"
    );
    scene.opener.finish_gate.add_permits(8);
    scene.wait_status(streamed.id, MediaStatus::Ready).await;
}

/// A complete file that another upload already streams joins it.
#[tokio::test]
async fn a_small_upload_joins_the_stream_of_the_same_file() {
    let scene = Scene::new(UploadOpener::lasting(SHORT).unfinished()).await;
    let first = scene.send_half(scene.description()).await;
    let first = scene.finish(first).await;
    let second = scene.send_half(scene.description()).await;
    let second = scene.finish(second).await;

    assert_eq!(first.created, Some(true));
    assert_eq!(second.created, Some(false));
    assert_eq!(first.item_id, second.item_id);
    assert_eq!(scene.opener.opens(), 1);
    scene.opener.finish_gate.add_permits(1);
    let (_card, asset) = scene.wait_card().await;
    scene.wait_status(asset.id, MediaStatus::Ready).await;
}

/// The client has too many ingestions running: the play it started must not
/// stay without its file.
#[tokio::test]
async fn a_refused_complete_ends_the_stream() {
    let scene = Scene::new(UploadOpener::lasting(LONG)).await;
    let half = scene.send_half(scene.description()).await;
    let (_card, asset) = scene.wait_card().await;
    for _ in 0..MAX_PROCESSING_PER_CLIENT {
        scene
            .state
            .ingestions
            .start(
                guild(),
                scene.client_id(),
                IngestionSource::link("https://example.test/a.mp4"),
                scene.state.clock.now(),
            )
            .expect("room for an ingestion");
    }

    let (status, body) = scene.send_rest(half).await;

    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    scene.wait_no_card().await;
    scene.wait_status(asset.id, MediaStatus::Failed).await;
}

/// The received file goes with the last thing that reads it.
#[tokio::test]
async fn the_received_file_goes_with_its_stream() {
    let scene = Scene::new(UploadOpener::lasting(LONG).unfinished()).await;
    let half = scene.send_half(scene.description()).await;
    let path = scene
        .state
        .uploads
        .file(&half.id)
        .unwrap()
        .path()
        .to_path_buf();
    let (_card, asset) = scene.wait_card().await;

    scene.finish(half).await;
    some_looks().await;
    assert!(path.exists(), "the stream still reads its file");

    scene.state.progressive.close(&asset.id).await;
    scene.opener.finish_gate.add_permits(1);
    wait_until("the received file was kept", || !path.exists()).await;
}

/// The parts of an upload that plays are received like any other.
#[tokio::test]
async fn an_upload_in_several_parts_plays_from_the_first() {
    let scene = Scene::new(UploadOpener::lasting(LONG)).await;
    let id = open_upload(&scene.app, TOKEN, scene.description()).await;
    let bytes = file_bytes();
    let first = Body::from(bytes[..HALF].to_vec());
    let (status, _) = send_json(&scene.app, part_request(TOKEN, &id, 0, first)).await;
    assert_eq!(status, StatusCode::OK);
    let (card, _) = scene.wait_card().await;

    let rest = Body::from(bytes[HALF..].to_vec());
    let (status, _) = send_json(&scene.app, part_request(TOKEN, &id, HALF, rest)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = send_json(&scene.app, complete_request(TOKEN, &id)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion = body["ingestionId"].as_str().unwrap();
    let entry = wait_finished(&scene.state, scene.client_id(), ingestion).await;
    assert_eq!(entry.item_id.as_deref(), Some(card.as_str()));
}
