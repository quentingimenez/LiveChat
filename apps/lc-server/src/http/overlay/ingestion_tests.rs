//! In-process tests for the asynchronous board ingestion contract and for
//! `board.changed` broadcasts.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use lc_db::{Db, DbConfig};
use lc_domain::rights::{Action, RightsRole, RightsTable, Surface};
use lc_domain::{
    FixedClock, GuildId, GuildMember, GuildMemberId, GuildRole, MediaAsset, MediaAssetId,
    MediaBoardItem, MediaBoardItemId, MediaKind, MediaStatus, OverlayClient, OverlayClientId,
    OverlaySessionMode,
};
use lc_media::config::MediaConfig;
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::progressive_head::ProgressiveHead;
use lc_media::resolve::ResolvedMedia;
use lc_media::source::MediaSource;
use lc_protocol::{BoardChange, ServerMessage};
use serde_json::{json, Value};
use tempfile::TempDir;
use time::{Duration, UtcDateTime};
use tokio::sync::Semaphore;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::app::AppState;
use crate::config::Config;
use crate::http::admin::hub::AdminHub;
use crate::ingestions::{IngestionEntry, IngestionSource, IngestionStatus};
use crate::media::progressive::{ProgressiveLimits, ProgressiveOpener, ProgressiveSource};
use crate::shutdown::Shutdown;

use super::auth;

const TOKEN: &str = "5555555555555555555555555555555555555555555555555555555555555555";
const OTHER_TOKEN: &str = "6666666666666666666666666666666666666666666666666666666666666666";
const GUEST_TOKEN: &str = "7777777777777777777777777777777777777777777777777777777777777777";
const GUILD: &str = "123456789012345678";
const OTHER_GUILD: &str = "223456789012345678";

fn fixed_now() -> UtcDateTime {
    time::macros::utc_datetime!(2026-11-10 12:00:00)
}

fn guild() -> GuildId {
    GuildId::parse(GUILD).unwrap()
}

fn other_guild() -> GuildId {
    GuildId::parse(OTHER_GUILD).unwrap()
}

fn test_config(media_dir: &Path) -> Config {
    let pairs = vec![
        ("API_URL".to_owned(), "http://127.0.0.1:8099".to_owned()),
        (
            "MEDIA_URL_SECRET".to_owned(),
            "secret-test-ingestions".to_owned(),
        ),
        (
            "MEDIA_STORAGE_DIR".to_owned(),
            media_dir.to_string_lossy().into_owned(),
        ),
        ("MEDIA_BOARD_MAX_TOTAL_MB".to_owned(), "64".to_owned()),
    ];
    Config::from_pairs(pairs).unwrap()
}

#[derive(Debug, Default)]
struct RecordingHub {
    broadcasts: Mutex<Vec<(GuildId, ServerMessage)>>,
    sent: Mutex<Vec<(Uuid, ServerMessage)>>,
}

impl RecordingHub {
    fn messages(&self, guild_id: &GuildId) -> Vec<ServerMessage> {
        self.broadcasts
            .lock()
            .unwrap()
            .iter()
            .filter(|(target, _)| target == guild_id)
            .map(|(_, message)| message.clone())
            .collect()
    }

    fn client_messages(&self, client_id: &Uuid) -> Vec<ServerMessage> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(target, _)| target == client_id)
            .map(|(_, message)| message.clone())
            .collect()
    }
}

#[async_trait::async_trait]
impl AdminHub for RecordingHub {
    fn connected_count(&self) -> usize {
        0
    }

    fn connected_for_guild(&self, _guild_id: &GuildId) -> usize {
        0
    }

    fn is_connected(&self, _client_id: &Uuid) -> bool {
        false
    }

    fn close_client(&self, _client_id: &Uuid, _code: u16) -> bool {
        false
    }

    fn close_client_with_reason(&self, _client_id: &Uuid, _code: u16, _reason: &str) -> bool {
        false
    }

    fn send_to_client(&self, client_id: &Uuid, message: ServerMessage) -> bool {
        self.sent.lock().unwrap().push((*client_id, message));
        true
    }

    fn broadcast_to_guild(&self, guild_id: &GuildId, message: ServerMessage) -> usize {
        self.broadcasts
            .lock()
            .unwrap()
            .push((guild_id.clone(), message));
        1
    }

    async fn broadcast_stop(&self, _guild_id: &GuildId) -> usize {
        0
    }

    async fn broadcast_settings(&self, _guild_id: &GuildId) -> usize {
        0
    }
}

struct Harness {
    app: Router,
    state: AppState,
    db: Db,
    hub: Arc<RecordingHub>,
    clock: Arc<FixedClock>,
    _media: TempDir,
}

impl Harness {
    async fn new() -> Self {
        Self::build(None, None).await
    }

    /// Harness with a network-free progressive stream opener installed.
    async fn with_progressive_opener(opener: Arc<dyn ProgressiveOpener>) -> Self {
        Self::build(Some(opener), None).await
    }

    /// Harness with an opener and explicit pipeline limits installed.
    async fn with_progressive_opener_and_limits(
        opener: Arc<dyn ProgressiveOpener>,
        limits: ProgressiveLimits,
    ) -> Self {
        Self::build(Some(opener), Some(limits)).await
    }

    async fn build(
        opener: Option<Arc<dyn ProgressiveOpener>>,
        limits: Option<ProgressiveLimits>,
    ) -> Self {
        let media = TempDir::new().unwrap();
        let media_dir = media.path().join("media");
        std::fs::create_dir_all(&media_dir).unwrap();
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        let clock = Arc::new(FixedClock::new(fixed_now()));
        let hub = Arc::new(RecordingHub::default());
        let mut state = AppState::new(
            Arc::new(test_config(&media_dir)),
            Some(db.clone()),
            Shutdown::detached(),
        )
        .with_clock(clock.clone())
        .with_admin_hub(hub.clone());
        if let Some(opener) = opener {
            state = match limits {
                Some(limits) => state.with_progressive_opener_and_limits(opener, limits),
                None => state.with_progressive_opener(opener),
            };
        }
        let app = crate::app::router(state.clone());
        Self {
            app,
            state,
            db,
            hub,
            clock,
            _media: media,
        }
    }

    async fn insert_client(
        &self,
        mode: OverlaySessionMode,
        token: &str,
        guild_id: &GuildId,
    ) -> OverlayClient {
        let client = OverlayClient {
            id: OverlayClientId::new_v4(),
            guild_id: guild_id.clone(),
            label: "ingestion-test".to_owned(),
            token_hash: auth::hash_token(token),
            session_mode: mode,
            default_author_name: Some("Alice".to_owned()),
            default_author_image: None,
            created_by_discord_user_id: None,
            device_hash: None,
            last_seen_at: None,
            created_at: fixed_now(),
            revoked_at: None,
        };
        self.db.overlay_clients().create(&client).await.unwrap();
        client
    }

    async fn insert_asset(&self, media_dir: &Path) -> MediaAsset {
        let path = media_dir.join("board-item.mp4");
        tokio::fs::write(&path, b"media-body").await.unwrap();
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: "hash-board-item".to_owned(),
            source_url: "https://example.test/board-item.mp4".to_owned(),
            source_title: None,
            kind: MediaKind::Video,
            mime: "video/mp4".to_owned(),
            duration_sec: Some(10),
            duration_cs: Some(1000),
            width: None,
            height: None,
            is_vertical: false,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: 10,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: fixed_now(),
            expires_at: fixed_now() + Duration::days(1),
            created_at: fixed_now(),
        };
        self.db.media_assets().insert(&asset).await.unwrap();
        asset
    }

    async fn insert_item(&self, asset: &MediaAsset) -> MediaBoardItem {
        let item = MediaBoardItem {
            id: MediaBoardItemId::new_v4(),
            guild_id: guild(),
            media_asset_id: asset.id,
            title: Some("initial".to_owned()),
            message: None,
            created_by_discord_user_id: Some("4242".to_owned()),
            created_by_name: Some("Alice".to_owned()),
            created_at: fixed_now(),
            artwork_asset_id: None,
            artwork_on_overlay: false,
            display_duration_sec: None,
            display_scale_percent: None,
            start_offset_cs: None,
        };
        self.db.media_board().create(&item).await.unwrap();
        item
    }

    /// Attaches a guild member to an overlay client: its profile becomes the
    /// author of what the client triggers.
    async fn attach_member(&self, client: &OverlayClient, display_name: &str) -> GuildMember {
        let member = GuildMember {
            id: GuildMemberId::new_v4(),
            guild_id: guild(),
            display_name: display_name.to_owned(),
            avatar: Some("https://example.test/lea.png".to_owned()),
            role: GuildRole::Member,
            created_at: fixed_now(),
            removed_at: None,
            discord_user_id: None,
            profile_custom: false,
            discord_synced_at: None,
        };
        self.db.guild_members().create(&member).await.unwrap();
        self.db
            .overlay_clients()
            .set_member(client.id, member.id)
            .await
            .unwrap();
        member
    }

    /// Puts a ready image in the media cache for `url`, so an ingestion of
    /// that link reuses it without any download (an IP literal also skips the
    /// DNS lookup). Returns the asset id.
    async fn insert_cached_image(&self, url: &str) -> MediaAssetId {
        let path = self._media.path().join("cached.png");
        tokio::fs::write(&path, b"png-body").await.unwrap();
        let canonical = lc_media::source::canonicalize_source_url(url);
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: lc_media::source::source_hash(&canonical),
            source_url: url.to_owned(),
            source_title: None,
            kind: MediaKind::Image,
            mime: "image/png".to_owned(),
            duration_sec: None,
            duration_cs: None,
            width: Some(10),
            height: Some(10),
            is_vertical: false,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: 8,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: fixed_now(),
            expires_at: fixed_now() + Duration::days(1),
            created_at: fixed_now(),
        };
        self.db.media_assets().insert(&asset).await.unwrap();
        asset.id
    }

    /// Same as [`Self::insert_cached_image`] for a video: its own length makes
    /// the difference for a play-once display time.
    async fn insert_cached_video(&self, url: &str) -> MediaAssetId {
        let path = self._media.path().join("cached.mp4");
        tokio::fs::write(&path, b"mp4-body").await.unwrap();
        let canonical = lc_media::source::canonicalize_source_url(url);
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: lc_media::source::source_hash(&canonical),
            source_url: url.to_owned(),
            source_title: None,
            kind: MediaKind::Video,
            mime: "video/mp4".to_owned(),
            duration_sec: Some(20),
            duration_cs: Some(2000),
            width: Some(640),
            height: Some(360),
            is_vertical: false,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: 8,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: fixed_now(),
            expires_at: fixed_now() + Duration::days(1),
            created_at: fixed_now(),
        };
        self.db.media_assets().insert(&asset).await.unwrap();
        asset.id
    }
}

/// Valid 1×1 PNG (68 bytes): the normalization copies it without ffmpeg, so a
/// stream can really finish in these tests.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04, 0x00, 0x00, 0x00, 0xB5, 0x1C, 0x0C,
    0x02, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x64, 0xF8, 0x0F, 0x00,
    0x01, 0x05, 0x01, 0x01, 0x27, 0x18, 0xE3, 0x66, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44,
    0xAE, 0x42, 0x60, 0x82,
];

/// What the fake stream opener must do, and how many times it was called.
struct ProgressivePlan {
    opens: AtomicUsize,
    finish_error: Option<String>,
    fail_open: bool,
    /// Porte tenue par `finish()` : permet au test d'ordonner la fin du flux.
    finish_gate: Option<Arc<Semaphore>>,
    /// Vrai dès que la tâche de fin a appelé `finish()`.
    finish_started: AtomicBool,
    aborted: Mutex<Vec<Arc<AtomicBool>>>,
}

impl ProgressivePlan {
    fn success() -> Self {
        Self {
            opens: AtomicUsize::new(0),
            finish_error: None,
            fail_open: false,
            finish_gate: None,
            finish_started: AtomicBool::new(false),
            aborted: Mutex::new(Vec::new()),
        }
    }

    fn failing_finish(message: &str) -> Self {
        Self {
            finish_error: Some(message.to_owned()),
            ..Self::success()
        }
    }

    fn failing_open() -> Self {
        Self {
            fail_open: true,
            ..Self::success()
        }
    }

    fn with_finish_gate(mut self, gate: Arc<Semaphore>) -> Self {
        self.finish_gate = Some(gate);
        self
    }

    fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    fn finish_started(&self) -> bool {
        self.finish_started.load(Ordering::SeqCst)
    }

    fn aborted_flags(&self) -> Vec<Arc<AtomicBool>> {
        self.aborted.lock().unwrap().clone()
    }
}

struct TestProgressiveSource {
    head: ProgressiveHead,
    spool: PathBuf,
    plan: Arc<ProgressivePlan>,
    aborted: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl ProgressiveSource for TestProgressiveSource {
    fn head(&self) -> &ProgressiveHead {
        &self.head
    }

    fn spool_path(&self) -> &std::path::Path {
        &self.spool
    }

    fn received_bytes(&self) -> u64 {
        u64::try_from(TINY_PNG.len()).unwrap()
    }

    fn is_finished(&self) -> bool {
        true
    }

    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(TINY_PNG.len());
        let end = start.saturating_add(max).min(TINY_PNG.len());
        Ok(TINY_PNG[start..end].to_vec())
    }

    async fn finish(&self) -> MediaResult<u64> {
        self.plan.finish_started.store(true, Ordering::SeqCst);
        // La porte n'est ouverte que par le test : elle fige la fin du flux
        // jusqu'à ce que l'ordre voulu soit établi.
        let _permit = match &self.plan.finish_gate {
            Some(gate) => Some(gate.acquire().await.map_err(|error| {
                MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("porte de fin fermée : {error}"),
                )
            })?),
            None => None,
        };
        match &self.plan.finish_error {
            Some(message) => Err(MediaError::new(
                MediaErrorCode::DownloadFailed,
                message.clone(),
            )),
            None => Ok(u64::try_from(TINY_PNG.len()).unwrap()),
        }
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        let _removed = std::fs::remove_file(&self.spool);
    }
}

struct TestProgressiveOpener {
    plan: Arc<ProgressivePlan>,
}

#[async_trait::async_trait]
impl ProgressiveOpener for TestProgressiveOpener {
    async fn open(
        &self,
        _config: &MediaConfig,
        _source: &MediaSource,
        _resolved: Option<&ResolvedMedia>,
        spool_dir: &Path,
    ) -> MediaResult<Arc<dyn ProgressiveSource>> {
        let index = self.plan.opens.fetch_add(1, Ordering::SeqCst);
        if self.plan.fail_open {
            return Err(MediaError::new(
                MediaErrorCode::UnsupportedSource,
                "flux progressif refusé (test)",
            ));
        }
        tokio::fs::create_dir_all(spool_dir)
            .await
            .map_err(|error| {
                MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("dossier spool : {error}"),
                )
            })?;
        let spool = spool_dir.join(format!("progressive-ingestion-{index}.mp4"));
        tokio::fs::write(&spool, TINY_PNG).await.map_err(|error| {
            MediaError::new(
                MediaErrorCode::DownloadFailed,
                format!("écriture spool : {error}"),
            )
        })?;
        let aborted = Arc::new(AtomicBool::new(false));
        self.plan.aborted.lock().unwrap().push(Arc::clone(&aborted));
        Ok(Arc::new(TestProgressiveSource {
            head: ProgressiveHead {
                content_type: "video/mp4".to_owned(),
                total_bytes: Some(u64::try_from(TINY_PNG.len()).unwrap()),
                duration_cs: Some(4_200),
                width: Some(1_280),
                height: Some(720),
            },
            spool,
            plan: Arc::clone(&self.plan),
            aborted,
        }))
    }
}

fn request(method: Method, uri: &str, token: Option<&str>, body: Option<&Value>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            builder
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap()
        }
        None => builder.body(Body::empty()).unwrap(),
    }
}

async fn send_json(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, body)
}

/// Waits (bounded) for `count` guild broadcasts.
async fn wait_broadcasts(hub: &RecordingHub, count: usize) -> Vec<ServerMessage> {
    wait_guild_broadcasts(hub, &guild(), count).await
}

/// Same wait, for a guild other than the default one.
async fn wait_guild_broadcasts(
    hub: &RecordingHub,
    guild_id: &GuildId,
    count: usize,
) -> Vec<ServerMessage> {
    let deadline = Instant::now() + StdDuration::from_secs(5);
    loop {
        let messages = hub.messages(guild_id);
        if messages.len() >= count {
            return messages;
        }
        assert!(
            Instant::now() < deadline,
            "diffusion `board.changed` non reçue dans le délai"
        );
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn get_ingestions_only_lists_the_authenticated_client_entries() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let other = harness
        .insert_client(OverlaySessionMode::Normal, OTHER_TOKEN, &guild())
        .await;
    let guest = harness
        .insert_client(OverlaySessionMode::InviteReadOnly, GUEST_TOKEN, &guild())
        .await;

    let own_id = harness
        .state
        .ingestions
        .start(
            guild(),
            client.id.as_uuid(),
            IngestionSource::link("https://example.invalid/own.mp4"),
            fixed_now(),
        )
        .unwrap();
    harness
        .state
        .ingestions
        .start(
            guild(),
            other.id.as_uuid(),
            IngestionSource::link("https://example.invalid/other.mp4"),
            fixed_now(),
        )
        .unwrap();

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::GET,
            "/overlay/media-board/ingestions",
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "items": [{
                "ingestionId": own_id,
                "status": "processing",
            }],
        })
    );

    // Guest sessions may read their own (empty) list.
    let (status, body) = send_json(
        &harness.app,
        request(
            Method::GET,
            "/overlay/media-board/ingestions",
            Some(GUEST_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "items": [] }));

    // Sanity: the other client's entry does exist and is not exposed to `TOKEN`.
    assert_eq!(
        harness
            .state
            .ingestions
            .list_for_client(other.id.as_uuid(), fixed_now())
            .len(),
        1
    );
    assert_ne!(client.id, guest.id);
}

#[tokio::test]
async fn processing_limit_answers_429() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    for _ in 0..crate::ingestions::MAX_PROCESSING_PER_CLIENT {
        harness
            .state
            .ingestions
            .start(
                guild(),
                client.id.as_uuid(),
                IngestionSource::link("https://example.invalid/media.mp4"),
                fixed_now(),
            )
            .unwrap();
    }

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({ "url": "https://example.test/media.mp4" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body,
        json!({
            "error": "too_many_ingestions",
            "message": "Trop d'ingestions simultanées. Réessayez dans un instant.",
        })
    );
}

#[tokio::test]
async fn finished_ingestions_are_purged_after_one_hour() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let ingestion_id = harness
        .state
        .ingestions
        .start(
            guild(),
            client.id.as_uuid(),
            IngestionSource::link("https://example.invalid/media.mp4"),
            fixed_now(),
        )
        .unwrap();
    harness.state.ingestions.complete_success(
        &ingestion_id,
        true,
        "item-1".to_owned(),
        fixed_now(),
    );

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::GET,
            "/overlay/media-board/ingestions",
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["items"][0]["status"], "ready");
    assert_eq!(body["items"][0]["created"], true);
    assert_eq!(body["items"][0]["itemId"], "item-1");

    harness.clock.advance(Duration::minutes(61));
    let (status, body) = send_json(
        &harness.app,
        request(
            Method::GET,
            "/overlay/media-board/ingestions",
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "items": [] }));
}

/// Waits (bounded) for the detached task to finish an ingestion of the client.
async fn wait_ingestion(state: &AppState, client_id: Uuid, ingestion_id: &str) -> IngestionEntry {
    let deadline = Instant::now() + StdDuration::from_secs(30);
    loop {
        if let Some(entry) = state
            .ingestions
            .get(client_id, ingestion_id, state.clock.now())
        {
            if entry.status != IngestionStatus::Processing {
                return entry;
            }
        }
        assert!(
            Instant::now() < deadline,
            "ingestion {ingestion_id} non terminée dans le délai"
        );
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
}

/// Adds a link to the board and returns its ingestion id (`202` expected).
async fn add_board_link(harness: &Harness, token: &str, url: &str) -> String {
    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(token),
            Some(&json!({ "url": url })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["ingestionId"].as_str().unwrap().to_owned()
}

/// Bounded wait for the stream task to have called `finish()`; at that point
/// the ingestion has registered its board item.
async fn wait_finish_started(plan: &ProgressivePlan) {
    let deadline = Instant::now() + StdDuration::from_secs(10);
    while !plan.finish_started() {
        assert!(
            Instant::now() < deadline,
            "la fin du flux progressif ne démarre pas"
        );
        tokio::time::sleep(StdDuration::from_millis(5)).await;
    }
}

/// Bounded wait for a progressive stream to leave the registry (abandon).
async fn wait_stream_inactive(harness: &Harness, asset_id: &MediaAssetId) {
    let deadline = Instant::now() + StdDuration::from_secs(10);
    while harness.state.progressive.is_active(asset_id).await {
        assert!(
            Instant::now() < deadline,
            "le flux progressif abandonné reste dans le registre"
        );
        tokio::time::sleep(StdDuration::from_millis(5)).await;
    }
}

/// The progressive asset row of a link, once `start` has written it.
async fn asset_of_url(harness: &Harness, url: &str) -> MediaAsset {
    let source = MediaSource::from_raw(url).unwrap();
    harness
        .db
        .media_assets()
        .get_by_source_hash(&source.source_hash)
        .await
        .unwrap()
        .expect("ligne de l'asset progressif")
}

/// The cached image of the play-once tests: the ingestion of that link reuses
/// it without any network access.
const PLAY_ONCE_URL: &str = "https://93.184.215.14/play-once.png";

/// The cached video of the play-once tests: a video keeps its own length.
const PLAY_ONCE_VIDEO_URL: &str = "https://93.184.215.14/play-once.mp4";

/// Un ajout au board par lien ignore le texte saisi : il n'est jamais stocké
/// comme message de l'item (seul un `playOnce` le reçoit, pour cette lecture).
#[tokio::test]
async fn link_add_ignores_the_play_text() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    harness.insert_cached_image(PLAY_ONCE_URL).await;

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({
                "url": PLAY_ONCE_URL,
                "title": "Chat qui tombe",
                "message": "coucou",
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    let item_id = entry.item_id.expect("item de board");

    let item = harness
        .db
        .media_board()
        .get(item_id.parse().unwrap())
        .await
        .unwrap()
        .expect("item persisté");
    assert_eq!(item.title.as_deref(), Some("Chat qui tombe"));
    assert_eq!(item.message, None);
    assert!(harness
        .db
        .playback_jobs()
        .list_pending_by_guild(&guild())
        .await
        .unwrap()
        .is_empty());
}

/// « Jouer une fois » par lien : la tâche détachée crée un job de lecture et
/// aucun item de board, la guilde n'apprend rien (`board.changed` absent).
#[tokio::test]
async fn play_once_link_creates_a_job_and_no_board_item() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let member = harness.attach_member(&client, "Léa").await;
    let asset_id = harness.insert_cached_image(PLAY_ONCE_URL).await;

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({
                "url": PLAY_ONCE_URL,
                "title": "Chat qui tombe",
                "message": "coucou",
                "playOnce": true,
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();

    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    assert_eq!(entry.created, Some(false));
    assert_eq!(entry.item_id, None);
    let job_id = entry.job_id.clone().expect("jobId de l'ingestion");

    // The ready asset became a playback job for the guild, authored by the
    // overlay member like a UI trigger.
    let pending = harness
        .db
        .playback_jobs()
        .list_pending_by_guild(&guild())
        .await
        .unwrap();
    let job = pending
        .iter()
        .find(|job| job.id.to_canonical() == job_id)
        .expect("job persisté");
    assert_eq!(job.media_asset_id, Some(asset_id));
    assert_eq!(job.author_name.as_deref(), Some("Léa"));
    assert_eq!(
        job.author_image.as_deref(),
        member.avatar.as_deref(),
        "l'avatar du membre est celui du job"
    );
    assert_eq!(job.text.as_deref(), Some("coucou"));
    assert!(job.show_text);

    // No board item, no broadcast to the guild.
    assert!(harness
        .db
        .media_board()
        .list_by_guild(&guild())
        .await
        .unwrap()
        .is_empty());
    assert!(harness.hub.messages(&guild()).is_empty());

    // `media.ingestion` carries the job to the requesting client only.
    let messages = harness.hub.client_messages(&client.id.as_uuid());
    let payload = match messages.first() {
        Some(ServerMessage::MediaIngestion(payload)) => payload,
        other => panic!("message inattendu : {other:?}"),
    };
    assert!(payload.ok);
    assert_eq!(payload.ingestion_id, ingestion_id);
    assert_eq!(payload.created, Some(false));
    assert!(payload.item_id.is_none());
    assert_eq!(payload.job_id.as_deref(), Some(job_id.as_str()));
}

/// Un ajout au board par lien reprend l'offset de l'URL (`?t=3`) sur l'item.
#[tokio::test]
async fn link_add_stores_the_url_start_offset() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let url = "https://93.184.215.14/board-offset.mp4?t=3";
    harness.insert_cached_video(url).await;

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({ "url": url })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    let item_id = entry.item_id.expect("item de board");

    let item = harness
        .db
        .media_board()
        .get(item_id.parse().unwrap())
        .await
        .unwrap()
        .expect("item persisté");
    assert_eq!(item.start_offset_cs, Some(300));
}

/// « Jouer une fois » par lien reprend l'offset de l'URL sur le job.
#[tokio::test]
async fn play_once_link_starts_at_the_url_offset() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let url = "https://93.184.215.14/play-once-offset.mp4?t=3";
    harness.insert_cached_video(url).await;

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({ "url": url, "playOnce": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    let job_id = entry.job_id.expect("job de lecture");

    let pending = harness
        .db
        .playback_jobs()
        .list_pending_by_guild(&guild())
        .await
        .unwrap();
    let job = pending
        .iter()
        .find(|job| job.id.to_canonical() == job_id)
        .expect("job persisté");
    assert_eq!(job.start_offset_cs, Some(300));
    assert_eq!(job.resume_offset_sec, 3);
    assert_eq!(job.duration_sec, 20);
    assert_eq!(job.duration_cs, Some(2000));
}

/// « Jouer une fois » d'une image : le temps d'affichage demandé porte la durée
/// du job au lieu de la valeur par défaut de la guilde.
#[tokio::test]
async fn play_once_link_uses_the_display_time_of_an_image() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    harness.insert_cached_image(PLAY_ONCE_URL).await;

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({
                "url": PLAY_ONCE_URL,
                "playOnce": true,
                "displayDurationSec": 12,
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    let job_id = entry.job_id.clone().expect("jobId de l'ingestion");

    let pending = harness
        .db
        .playback_jobs()
        .list_pending_by_guild(&guild())
        .await
        .unwrap();
    let job = pending
        .iter()
        .find(|job| job.id.to_canonical() == job_id)
        .expect("job persisté");
    assert_eq!(job.duration_sec, 12, "la durée demandée est celle du job");
    assert_eq!(job.duration_cs, Some(1200));
}

/// « Jouer une fois » d'une vidéo : elle garde sa propre durée, le temps
/// d'affichage demandé est ignoré.
#[tokio::test]
async fn play_once_link_ignores_the_display_time_of_a_video() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    harness.insert_cached_video(PLAY_ONCE_VIDEO_URL).await;

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({
                "url": PLAY_ONCE_VIDEO_URL,
                "playOnce": true,
                "displayDurationSec": 12,
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    let job_id = entry.job_id.clone().expect("jobId de l'ingestion");

    let pending = harness
        .db
        .playback_jobs()
        .list_pending_by_guild(&guild())
        .await
        .unwrap();
    let job = pending
        .iter()
        .find(|job| job.id.to_canonical() == job_id)
        .expect("job persisté");
    assert_eq!(job.duration_sec, 20, "la vidéo garde sa durée");
    assert_eq!(job.duration_cs, Some(2000));
}

/// Le temps d'affichage d'un « Jouer une fois » est borné à 1..=600 s entiers :
/// une valeur hors bornes est refusée avant toute ingestion.
#[tokio::test]
async fn play_once_link_refuses_an_out_of_bounds_display_time() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    harness.insert_cached_image(PLAY_ONCE_URL).await;

    for seconds in [json!(0), json!(601), json!(1.5), json!("12")] {
        let (status, body) = send_json(
            &harness.app,
            request(
                Method::POST,
                "/overlay/media-board/items",
                Some(TOKEN),
                Some(&json!({
                    "url": PLAY_ONCE_URL,
                    "playOnce": true,
                    "displayDurationSec": seconds,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{seconds} : {body}");
        assert_eq!(body["error"], "invalid_payload", "{seconds} : {body}");
        assert_eq!(
            body["message"],
            "La durée d’affichage doit être un entier entre 1 et 600 secondes, ou null.",
            "{seconds} : {body}"
        );
    }
    assert!(harness
        .state
        .ingestions
        .list_for_client(client.id.as_uuid(), fixed_now())
        .is_empty());
}

/// Un temps d'affichage n'a de sens que pour un « Jouer une fois » : un ajout
/// au board le refuse.
#[tokio::test]
async fn display_time_is_refused_without_a_play_once() {
    let harness = Harness::new().await;
    harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    harness.insert_cached_image(PLAY_ONCE_URL).await;

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({
                "url": PLAY_ONCE_URL,
                "displayDurationSec": 12,
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_payload");
    assert_eq!(
        body["message"],
        "La durée d’affichage n’est autorisée que pour une lecture unique."
    );
}

/// « Jouer une fois » exige le droit d'un déclenchement manuel : sans
/// `TriggerPlayback` la requête est refusée (403 `forbidden`).
#[tokio::test]
async fn play_once_link_is_refused_without_the_trigger_playback_right() {
    let harness = Harness::new().await;
    harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let mut table = RightsTable::new();
    table.set_override(
        Surface::Overlay,
        Action::TriggerPlayback,
        RightsRole::Member,
        false,
    );
    harness.state.rights.replace(table);

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({ "url": PLAY_ONCE_URL, "playOnce": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");

    // No ingestion was registered for the refused request.
    let refused_client = harness
        .db
        .overlay_clients()
        .get_by_token_hash(&auth::hash_token(TOKEN))
        .await
        .unwrap()
        .expect("client");
    assert!(harness
        .state
        .ingestions
        .list_for_client(refused_client.id.as_uuid(), fixed_now())
        .is_empty());
}

/// Un membre sans `AddMedia` peut quand même jouer une fois : le droit exigé
/// est `TriggerPlayback`, pas celui d'un ajout au board.
#[tokio::test]
async fn play_once_link_is_accepted_without_the_add_media_right() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    harness.insert_cached_image(PLAY_ONCE_URL).await;
    let mut table = RightsTable::new();
    table.set_override(
        Surface::Overlay,
        Action::AddMedia,
        RightsRole::Member,
        false,
    );
    harness.state.rights.replace(table);

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({ "url": PLAY_ONCE_URL, "playOnce": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();

    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    assert!(entry.job_id.is_some());
}

#[tokio::test]
async fn update_and_delete_broadcast_board_changed() {
    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let member = harness.attach_member(&client, "Alice").await;
    let asset = harness.insert_asset(harness._media.path()).await;
    let item = harness.insert_item(&asset).await;
    harness
        .db
        .media_board()
        .set_creator_member(item.id, member.id)
        .await
        .unwrap();
    let item_id = item.id.to_canonical();

    let item_uri = format!("/overlay/media-board/items/{item_id}");
    let (status, body) = send_json(
        &harness.app,
        request(
            Method::PATCH,
            &item_uri,
            Some(TOKEN),
            Some(&json!({ "title": "modifié" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let messages = wait_broadcasts(&harness.hub, 1).await;
    assert!(matches!(
        &messages[0],
        ServerMessage::BoardChanged(payload)
            if payload.change == BoardChange::Updated && payload.item_id == item_id
    ));

    let (status, body) = send_json(
        &harness.app,
        request(Method::DELETE, &item_uri, Some(TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "deleted": true }));

    let messages = wait_broadcasts(&harness.hub, 2).await;
    assert!(matches!(
        &messages[1],
        ServerMessage::BoardChanged(payload)
            if payload.change == BoardChange::Deleted && payload.item_id == item_id
    ));
}

#[tokio::test]
async fn cache_lookup_is_global_and_does_not_extend_the_cache() {
    let harness = Harness::new().await;
    let url = "https://example.test/global-cache.png";
    let asset_id = harness.insert_cached_image(url).await;
    let before = harness
        .db
        .media_assets()
        .get(asset_id)
        .await
        .unwrap()
        .expect("asset en cache");
    // Another guild's client proves the lookup is not scoped to the board.
    harness
        .insert_client(OverlaySessionMode::Normal, OTHER_TOKEN, &other_guild())
        .await;

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/cache",
            Some(OTHER_TOKEN),
            Some(&json!({ "url": url })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "cached": true }));

    // A lookup is a read: no lifetime extension, no metadata.
    let after = harness
        .db
        .media_assets()
        .get(asset_id)
        .await
        .unwrap()
        .expect("asset en cache");
    assert_eq!(before.expires_at, after.expires_at);
    assert_eq!(before.last_accessed_at, after.last_accessed_at);

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/cache",
            Some(OTHER_TOKEN),
            Some(&json!({ "url": "https://example.test/unknown.png" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "cached": false }));
}

#[tokio::test]
async fn cache_lookup_rejects_non_public_or_non_http_urls() {
    let harness = Harness::new().await;
    harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;

    for url in [
        "file:///etc/passwd",
        "ftp://example.test/clip",
        "http://localhost/clip",
        "http://127.0.0.1/clip",
        "https://user:pass@example.test/clip",
    ] {
        let (status, body) = send_json(
            &harness.app,
            request(
                Method::POST,
                "/overlay/media-board/cache",
                Some(TOKEN),
                Some(&json!({ "url": url })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "URL {url} : {body}");
        assert_eq!(body["error"], "invalid_payload");
    }

    let (status, _) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/cache",
            Some(TOKEN),
            Some(&json!({})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn cache_lookup_requires_a_writable_registered_session() {
    let harness = Harness::new().await;
    harness
        .insert_client(OverlaySessionMode::InviteReadOnly, GUEST_TOKEN, &guild())
        .await;

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/cache",
            Some(GUEST_TOKEN),
            Some(&json!({ "url": "https://example.test/clip" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "read_only_session");

    // The session is checked before the body is parsed: a malformed body must
    // still get the read-only refusal, not a JSON error.
    let malformed = Request::builder()
        .method(Method::POST)
        .uri("/overlay/media-board/cache")
        .header(header::AUTHORIZATION, format!("Bearer {GUEST_TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{not-json"))
        .unwrap();
    let (status, body) = send_json(&harness.app, malformed).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "read_only_session");

    let (status, _) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/cache",
            None,
            Some(&json!({ "url": "https://example.test/clip" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// Fin d'un flux progressif : l'item créé reste au board, l'asset passe
/// `READY`, et la guilde reçoit `board.changed updated`.
#[tokio::test]
async fn progressive_finish_keeps_the_item_and_broadcasts_updated() {
    let plan = Arc::new(ProgressivePlan::success());
    let harness = Harness::with_progressive_opener(Arc::new(TestProgressiveOpener {
        plan: Arc::clone(&plan),
    }))
    .await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let url = "https://example.test/progressive-finish.mp4";

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({ "url": url, "title": "Flux" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    let canonical = entry.item_id.expect("item de board");
    let item_id = MediaBoardItemId::parse(&canonical).unwrap();

    let messages = wait_broadcasts(&harness.hub, 2).await;
    assert!(
        matches!(
            &messages[0],
            ServerMessage::BoardChanged(payload)
                if payload.change == BoardChange::Added && payload.item_id == canonical
        ),
        "{messages:?}"
    );
    assert!(
        matches!(
            &messages[1],
            ServerMessage::BoardChanged(payload)
                if payload.change == BoardChange::Updated && payload.item_id == canonical
        ),
        "{messages:?}"
    );

    let item = harness
        .db
        .media_board()
        .get(item_id)
        .await
        .unwrap()
        .expect("l'item fini reste au board");
    let asset = harness
        .db
        .media_assets()
        .get(item.media_asset_id)
        .await
        .unwrap()
        .expect("asset du flux");
    assert_eq!(asset.status, MediaStatus::Ready);
    // B1 : le spool reste servi pendant le délai de drainage.
    assert!(
        harness
            .state
            .progressive
            .is_active(&item.media_asset_id)
            .await,
        "le flux doit rester en drainage après la normalisation"
    );
    assert_eq!(plan.opens(), 1);
}

/// Échec d'un flux progressif : l'item est retiré (`board.changed deleted`) et
/// l'asset passe `FAILED` au lieu de rester `PROCESSING` (B6).
#[tokio::test]
async fn progressive_finish_failure_deletes_the_item_and_fails_the_asset() {
    let plan = Arc::new(ProgressivePlan::failing_finish("flux interrompu"));
    let harness = Harness::with_progressive_opener(Arc::new(TestProgressiveOpener {
        plan: Arc::clone(&plan),
    }))
    .await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let url = "https://example.test/progressive-failure.mp4";

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({ "url": url })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    let canonical = entry.item_id.expect("item de board");
    let item_id = MediaBoardItemId::parse(&canonical).unwrap();

    let messages = wait_broadcasts(&harness.hub, 2).await;
    assert!(
        matches!(
            &messages[0],
            ServerMessage::BoardChanged(payload)
                if payload.change == BoardChange::Added && payload.item_id == canonical
        ),
        "{messages:?}"
    );
    assert!(
        matches!(
            &messages[1],
            ServerMessage::BoardChanged(payload)
                if payload.change == BoardChange::Deleted && payload.item_id == canonical
        ),
        "{messages:?}"
    );
    assert!(harness
        .db
        .media_board()
        .get(item_id)
        .await
        .unwrap()
        .is_none());

    let source = lc_media::source::MediaSource::from_raw(url).unwrap();
    let asset = harness
        .db
        .media_assets()
        .get_by_source_hash(&source.source_hash)
        .await
        .unwrap()
        .expect("ligne du flux");
    assert_eq!(asset.status, MediaStatus::Failed);
    assert!(
        asset
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("DOWNLOAD_FAILED"),
        "{:?}",
        asset.error
    );
}

/// Un flux que l'opener refuse retombe sur l'ingestion classique : une ligne
/// d'asset est bien créée par le chemin classique (pas par le registre).
#[tokio::test]
async fn a_refused_progressive_stream_falls_back_to_classic_ingestion() {
    let plan = Arc::new(ProgressivePlan::failing_open());
    let harness = Harness::with_progressive_opener(Arc::new(TestProgressiveOpener {
        plan: Arc::clone(&plan),
    }))
    .await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let url = "https://example.invalid/progressive-fallback.mp4";

    let (status, body) = send_json(
        &harness.app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(TOKEN),
            Some(&json!({ "url": url })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Failed, "{entry:?}");
    assert_eq!(plan.opens(), 1, "l'opener a bien été tenté une fois");

    let source = lc_media::source::MediaSource::from_raw(url).unwrap();
    let asset = harness
        .db
        .media_assets()
        .get_by_source_hash(&source.source_hash)
        .await
        .unwrap()
        .expect("l'ingestion classique a créé la ligne");
    assert_eq!(asset.status, MediaStatus::Failed);
}

/// Aucun pipeline progressif libre : le second lien est ingéré classiquement,
/// sans jamais atteindre l'opener.
#[tokio::test]
async fn no_free_pipeline_falls_back_to_full_ingestion_at_the_route() {
    let plan = Arc::new(ProgressivePlan::success());
    let limits = ProgressiveLimits {
        pipelines: Arc::new(Semaphore::new(1)),
        nvenc: Arc::new(Semaphore::new(3)),
    };
    let harness = Harness::with_progressive_opener_and_limits(
        Arc::new(TestProgressiveOpener {
            plan: Arc::clone(&plan),
        }),
        limits,
    )
    .await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let first_url = "https://example.test/progressive-pipeline-first.mp4";
    let second_url = "https://example.invalid/progressive-pipeline-second.mp4";

    let first_ingestion = add_board_link(&harness, TOKEN, first_url).await;
    let first_entry = wait_ingestion(&harness.state, client.id.as_uuid(), &first_ingestion).await;
    assert_eq!(
        first_entry.status,
        IngestionStatus::Ready,
        "{first_entry:?}"
    );
    let first_asset = asset_of_url(&harness, first_url).await;
    assert!(
        harness.state.progressive.is_active(&first_asset.id).await,
        "le premier flux doit tenir le seul pipeline"
    );

    let second_ingestion = add_board_link(&harness, TOKEN, second_url).await;
    let second_entry = wait_ingestion(&harness.state, client.id.as_uuid(), &second_ingestion).await;
    assert_eq!(
        second_entry.status,
        IngestionStatus::Failed,
        "le second lien doit passer par l'ingestion classique et échouer : {second_entry:?}"
    );
    assert_eq!(
        plan.opens(),
        1,
        "le second start ne doit pas ouvrir de flux"
    );
    // La ligne de l'asset vient du chemin classique, pas du registre.
    let second_asset = asset_of_url(&harness, second_url).await;
    assert_eq!(second_asset.status, MediaStatus::Failed);
    assert!(
        !harness.state.progressive.is_active(&second_asset.id).await,
        "aucun flux ne doit être installé pour le second lien"
    );
}

/// Un ajout joint après que la fin du flux est décidée : son item est conservé
/// et rafraîchi (`board.changed updated`) quand l'asset est READY.
#[tokio::test]
async fn a_joined_add_after_the_stream_finish_keeps_a_ready_item() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(ProgressivePlan::success().with_finish_gate(gate));
    let harness = Harness::with_progressive_opener(Arc::new(TestProgressiveOpener {
        plan: Arc::clone(&plan),
    }))
    .await;
    let first_client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let second_client = harness
        .insert_client(OverlaySessionMode::Normal, OTHER_TOKEN, &other_guild())
        .await;
    let url = "https://example.test/progressive-late-join-ready.mp4";

    let first_ingestion = add_board_link(&harness, TOKEN, url).await;
    let first_entry =
        wait_ingestion(&harness.state, first_client.id.as_uuid(), &first_ingestion).await;
    assert_eq!(
        first_entry.status,
        IngestionStatus::Ready,
        "{first_entry:?}"
    );
    let first_item = MediaBoardItemId::parse(first_entry.item_id.as_deref().unwrap()).unwrap();
    // La tâche de fin a rejoint le flux : l'item du premier ajout est enregistré
    // et la normalisation reste bloquée sur la porte.
    wait_finish_started(&plan).await;
    let asset_id = harness
        .db
        .media_board()
        .get(first_item)
        .await
        .unwrap()
        .expect("item du premier ajout")
        .media_asset_id;

    // La fin est décidée avant le second ajout ; l'asset reste PROCESSING, donc
    // ce second `start` rejoint le flux fini au lieu de le rouvrir.
    let _waiters = harness.state.progressive.finish_waiters(&asset_id).await;

    // L'insertion de l'item du second ajout rend l'asset READY, comme le ferait
    // la normalisation concurrente du flux avant `register_waiter`.
    sqlx::query(
        "CREATE TRIGGER progressive_ready_on_board_insert \
           AFTER INSERT ON media_board_items \
         BEGIN UPDATE media_assets SET status = 'READY' WHERE id = NEW.media_asset_id; END",
    )
    .execute(harness.db.pool())
    .await
    .unwrap();

    let second_ingestion = add_board_link(&harness, OTHER_TOKEN, url).await;
    let second_entry = wait_ingestion(
        &harness.state,
        second_client.id.as_uuid(),
        &second_ingestion,
    )
    .await;
    assert_eq!(
        second_entry.status,
        IngestionStatus::Ready,
        "{second_entry:?}"
    );
    let second_item_raw = second_entry.item_id.expect("item du second ajout");
    let second_item = MediaBoardItemId::parse(&second_item_raw).unwrap();

    let messages = wait_guild_broadcasts(&harness.hub, &other_guild(), 2).await;
    assert!(
        matches!(
            &messages[0],
            ServerMessage::BoardChanged(payload)
                if payload.change == BoardChange::Added && payload.item_id == second_item_raw
        ),
        "{messages:?}"
    );
    assert!(
        matches!(
            &messages[1],
            ServerMessage::BoardChanged(payload)
                if payload.change == BoardChange::Updated && payload.item_id == second_item_raw
        ),
        "l'item READY doit être conservé et rafraîchi : {messages:?}"
    );

    let kept = harness
        .db
        .media_board()
        .get(second_item)
        .await
        .unwrap()
        .expect("l'item READY est conservé");
    assert_eq!(kept.media_asset_id, asset_id);
    assert_eq!(
        harness
            .db
            .media_assets()
            .get(asset_id)
            .await
            .unwrap()
            .expect("asset du flux")
            .status,
        MediaStatus::Ready
    );
    assert_eq!(
        plan.opens(),
        1,
        "le second ajout ne doit pas rouvrir de flux"
    );
}

/// Même arrivée tardive, mais l'asset est FAILED : l'item créé est retiré
/// (`board.changed deleted`) au lieu de rester une carte morte.
#[tokio::test]
async fn a_joined_add_after_the_stream_finish_deletes_a_failed_item() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(ProgressivePlan::success().with_finish_gate(gate));
    let harness = Harness::with_progressive_opener(Arc::new(TestProgressiveOpener {
        plan: Arc::clone(&plan),
    }))
    .await;
    let first_client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let second_client = harness
        .insert_client(OverlaySessionMode::Normal, OTHER_TOKEN, &other_guild())
        .await;
    let url = "https://example.test/progressive-late-join-failed.mp4";

    let first_ingestion = add_board_link(&harness, TOKEN, url).await;
    let first_entry =
        wait_ingestion(&harness.state, first_client.id.as_uuid(), &first_ingestion).await;
    assert_eq!(
        first_entry.status,
        IngestionStatus::Ready,
        "{first_entry:?}"
    );
    let first_item = MediaBoardItemId::parse(first_entry.item_id.as_deref().unwrap()).unwrap();
    wait_finish_started(&plan).await;
    let asset_id = harness
        .db
        .media_board()
        .get(first_item)
        .await
        .unwrap()
        .expect("item du premier ajout")
        .media_asset_id;

    let _waiters = harness.state.progressive.finish_waiters(&asset_id).await;

    sqlx::query(
        "CREATE TRIGGER progressive_failed_on_board_insert \
           AFTER INSERT ON media_board_items \
         BEGIN UPDATE media_assets SET status = 'FAILED' WHERE id = NEW.media_asset_id; END",
    )
    .execute(harness.db.pool())
    .await
    .unwrap();

    let second_ingestion = add_board_link(&harness, OTHER_TOKEN, url).await;
    let second_entry = wait_ingestion(
        &harness.state,
        second_client.id.as_uuid(),
        &second_ingestion,
    )
    .await;
    assert_eq!(
        second_entry.status,
        IngestionStatus::Ready,
        "{second_entry:?}"
    );
    let second_item_raw = second_entry.item_id.expect("item du second ajout");
    let second_item = MediaBoardItemId::parse(&second_item_raw).unwrap();

    let messages = wait_guild_broadcasts(&harness.hub, &other_guild(), 2).await;
    assert!(
        matches!(
            &messages[0],
            ServerMessage::BoardChanged(payload)
                if payload.change == BoardChange::Added && payload.item_id == second_item_raw
        ),
        "{messages:?}"
    );
    assert!(
        matches!(
            &messages[1],
            ServerMessage::BoardChanged(payload)
                if payload.change == BoardChange::Deleted && payload.item_id == second_item_raw
        ),
        "l'item FAILED doit être retiré : {messages:?}"
    );
    assert!(
        harness
            .db
            .media_board()
            .get(second_item)
            .await
            .unwrap()
            .is_none(),
        "l'item FAILED est resté au board"
    );
    assert_eq!(
        harness
            .db
            .media_assets()
            .get(asset_id)
            .await
            .unwrap()
            .expect("asset du flux")
            .status,
        MediaStatus::Failed
    );
    assert_eq!(
        plan.opens(),
        1,
        "le second ajout ne doit pas rouvrir de flux"
    );
}

/// Le propriétaire d'un flux qui ne peut pas créer son item l'abandonne :
/// asset FAILED, source coupée et plus rien dans le registre.
#[tokio::test]
async fn a_stream_whose_owner_cannot_add_its_item_is_abandoned() {
    let plan = Arc::new(ProgressivePlan::success());
    let harness = Harness::with_progressive_opener(Arc::new(TestProgressiveOpener {
        plan: Arc::clone(&plan),
    }))
    .await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    let url = "https://example.test/progressive-abandon.mp4";
    sqlx::query(
        "CREATE TRIGGER fail_board_insert \
           BEFORE INSERT ON media_board_items \
         BEGIN SELECT RAISE(ABORT, 'board boom'); END",
    )
    .execute(harness.db.pool())
    .await
    .unwrap();

    let ingestion_id = add_board_link(&harness, TOKEN, url).await;
    let entry = wait_ingestion(&harness.state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Failed, "{entry:?}");

    let asset = asset_of_url(&harness, url).await;
    wait_stream_inactive(&harness, &asset.id).await;

    let asset = harness
        .db
        .media_assets()
        .get(asset.id)
        .await
        .unwrap()
        .expect("ligne de l'asset abandonné");
    assert_eq!(asset.status, MediaStatus::Failed);
    assert!(
        asset
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("DOWNLOAD_FAILED"),
        "{:?}",
        asset.error
    );
    assert_eq!(plan.opens(), 1);
    assert!(
        plan.aborted_flags()
            .first()
            .expect("source ouverte")
            .load(Ordering::SeqCst),
        "la source du flux abandonné n'a pas été coupée"
    );
}

/// Mesure la latence réelle d'un lien direct sans cache : POST « jouer une
/// fois » → job persisté (la trame `play`) → premiers octets servis par la
/// route média.
///
/// Chaque run ouvre une URL distincte (le `?latency=n` change le hash source)
/// pour ne jamais toucher le cache du serveur ; le vrai pipeline télécharge et
/// normalise en tâche de fond, comme en production. Le test rend, par run, les
/// durées `play_ms` (demande → trame play) et `first_byte_ms` (trame play →
/// premiers octets) et leurs médianes.
///
/// Il ne couvre pas le décodage navigateur ni le RTT overlay↔serveur : ces
/// termes s'ajoutent en production (`first_image ≈ play_ms + first_byte_ms +
/// RTT + décodage`). Ignoré par défaut : il tape le réseau.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "réseau : télécharge un vrai média pour mesurer la latence bout-en-bout"]
async fn measures_uncached_direct_link_to_first_byte() {
    const SOURCE: &str =
        "https://test-videos.co.uk/vids/bigbuckbunny/mp4/h264/360/Big_Buck_Bunny_360_10s_5MB.mp4";

    let harness = Harness::new().await;
    let client = harness
        .insert_client(OverlaySessionMode::Normal, TOKEN, &guild())
        .await;
    harness.attach_member(&client, "Léa").await;

    let mut play_ms = Vec::new();
    let mut first_byte_ms = Vec::new();
    for run in 0..5u32 {
        let url = format!("{SOURCE}?latency={run}");
        let started = Instant::now();
        let (status, body) = send_json(
            &harness.app,
            request(
                Method::POST,
                "/overlay/media-board/items",
                Some(TOKEN),
                Some(&json!({ "url": url, "playOnce": true })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();

        // La trame `play` suit immédiatement la persistance du job : la
        // première observation au milliseconde près borne le début d'émission.
        let (asset_id, play) = loop {
            let pending = harness
                .db
                .playback_jobs()
                .list_pending_by_guild(&guild())
                .await
                .unwrap();
            let mut found = None;
            for job in pending {
                let Some(candidate) = job.media_asset_id else {
                    continue;
                };
                if let Ok(Some(asset)) = harness.db.media_assets().get(candidate).await {
                    if asset.source_url == url {
                        found = Some(candidate);
                        break;
                    }
                }
            }
            if let Some(asset_id) = found {
                let status = harness
                    .db
                    .media_assets()
                    .get(asset_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|asset| asset.status);
                eprintln!(
                    "play détecté après {} ms (asset={status:?})",
                    started.elapsed().as_millis()
                );
                break (asset_id, started.elapsed());
            }
            assert!(
                started.elapsed() < StdDuration::from_secs(30),
                "aucun job play-once pour {ingestion_id}"
            );
            tokio::time::sleep(StdDuration::from_millis(1)).await;
        };

        let exp = u64::try_from(fixed_now().unix_timestamp()).unwrap() + 600;
        let asset_key = asset_id.to_canonical();
        let client_key = client.id.to_canonical();
        let signature =
            crate::media_url::sign(b"secret-test-ingestions", &asset_key, &client_key, exp)
                .unwrap();
        let uri =
            format!("/overlay/media/{asset_key}?clientId={client_key}&exp={exp}&sig={signature}");

        let fetch_started = Instant::now();
        let response = harness
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(&uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let media_status = response.status();
        if media_status != StatusCode::OK {
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            panic!(
                "route média : {media_status} {} (progressive_active={})",
                String::from_utf8_lossy(&body),
                harness.state.progressive.is_active(&asset_id).await
            );
        }
        let mut stream = response.into_body().into_data_stream();
        let chunk = futures_util::StreamExt::next(&mut stream)
            .await
            .expect("premier chunk absent")
            .unwrap();
        assert!(!chunk.is_empty(), "premier chunk vide");
        let fetch = fetch_started.elapsed();
        drop(stream);

        eprintln!(
            "run={run} play_ms={} first_byte_ms={} total_ms={} bytes={}",
            play.as_millis(),
            fetch.as_millis(),
            started.elapsed().as_millis(),
            chunk.len()
        );
        play_ms.push(u64::try_from(play.as_millis()).unwrap());
        first_byte_ms.push(u64::try_from(fetch.as_millis()).unwrap());

        // Laisse la normalisation de fond terminer avant de mesurer le lien
        // suivant (chaque run a son propre asset). Une normalisation en échec
        // laisse la ligne `PROCESSING` (purgée plus tard) : la mesure est déjà
        // faite, le test le signale sans échouer.
        let deadline = Instant::now() + StdDuration::from_secs(15);
        loop {
            let asset = harness.db.media_assets().get(asset_id).await.unwrap();
            match asset {
                Some(asset) if matches!(asset.status, MediaStatus::Processing) => {}
                _ => break,
            }
            if Instant::now() >= deadline {
                eprintln!("run={run} normalisation de fond non terminée (asset PROCESSING)");
                break;
            }
            tokio::time::sleep(StdDuration::from_millis(5)).await;
        }
    }

    play_ms.sort_unstable();
    first_byte_ms.sort_unstable();
    let (p50_play, p50_byte) = (
        play_ms[play_ms.len() / 2],
        first_byte_ms[first_byte_ms.len() / 2],
    );
    eprintln!("p50 play_ms={p50_play} first_byte_ms={p50_byte}");
    assert!(play_ms.iter().all(|ms| *ms < 5_000), "{play_ms:?}");
    assert!(
        first_byte_ms.iter().all(|ms| *ms < 2_000),
        "{first_byte_ms:?}"
    );
}
