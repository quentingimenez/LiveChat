//! In-process tests for the board uploads sent in parts (`/overlay/media-board/uploads`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use futures_util::stream;
use lc_db::{Db, DbConfig};
use lc_domain::rights::{Action, RightsRole, RightsTable, Surface};
use lc_domain::{
    FixedClock, GuildId, GuildMember, GuildMemberId, GuildRole, MediaAsset, MediaAssetId,
    MediaBoardItem, MediaBoardItemId, MediaKind, MediaStatus, OverlayClient, OverlayClientId,
    OverlaySessionMode,
};
use lc_protocol::{BoardChange, MediaIngestionPayload, ServerMessage};
use serde_json::{json, Value};
use tempfile::TempDir;
use time::{Duration, UtcDateTime};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::app::{AppState, MAX_REQUEST_BODY_BYTES};
use crate::config::Config;
use crate::http::admin::hub::AdminHub;
use crate::ingestions::{IngestionEntry, IngestionStatus};
use crate::shutdown::Shutdown;

use super::auth;

pub(super) const TOKEN: &str = "3333333333333333333333333333333333333333333333333333333333333333";
pub(super) const READ_ONLY_TOKEN: &str =
    "4444444444444444444444444444444444444444444444444444444444444444";
const GUILD: &str = "123456789012345678";

pub(super) fn fixed_now() -> UtcDateTime {
    time::macros::utc_datetime!(2026-11-10 12:00:00)
}

pub(super) fn guild() -> GuildId {
    GuildId::parse(GUILD).unwrap()
}

fn test_config(media_dir: &Path, max_size_mb: u64) -> Config {
    Config::from_pairs(config_pairs(media_dir, max_size_mb, false)).unwrap()
}

/// `real_tools` keeps the default `ffmpeg`/`ffprobe` binaries (tests that run
/// them for real); otherwise both point at missing files.
pub(super) fn config_pairs(
    media_dir: &Path,
    max_size_mb: u64,
    real_tools: bool,
) -> Vec<(String, String)> {
    let mut pairs = vec![
        ("API_URL".to_owned(), "http://127.0.0.1:8099".to_owned()),
        (
            "MEDIA_URL_SECRET".to_owned(),
            "secret-test-upload".to_owned(),
        ),
        (
            "MEDIA_STORAGE_DIR".to_owned(),
            media_dir.to_string_lossy().into_owned(),
        ),
        ("MEDIA_BOARD_MAX_TOTAL_MB".to_owned(), "64".to_owned()),
        ("MEDIA_MAX_SIZE_MB".to_owned(), max_size_mb.to_string()),
    ];
    if !real_tools {
        for (key, binary) in [
            ("FFPROBE_BINARY", "missing-ffprobe"),
            ("FFMPEG_BINARY", "missing-ffmpeg"),
        ] {
            pairs.push((
                key.to_owned(),
                media_dir.join(binary).to_string_lossy().into_owned(),
            ));
        }
    }
    pairs
}

/// Hub fake recording every `media.ingestion` and `board.changed` frame.
#[derive(Debug, Default)]
pub(super) struct RecordingHub {
    events: Mutex<Vec<Recorded>>,
}

#[derive(Debug, Clone)]
enum Recorded {
    Client(Uuid, ServerMessage),
    Guild(GuildId, ServerMessage),
}

impl RecordingHub {
    pub(super) fn client_messages(&self, client_id: Uuid) -> Vec<ServerMessage> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                Recorded::Client(target, message) if *target == client_id => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    pub(super) fn guild_messages(&self, guild_id: &GuildId) -> Vec<ServerMessage> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                Recorded::Guild(target, message) if target == guild_id => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    pub(super) fn added_count(&self, guild_id: &GuildId) -> usize {
        self.change_count(guild_id, BoardChange::Added)
    }

    pub(super) fn updated_count(&self, guild_id: &GuildId) -> usize {
        self.change_count(guild_id, BoardChange::Updated)
    }

    fn change_count(&self, guild_id: &GuildId, change: BoardChange) -> usize {
        self.guild_messages(guild_id)
            .iter()
            .filter(|message| {
                matches!(
                    message,
                    ServerMessage::BoardChanged(payload) if payload.change == change
                )
            })
            .count()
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
        self.events
            .lock()
            .unwrap()
            .push(Recorded::Client(*client_id, message));
        true
    }

    fn broadcast_to_guild(&self, guild_id: &GuildId, message: ServerMessage) -> usize {
        self.events
            .lock()
            .unwrap()
            .push(Recorded::Guild(guild_id.clone(), message));
        1
    }

    async fn broadcast_stop(&self, _guild_id: &GuildId) -> usize {
        0
    }

    async fn broadcast_settings(&self, _guild_id: &GuildId) -> usize {
        0
    }
}

pub(super) async fn harness(
    media_dir: &Path,
    max_size_mb: u64,
) -> (Router, Db, AppState, Arc<RecordingHub>) {
    harness_with(test_config(media_dir, max_size_mb)).await
}

/// A minimal `ffprobe` test double printing `json` on stdout.
fn fake_ffprobe(directory: &Path, json: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let path = directory.join("fake-ffprobe.cmd");
        std::fs::write(&path, format!("@echo off\r\necho {json}\r\n")).expect("fake ffprobe");
        path
    }
    #[cfg(unix)]
    {
        let path = directory.join("fake-ffprobe.sh");
        crate::test_script::write_script(&path, &format!("#!/bin/sh\nprintf '%s\\n' '{json}'\n"));
        path
    }
}

/// An `ffprobe` output for a sound-only container (with an `.mp4` extension).
const AUDIO_PROBE_JSON: &str = r#"{"streams":[{"codec_type":"audio","codec_name":"aac"}],"format":{"duration":"10.0","format_name":"mov,mp4,m4a,3gp,3g2,mj2"}}"#;

/// Harness whose configured `ffprobe` is the test double printing `probe`.
async fn harness_with_probe(
    media_dir: &Path,
    max_size_mb: u64,
    probe: &Path,
) -> (Router, Db, AppState, Arc<RecordingHub>) {
    let mut pairs = config_pairs(media_dir, max_size_mb, false);
    for pair in &mut pairs {
        if pair.0 == "FFPROBE_BINARY" {
            pair.1 = probe.to_string_lossy().into_owned();
        }
    }
    harness_with(Config::from_pairs(pairs).unwrap()).await
}

/// Harness running the real `ffmpeg`/`ffprobe` found on the PATH.
pub(super) async fn harness_with_real_tools(
    media_dir: &Path,
    max_size_mb: u64,
) -> (Router, Db, AppState, Arc<RecordingHub>) {
    harness_with(Config::from_pairs(config_pairs(media_dir, max_size_mb, true)).unwrap()).await
}

pub(super) async fn harness_with(config: Config) -> (Router, Db, AppState, Arc<RecordingHub>) {
    let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
    let clock: Arc<dyn lc_domain::Clock> = Arc::new(FixedClock::new(fixed_now()));
    let hub = Arc::new(RecordingHub::default());
    let state = AppState::new(Arc::new(config), Some(db.clone()), Shutdown::detached())
        .with_clock(clock)
        .with_admin_hub(hub.clone());
    (crate::app::router(state.clone()), db, state, hub)
}

pub(super) async fn insert_client(db: &Db, mode: OverlaySessionMode, token: &str) -> OverlayClient {
    insert_client_for_guild(db, &guild(), mode, token).await
}

/// Client of another guild, for the per-guild tests.
async fn insert_client_for_guild(
    db: &Db,
    guild_id: &GuildId,
    mode: OverlaySessionMode,
    token: &str,
) -> OverlayClient {
    let client = OverlayClient {
        id: OverlayClientId::new_v4(),
        guild_id: guild_id.clone(),
        label: "upload-test".to_owned(),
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
    db.overlay_clients().create(&client).await.unwrap();
    client
}

/// Rattache `client` à un membre : les médias qu'il dépose lui appartiennent.
pub(super) async fn attach_member(db: &Db, client: &OverlayClient) -> GuildMemberId {
    let member = GuildMember {
        id: GuildMemberId::new_v4(),
        guild_id: guild(),
        display_name: "Alice".to_owned(),
        avatar: None,
        role: GuildRole::Member,
        created_at: fixed_now(),
        removed_at: None,
        discord_user_id: None,
        profile_custom: false,
        discord_synced_at: None,
    };
    db.guild_members().create(&member).await.unwrap();
    db.overlay_clients()
        .set_member(client.id, member.id)
        .await
        .unwrap();
    member.id
}

pub(super) fn create_request(token: &str, description: &Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/overlay/media-board/uploads")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(description.to_string()))
        .unwrap()
}

pub(super) fn part_request(
    token: &str,
    upload_id: &str,
    offset: usize,
    body: Body,
) -> Request<Body> {
    Request::builder()
        .method(Method::PUT)
        .uri(format!(
            "/overlay/media-board/uploads/{upload_id}/parts?offset={offset}"
        ))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(body)
        .unwrap()
}

fn upload_id_request(method: Method, token: &str, upload_id: &str, suffix: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(format!("/overlay/media-board/uploads/{upload_id}{suffix}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

pub(super) fn complete_request(token: &str, upload_id: &str) -> Request<Body> {
    upload_id_request(Method::POST, token, upload_id, "/complete")
}

pub(super) fn cancel_request(token: &str, upload_id: &str) -> Request<Body> {
    upload_id_request(Method::DELETE, token, upload_id, "")
}

fn discard_montage_source_request(token: &str, source_id: &str) -> Request<Body> {
    Request::builder()
        .method(Method::DELETE)
        .uri(format!("/overlay/media-board/montage-sources/{source_id}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

fn compose_request(token: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/overlay/media-board/compose")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// Opens an upload of `size` bytes and returns its id.
pub(super) async fn open_upload(app: &Router, token: &str, description: Value) -> String {
    let (status, body) = send_json(app, create_request(token, &description)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["uploadId"].as_str().unwrap().to_owned()
}

/// Sends a file through the three upload steps, `part_size` bytes per part.
/// `size` defaults to the file length. Returns the first refused answer, or
/// the completion answer.
pub(super) async fn upload_parts(
    app: &Router,
    token: &str,
    mut description: Value,
    bytes: &[u8],
    part_size: usize,
) -> (StatusCode, Value) {
    if description.get("size").is_none() {
        description["size"] = json!(bytes.len());
    }
    let (status, body) = send_json(app, create_request(token, &description)).await;
    if status != StatusCode::CREATED {
        return (status, body);
    }
    let upload_id = body["uploadId"].as_str().unwrap().to_owned();
    let mut offset = 0;
    for part in bytes.chunks(part_size) {
        let request = part_request(token, &upload_id, offset, Body::from(part.to_vec()));
        let (status, body) = send_json(app, request).await;
        if status != StatusCode::OK {
            return (status, body);
        }
        offset += part.len();
        assert_eq!(body["received"], offset);
    }
    send_json(app, complete_request(token, &upload_id)).await
}

/// [`upload_parts`] with 64 KiB parts.
pub(super) async fn upload_file(
    app: &Router,
    token: &str,
    description: Value,
    bytes: &[u8],
) -> (StatusCode, Value) {
    upload_parts(app, token, description, bytes, 64 * 1024).await
}

pub(super) fn items_request(token: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri("/overlay/media-board/items")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

pub(super) async fn send_json(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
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

/// Waits (bounded) for the detached task to complete the registry entry.
pub(super) async fn wait_finished(
    state: &AppState,
    client_id: Uuid,
    ingestion_id: &str,
) -> IngestionEntry {
    let deadline = Instant::now() + StdDuration::from_secs(60);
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

/// Waits (bounded) for the task to publish its WebSocket messages.
pub(super) async fn wait_client_messages(
    hub: &RecordingHub,
    client_id: Uuid,
    at_least: usize,
) -> Vec<ServerMessage> {
    let deadline = Instant::now() + StdDuration::from_secs(5);
    loop {
        let messages = hub.client_messages(client_id);
        if messages.len() >= at_least {
            return messages;
        }
        assert!(
            Instant::now() < deadline,
            "message `media.ingestion` non reçu dans le délai"
        );
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
}

/// Valid 1×1 PNG (68 bytes), below the remote-source minimum size.
pub(super) const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04, 0x00, 0x00, 0x00, 0xB5, 0x1C, 0x0C,
    0x02, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x64, 0xF8, 0x0F, 0x00,
    0x01, 0x05, 0x01, 0x01, 0x27, 0x18, 0xE3, 0x66, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44,
    0xAE, 0x42, 0x60, 0x82,
];

/// Minimal PNG-shaped payload; the image pipeline only sniffs/copies it.
fn png_bytes(min_len: usize) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.resize(min_len.max(bytes.len()), 0);
    bytes
}

#[tokio::test]
async fn upload_png_is_ingested_asynchronously_and_reuses_asset() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    // Sent in parts of 10 bytes: the hash covers the whole file.
    let bytes = TINY_PNG.to_vec();
    let description = json!({"filename": "photo.png"});
    let (status, body) = upload_parts(&app, TOKEN, description.clone(), &bytes, 10).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();

    let entry = wait_finished(&state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    assert_eq!(entry.created, Some(true));
    let first_item_id = entry.item_id.unwrap();

    let messages = wait_client_messages(&hub, client.id.as_uuid(), 1).await;
    let payload: &MediaIngestionPayload = match &messages[0] {
        ServerMessage::MediaIngestion(payload) => payload,
        other => panic!("message inattendu : {other:?}"),
    };
    assert!(payload.ok);
    assert_eq!(payload.ingestion_id, ingestion_id);
    assert_eq!(payload.created, Some(true));
    assert_eq!(payload.item_id.as_deref(), Some(first_item_id.as_str()));
    assert_eq!(hub.added_count(&guild()), 1);

    let (status, body) = send_json(&app, items_request(TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["title"], "photo");
    assert_eq!(body["items"][0]["media"]["kind"], "image");
    assert_eq!(body["items"][0]["media"]["mime"], "image/png");
    assert_eq!(body["items"][0]["media"]["sourceUrl"], "upload:photo.png");

    let ready = db
        .media_assets()
        .list_by_status(MediaStatus::Ready, 0)
        .await
        .unwrap();
    assert_eq!(ready.len(), 1);
    assert!(ready[0].source_hash.starts_with("upload:sha256:"));

    // Same bytes in one part: the cached asset is reused and the item is
    // deduplicated.
    let (status, body) = upload_file(&app, TOKEN, description, &bytes).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let duplicate_id = body["ingestionId"].as_str().unwrap().to_owned();
    let duplicate = wait_finished(&state, client.id.as_uuid(), &duplicate_id).await;
    assert_eq!(duplicate.status, IngestionStatus::Ready);
    assert_eq!(duplicate.created, Some(false));
    assert_eq!(duplicate.item_id.as_deref(), Some(first_item_id.as_str()));

    let messages = wait_client_messages(&hub, client.id.as_uuid(), 2).await;
    let duplicate_payload = match &messages[1] {
        ServerMessage::MediaIngestion(payload) => payload,
        other => panic!("message inattendu : {other:?}"),
    };
    assert!(duplicate_payload.ok);
    assert_eq!(duplicate_payload.created, Some(false));
    // No second `board.changed` for an existing item.
    assert_eq!(hub.added_count(&guild()), 1);

    let ready = db
        .media_assets()
        .list_by_status(MediaStatus::Ready, 0)
        .await
        .unwrap();
    assert_eq!(ready.len(), 1, "the cached asset must be reused");
    let (_, body) = send_json(&app, items_request(TOKEN)).await;
    assert_eq!(body["total"], 1);
}

#[tokio::test]
async fn upload_records_the_guild_cache_ownership() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let (status, body) = upload_file(&app, TOKEN, json!({"filename": "owned.png"}), TINY_PNG).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_finished(&state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");

    let asset = db
        .media_assets()
        .list_by_status(MediaStatus::Ready, 0)
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("asset importé");
    let digest = asset
        .source_hash
        .strip_prefix("upload:sha256:")
        .expect("clé de cache upload")
        .to_owned();
    let (status, body) =
        send_json(&app, lookup_request(Some(TOKEN), json!({"sha256": digest}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"cached": true, "onBoard": true}));
}

#[tokio::test]
async fn failed_upload_reports_a_code_and_a_readable_message() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let (status, body) = upload_file(
        &app,
        TOKEN,
        json!({"filename": "note.txt"}),
        b"this is not a media",
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let unsupported_id = body["ingestionId"].as_str().unwrap().to_owned();

    let entry = wait_finished(&state, client.id.as_uuid(), &unsupported_id).await;
    assert_eq!(entry.status, IngestionStatus::Failed);
    assert_eq!(entry.error.as_ref().unwrap().code, "unsupported_media");

    let messages = wait_client_messages(&hub, client.id.as_uuid(), 1).await;
    let payload = match &messages[0] {
        ServerMessage::MediaIngestion(payload) => payload,
        other => panic!("message inattendu : {other:?}"),
    };
    assert!(!payload.ok);
    assert_eq!(payload.ingestion_id, unsupported_id);
    assert_eq!(payload.error.as_ref().unwrap().code, "unsupported_media");
    assert_eq!(hub.added_count(&guild()), 0);

    // A recognisable but rejected media (SVG) keeps the REST error vocabulary
    // and carries the readable pipeline message.
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
    let (status, body) = upload_file(&app, TOKEN, json!({"filename": "x.svg"}), svg).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let invalid_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_finished(&state, client.id.as_uuid(), &invalid_id).await;
    assert_eq!(entry.status, IngestionStatus::Failed);
    let error = entry.error.as_ref().unwrap();
    assert_eq!(error.code, "media_ingestion_failed");
    assert!(
        error
            .message
            .as_deref()
            .is_some_and(|message| !message.is_empty()),
        "message lisible attendu : {error:?}"
    );
    assert_eq!(hub.added_count(&guild()), 0);
}

#[tokio::test]
async fn declared_size_over_the_limit_is_refused_before_any_byte() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 1).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let (status, body) = send_json(
        &app,
        create_request(
            TOKEN,
            &json!({"filename": "big.png", "size": 1024 * 1024 + 1}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        body,
        json!({
            "error": "payload_too_large",
            "message": "Le corps de la requête est trop volumineux.",
            "maxBytes": 1024 * 1024,
        })
    );
    assert!(state.uploads.is_empty());

    for (description, message) in [
        (
            json!({"filename": "a.png"}),
            "La taille du fichier est requise.",
        ),
        (
            json!({"filename": "a.png", "size": 0}),
            "Le fichier est vide.",
        ),
    ] {
        let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{description}");
        assert_eq!(body["message"], message);
    }
}

#[tokio::test]
async fn upload_rejects_missing_or_unsafe_filename() {
    let dir = TempDir::new().unwrap();
    let (app, db, _state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let (status, body) = send_json(&app, create_request(TOKEN, &json!({"size": 10}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_payload");
    assert_eq!(body["message"], "Le nom du fichier est requis.");

    for filename in ["../x.png", "\u{0}x.png", "x\\y.png"] {
        let description = json!({"filename": filename, "size": 10});
        let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{filename}");
        assert_eq!(body["error"], "invalid_payload", "{filename}");
    }
}

#[tokio::test]
async fn read_only_session_is_rejected() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::InviteReadOnly, READ_ONLY_TOKEN).await;

    let description = json!({"filename": "x.png", "size": 10});
    let (status, body) = send_json(&app, create_request(READ_ONLY_TOKEN, &description)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "read_only_session");
    assert!(state.uploads.is_empty());

    // A part is refused before its body is read.
    let polled = Arc::new(AtomicBool::new(false));
    let polled_by_stream = Arc::clone(&polled);
    let body_stream = stream::once(async move {
        polled_by_stream.store(true, Ordering::SeqCst);
        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"not read"))
    });
    let request = part_request(
        READ_ONLY_TOKEN,
        &Uuid::new_v4().to_string(),
        0,
        Body::from_stream(body_stream),
    );
    let (status, body) = send_json(&app, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "read_only_session");
    assert!(!polled.load(Ordering::SeqCst), "body must not be polled");
}

#[tokio::test]
async fn parts_accept_over_one_mib_while_json_routes_keep_the_limit() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let bytes = png_bytes(MAX_REQUEST_BODY_BYTES + 2048);
    let (status, body) = upload_parts(
        &app,
        TOKEN,
        json!({"filename": "large.png"}),
        &bytes,
        bytes.len(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    let entry = wait_finished(&state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");

    let json_body = vec![b' '; MAX_REQUEST_BODY_BYTES + 1];
    let request = Request::builder()
        .method(Method::POST)
        .uri("/overlay/media-board/items")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json_body))
        .unwrap();
    let (status, body) = send_json(&app, request).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["error"], "payload_too_large");
    assert_eq!(
        body["message"],
        "Le corps de la requête est trop volumineux."
    );
}

#[tokio::test]
async fn a_part_over_the_part_limit_is_refused_and_ends_the_upload() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 200).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let max_part = usize::try_from(super::MAX_PART_BYTES).unwrap();
    let upload_id = open_upload(
        &app,
        TOKEN,
        json!({"filename": "big.mp4", "size": max_part + 1024 * 1024}),
    )
    .await;

    let mebibyte = axum::body::Bytes::from(vec![0_u8; 1024 * 1024]);
    let pieces = max_part / (1024 * 1024) + 1;
    let body_stream =
        stream::iter((0..pieces).map(move |_| Ok::<_, std::io::Error>(mebibyte.clone())));
    let request = part_request(TOKEN, &upload_id, 0, Body::from_stream(body_stream));
    let (status, body) = send_json(&app, request).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        body,
        json!({
            "error": "part_too_large",
            "message": "Un fragment envoyé dépasse la taille maximale.",
            "maxBytes": super::MAX_PART_BYTES,
        })
    );
    assert!(state.uploads.is_empty());
    let (status, _) = send_json(&app, complete_request(TOKEN, &upload_id)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn parts_must_follow_each_other_and_fill_the_declared_size() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let description = json!({"filename": "photo.png", "size": TINY_PNG.len()});
    let upload_id = open_upload(&app, TOKEN, description.clone()).await;

    let (status, body) = send_json(
        &app,
        part_request(TOKEN, &upload_id, 0, Body::from(TINY_PNG[..20].to_vec())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["received"], 20);

    // A part sent again, or ahead of the received bytes, is refused without
    // ending the upload.
    for offset in [0, 30] {
        let (status, body) = send_json(
            &app,
            part_request(TOKEN, &upload_id, offset, Body::from(vec![1_u8; 4])),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "offset {offset}");
        assert_eq!(
            body,
            json!({
                "error": "upload_offset_mismatch",
                "message": "La position du fragment envoyé est incohérente.",
                "received": 20,
            })
        );
    }
    let request = Request::builder()
        .method(Method::PUT)
        .uri(format!("/overlay/media-board/uploads/{upload_id}/parts"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::from(vec![1_u8; 4]))
        .unwrap();
    let (status, body) = send_json(&app, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "L’offset est requis.");

    // Completing before the declared size was received ends the upload.
    let (status, body) = send_json(&app, complete_request(TOKEN, &upload_id)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "Le fichier n’a pas été reçu en totalité.");
    assert!(state.uploads.is_empty());

    // More bytes than declared end the upload too.
    let upload_id = open_upload(&app, TOKEN, description).await;
    let mut too_long = TINY_PNG.to_vec();
    too_long.push(0);
    let (status, body) = send_json(
        &app,
        part_request(TOKEN, &upload_id, 0, Body::from(too_long)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["message"],
        "La requête contient plus d’octets que la taille déclarée."
    );
    assert!(state.uploads.is_empty());
}

#[tokio::test]
async fn an_upload_belongs_to_its_client_and_can_be_cancelled() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let other_token = "5555555555555555555555555555555555555555555555555555555555555555";
    insert_client(&db, OverlaySessionMode::Normal, other_token).await;
    let upload_id = open_upload(
        &app,
        TOKEN,
        json!({"filename": "photo.png", "size": TINY_PNG.len()}),
    )
    .await;

    for request in [
        part_request(other_token, &upload_id, 0, Body::from(TINY_PNG.to_vec())),
        complete_request(other_token, &upload_id),
        cancel_request(other_token, &upload_id),
    ] {
        let (status, body) = send_json(&app, request).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "upload_not_found");
    }
    assert_eq!(state.uploads.len(), 1);

    let (status, _) = send_json(&app, cancel_request(TOKEN, &upload_id)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(state.uploads.is_empty());
    let (status, _) = send_json(
        &app,
        part_request(TOKEN, &upload_id, 0, Body::from(TINY_PNG.to_vec())),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn open_uploads_are_limited_per_client_and_expire_when_idle() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let description = json!({"filename": "photo.png", "size": 10});
    // Opening the sessions may take any time on a loaded machine: the purge
    // instants are placed from these two readings, which bound the last
    // activity of every session, never from a later `Instant::now()`.
    let first_opened = Instant::now();
    for _ in 0..super::media_upload::MAX_SESSIONS_PER_CLIENT {
        open_upload(&app, TOKEN, description.clone()).await;
    }
    let last_opened = Instant::now();
    let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"], "too_many_uploads");

    let idle = super::media_upload::IDLE_TIMEOUT;
    // No session was touched before `first_opened`: just short of
    // `IDLE_TIMEOUT` after it, none of them is idle yet.
    state
        .uploads
        .purge_idle(first_opened + idle - StdDuration::from_millis(1));
    assert_eq!(
        state.uploads.len(),
        super::media_upload::MAX_SESSIONS_PER_CLIENT
    );
    // No session was touched after `last_opened`: `IDLE_TIMEOUT` after it,
    // all of them are idle.
    state.uploads.purge_idle(last_opened + idle);
    assert!(state.uploads.is_empty());
    open_upload(&app, TOKEN, description).await;
}

/// A part whose bytes the test sends one by one.
///
/// Returns the sender of the bytes and the running request; dropping the sender
/// ends the part.
pub(super) fn open_part(
    app: &Router,
    upload_id: &str,
    offset: usize,
) -> (
    tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    tokio::task::JoinHandle<(StatusCode, Value)>,
) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let chunks = stream::poll_fn(move |context| {
        receiver
            .poll_recv(context)
            .map(|chunk| chunk.map(Ok::<_, std::io::Error>))
    });
    let request = part_request(TOKEN, upload_id, offset, Body::from_stream(chunks));
    let app = app.clone();
    let part = tokio::spawn(async move { send_json(&app, request).await });
    (sender, part)
}

/// Waits (bounded) until `condition` holds.
pub(super) async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + StdDuration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(StdDuration::from_millis(5)).await;
    }
}

/// A play can start while the upload runs: the bytes are readable at once.
#[tokio::test]
async fn received_bytes_are_readable_before_the_part_ends() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let description = json!({"filename": "photo.png", "size": TINY_PNG.len()});
    let upload_id = open_upload(&app, TOKEN, description).await;
    let file = state.uploads.file(&upload_id).expect("upload file");

    let (sender, part) = open_part(&app, &upload_id, 0);
    sender.send(TINY_PNG[..20].to_vec()).unwrap();
    wait_until("the first bytes never came", || file.received() == 20).await;
    assert_eq!(file.read_at(5, 100).await.unwrap(), &TINY_PNG[5..20]);
    assert!(!part.is_finished());
    assert!(!file.is_finished());

    sender.send(TINY_PNG[20..].to_vec()).unwrap();
    drop(sender);
    let (status, body) = part.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["received"], TINY_PNG.len());
    assert!(!file.is_finished(), "only `complete` ends the file");

    let (status, body) = send_json(&app, complete_request(TOKEN, &upload_id)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(file.is_finished());
    assert_eq!(file.failure(), None);
}

/// A cancelled upload stops at once, even in the middle of a part: what plays
/// it must not wait for bytes nobody wants any more.
#[tokio::test]
async fn a_cancelled_upload_fails_its_file_during_a_part() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let description = json!({"filename": "photo.png", "size": TINY_PNG.len()});
    let upload_id = open_upload(&app, TOKEN, description).await;
    let file = state.uploads.file(&upload_id).expect("upload file");
    let path = file.path().to_path_buf();

    let (sender, part) = open_part(&app, &upload_id, 0);
    sender.send(TINY_PNG[..20].to_vec()).unwrap();
    wait_until("the first bytes never came", || file.received() == 20).await;

    let (status, _) = send_json(&app, cancel_request(TOKEN, &upload_id)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = tokio::time::timeout(StdDuration::from_secs(10), part)
        .await
        .expect("the part outlived its upload")
        .unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "upload_not_found");
    assert!(file.failure().is_some(), "the file was not failed");
    wait_until("the received file was kept", || !path.exists()).await;
    drop(sender);
}

#[tokio::test]
async fn an_upload_cancelled_between_two_parts_fails_its_file() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let description = json!({"filename": "photo.png", "size": TINY_PNG.len()});
    let upload_id = open_upload(&app, TOKEN, description).await;
    let file = state.uploads.file(&upload_id).expect("upload file");

    let (status, _) = send_json(&app, cancel_request(TOKEN, &upload_id)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(file.failure().is_some());
    assert!(!file.path().exists(), "the received file was kept");
}

#[tokio::test]
async fn an_incomplete_upload_fails_its_file() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let description = json!({"filename": "photo.png", "size": TINY_PNG.len()});
    let upload_id = open_upload(&app, TOKEN, description).await;
    let file = state.uploads.file(&upload_id).expect("upload file");

    let (status, _) = send_json(&app, complete_request(TOKEN, &upload_id)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(file.failure().is_some());
    assert!(!file.path().exists(), "the received file was kept");
}

#[tokio::test]
async fn an_idle_upload_fails_its_file() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let description = json!({"filename": "photo.png", "size": TINY_PNG.len()});
    let upload_id = open_upload(&app, TOKEN, description).await;
    let file = state.uploads.file(&upload_id).expect("upload file");

    state
        .uploads
        .purge_idle(Instant::now() + super::media_upload::IDLE_TIMEOUT);
    assert!(file.failure().is_some());
    assert!(!file.path().exists(), "the received file was kept");
}

/// A second valid PNG: [`TINY_PNG`] followed by bytes ignored after `IEND`.
fn other_png() -> Vec<u8> {
    let mut bytes = TINY_PNG.to_vec();
    bytes.extend_from_slice(b"another picture");
    bytes
}

/// Uploads a file and waits for its ingestion; returns the finished entry.
async fn upload_and_wait(
    app: &Router,
    state: &AppState,
    client: &OverlayClient,
    description: Value,
    bytes: Vec<u8>,
) -> IngestionEntry {
    let (status, body) = upload_file(app, TOKEN, description, &bytes).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    wait_finished(state, client.id.as_uuid(), &ingestion_id).await
}

/// A board item whose media was imported from `source_url`: its identity is
/// the URL, and an edited upload will be a new content-addressed asset.
async fn insert_imported_item(
    db: &Db,
    state: &AppState,
    source_url: &str,
) -> (MediaAsset, MediaBoardItem) {
    let path = state.config.media_storage_dir.join("imported.png");
    tokio::fs::create_dir_all(&state.config.media_storage_dir)
        .await
        .unwrap();
    tokio::fs::write(&path, TINY_PNG).await.unwrap();
    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: lc_media::source::source_hash(source_url),
        source_url: source_url.to_owned(),
        source_title: None,
        kind: MediaKind::Image,
        mime: "image/png".to_owned(),
        duration_sec: None,
        duration_cs: None,
        width: Some(1),
        height: Some(1),
        is_vertical: false,
        crop: None,
        storage_path: path.to_string_lossy().into_owned(),
        size_bytes: TINY_PNG.len() as i64,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: fixed_now(),
        expires_at: fixed_now() + Duration::days(36_500),
        created_at: fixed_now(),
    };
    db.media_assets().insert(&asset).await.unwrap();
    let item = MediaBoardItem {
        id: MediaBoardItemId::new_v4(),
        guild_id: guild(),
        media_asset_id: asset.id,
        title: Some("Photo importée".to_owned()),
        message: None,
        created_by_discord_user_id: None,
        created_by_name: Some("Alice".to_owned()),
        created_at: fixed_now(),
        artwork_asset_id: None,
        artwork_on_overlay: false,
        display_duration_sec: None,
        display_scale_percent: None,
        start_offset_cs: None,
    };
    db.media_board().create(&item).await.unwrap();
    (asset, item)
}

#[tokio::test]
async fn upload_text_is_not_stored_on_the_board() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let entry = upload_and_wait(
        &app,
        &state,
        &client,
        json!({"filename": "photo.png", "title": "Ma photo", "message": "coucou"}),
        TINY_PNG.to_vec(),
    )
    .await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    assert_eq!(entry.created, Some(true));

    let items = db.media_board().list_by_guild(&guild()).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title.as_deref(), Some("Ma photo"));
    assert_eq!(items[0].message, None);
    // Nothing was played: the text did not become a job either.
    assert!(db
        .playback_jobs()
        .list_pending_by_guild(&guild())
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn replacing_an_imported_link_keeps_its_source_url() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let author = attach_member(&db, &client).await;
    let source_url = "https://example.test/photo.png";
    let (original, item) = insert_imported_item(&db, &state, source_url).await;
    db.media_board()
        .set_creator_member(item.id, author)
        .await
        .unwrap();

    let (_, body) = send_json(&app, items_request(TOKEN)).await;
    assert_eq!(body["items"][0]["media"]["edited"], false);
    assert_eq!(body["items"][0]["media"]["sourceUrl"], source_url);

    let replaced = upload_and_wait(
        &app,
        &state,
        &client,
        json!({"filename": "photo-edit.png", "replaceItemId": item.id.to_canonical()}),
        other_png(),
    )
    .await;
    assert_eq!(replaced.status, IngestionStatus::Ready, "{replaced:?}");
    assert_eq!(replaced.created, Some(false));

    let (_, body) = send_json(&app, items_request(TOKEN)).await;
    let edited = &body["items"][0];
    assert_eq!(edited["id"], item.id.to_canonical());
    assert_ne!(edited["mediaAssetId"], original.id.to_canonical());
    // The rendered picture has its own identity, but the card still points at
    // the URL it was imported from.
    assert_eq!(edited["media"]["sourceUrl"], source_url);
    assert_eq!(edited["media"]["edited"], true);
    let current = db
        .media_assets()
        .get(edited["mediaAssetId"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(current.source_hash.starts_with("upload:sha256:"));
}

#[tokio::test]
async fn upload_with_replace_item_id_replaces_the_media_of_the_item() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    attach_member(&db, &client).await;

    let first = upload_and_wait(
        &app,
        &state,
        &client,
        json!({"filename": "photo.png", "title": "Ma photo", "message": "coucou"}),
        TINY_PNG.to_vec(),
    )
    .await;
    assert_eq!(first.created, Some(true));
    let item_id = first.item_id.unwrap();
    let (_, body) = send_json(&app, items_request(TOKEN)).await;
    let original_asset = body["items"][0]["mediaAssetId"]
        .as_str()
        .unwrap()
        .to_owned();
    let created_at = body["items"][0]["createdAt"].clone();
    // The text sent with an uploaded media is not a board message.
    assert!(body["items"][0]["message"].is_null());

    // A message written on the board by hand is kept when the media changes.
    let stored = db
        .media_board()
        .get(item_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    db.media_board()
        .update(
            stored.id,
            &lc_db::BoardItemEdit {
                title: stored.title.as_deref(),
                message: Some("coucou"),
                artwork_on_overlay: None,
                display_duration_sec: None,
                display_scale_percent: None,
                start_offset_cs: None,
            },
        )
        .await
        .unwrap();

    // The edited picture replaces the media: same item, same texts.
    let description =
        json!({"filename": "photo-edit.png", "title": "Ignored", "replaceItemId": item_id});
    let replaced = upload_and_wait(&app, &state, &client, description.clone(), other_png()).await;
    assert_eq!(replaced.status, IngestionStatus::Ready, "{replaced:?}");
    assert_eq!(replaced.created, Some(false));
    assert_eq!(replaced.item_id.as_deref(), Some(item_id.as_str()));

    let messages = wait_client_messages(&hub, client.id.as_uuid(), 2).await;
    let payload = match &messages[1] {
        ServerMessage::MediaIngestion(payload) => payload,
        other => panic!("message inattendu : {other:?}"),
    };
    assert!(payload.ok);
    assert_eq!(payload.created, Some(false));
    assert_eq!(payload.item_id.as_deref(), Some(item_id.as_str()));
    assert_eq!(hub.added_count(&guild()), 1);
    assert_eq!(hub.updated_count(&guild()), 1);

    let (_, body) = send_json(&app, items_request(TOKEN)).await;
    assert_eq!(body["total"], 1);
    let item = &body["items"][0];
    assert_eq!(item["id"], item_id.as_str());
    assert_eq!(item["title"], "Ma photo");
    assert_eq!(item["message"], "coucou");
    assert_eq!(item["createdAt"], created_at);
    assert_ne!(item["mediaAssetId"], original_asset.as_str());
    assert_eq!(item["media"]["sourceUrl"], "upload:photo-edit.png");
    assert_eq!(item["media"]["edited"], false);

    // The previous asset is no longer pinned: it expires with the cache.
    let previous = db
        .media_assets()
        .get(original_asset.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(
        previous.expires_at < fixed_now() + time::Duration::days(365),
        "previous asset released: {}",
        previous.expires_at
    );
    let current = db
        .media_assets()
        .get(item["mediaAssetId"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(current.expires_at > fixed_now() + time::Duration::days(365));

    // The same bytes again: nothing to replace, no second `board.changed`.
    let same = upload_and_wait(&app, &state, &client, description, other_png()).await;
    assert_eq!(same.status, IngestionStatus::Ready);
    assert_eq!(same.created, Some(false));
    assert_eq!(same.item_id.as_deref(), Some(item_id.as_str()));
    assert_eq!(hub.updated_count(&guild()), 1);
}

#[tokio::test]
async fn replacement_upload_is_refused_for_another_kind_or_a_media_already_on_the_board() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let author = attach_member(&db, &client).await;

    let first = upload_and_wait(
        &app,
        &state,
        &client,
        json!({"filename": "a.png"}),
        TINY_PNG.to_vec(),
    )
    .await;
    let second = upload_and_wait(
        &app,
        &state,
        &client,
        json!({"filename": "b.png"}),
        other_png(),
    )
    .await;
    let second_id = second.item_id.unwrap();

    // The first picture cannot also become the second item's media.
    let description = json!({"filename": "a.png", "replaceItemId": second_id});
    let refused = upload_and_wait(&app, &state, &client, description, TINY_PNG.to_vec()).await;
    assert_eq!(refused.status, IngestionStatus::Failed);
    let error = refused.error.unwrap();
    assert_eq!(error.code, "media_ingestion_failed");
    assert!(
        error
            .message
            .as_deref()
            .unwrap()
            .contains("déjà sur le board"),
        "{error:?}"
    );

    // A video item cannot receive a picture.
    let video_path = state.config.media_storage_dir.join("clip.mp4");
    tokio::fs::write(&video_path, b"0123456789").await.unwrap();
    let video = lc_domain::MediaAsset {
        id: lc_domain::MediaAssetId::new_v4(),
        source_hash: "hash-clip".to_owned(),
        source_url: "https://example.test/clip.mp4".to_owned(),
        source_title: None,
        kind: lc_domain::MediaKind::Video,
        mime: "video/mp4".to_owned(),
        duration_sec: Some(30),
        duration_cs: Some(3000),
        width: Some(480),
        height: Some(360),
        is_vertical: false,
        crop: None,
        storage_path: video_path.to_string_lossy().into_owned(),
        size_bytes: 10,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: fixed_now(),
        expires_at: fixed_now() + time::Duration::days(36_500),
        created_at: fixed_now(),
    };
    db.media_assets().insert(&video).await.unwrap();
    let video_item = lc_domain::MediaBoardItem {
        id: lc_domain::MediaBoardItemId::new_v4(),
        guild_id: guild(),
        media_asset_id: video.id,
        title: Some("Clip".to_owned()),
        message: None,
        created_by_discord_user_id: None,
        created_by_name: Some("Alice".to_owned()),
        created_at: fixed_now(),
        artwork_asset_id: None,
        artwork_on_overlay: false,
        display_duration_sec: None,
        display_scale_percent: None,
        start_offset_cs: None,
    };
    db.media_board().create(&video_item).await.unwrap();
    db.media_board()
        .set_creator_member(video_item.id, author)
        .await
        .unwrap();
    let description = json!({"filename": "c.png", "replaceItemId": video_item.id.to_canonical()});
    let mut third = other_png();
    third.extend_from_slice(b"third");
    let refused = upload_and_wait(&app, &state, &client, description, third).await;
    assert_eq!(refused.status, IngestionStatus::Failed);
    let error = refused.error.unwrap();
    assert_eq!(error.code, "media_ingestion_failed");
    assert!(
        error.message.as_deref().unwrap().contains("même type"),
        "{error:?}"
    );
    let unchanged = db.media_board().get(video_item.id).await.unwrap().unwrap();
    assert_eq!(unchanged.media_asset_id, video.id);

    assert_eq!(hub.updated_count(&guild()), 0);
    assert_eq!(first.created, Some(true));
}

#[tokio::test]
async fn replacement_target_is_checked_when_the_upload_opens() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    for target in [Uuid::new_v4().to_string(), "not-an-id".to_owned()] {
        let description = json!({"filename": "x.png", "size": 10, "replaceItemId": target});
        let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{target}");
        assert_eq!(body["error"], "item_not_found");
    }
    assert!(state.uploads.is_empty());
}

/// « Jouer une fois » par fichier : l'envoi complet crée un job de lecture et
/// aucun item de board ; la guilde n'apprend rien.
#[tokio::test]
async fn play_once_upload_creates_a_job_and_no_item() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let description = json!({"filename": "photo.png", "title": "Ma photo", "message": "coucou", "playOnce": true});
    let (status, body) = upload_file(&app, TOKEN, description, TINY_PNG).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();

    let entry = wait_finished(&state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    assert_eq!(entry.created, Some(false));
    assert_eq!(entry.item_id, None);
    let job_id = entry.job_id.clone().expect("jobId de l'ingestion");

    // The ingested file became a playback job, carrying the message.
    let pending = db
        .playback_jobs()
        .list_pending_by_guild(&guild())
        .await
        .unwrap();
    let job = pending
        .iter()
        .find(|job| job.id.to_canonical() == job_id)
        .expect("job persisté");
    assert!(job.media_asset_id.is_some());
    assert_eq!(job.text.as_deref(), Some("coucou"));
    assert!(job.show_text);

    // No board item, no `board.changed`.
    assert!(db
        .media_board()
        .list_by_guild(&guild())
        .await
        .unwrap()
        .is_empty());
    assert_eq!(hub.added_count(&guild()), 0);
    assert_eq!(hub.updated_count(&guild()), 0);

    let messages = wait_client_messages(&hub, client.id.as_uuid(), 1).await;
    let payload = match &messages[0] {
        ServerMessage::MediaIngestion(payload) => payload,
        other => panic!("message inattendu : {other:?}"),
    };
    assert!(payload.ok);
    assert_eq!(payload.ingestion_id, ingestion_id);
    assert_eq!(payload.created, Some(false));
    assert!(payload.item_id.is_none());
    assert_eq!(payload.job_id.as_deref(), Some(job_id.as_str()));
}

/// « Jouer une fois » d'un fichier image : le temps d'affichage demandé porte
/// la durée du job de lecture.
#[tokio::test]
async fn play_once_upload_uses_the_display_time_of_an_image() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let description = json!({
        "filename": "photo.png",
        "playOnce": true,
        "displayDurationSec": 12,
    });
    let (status, body) = upload_file(&app, TOKEN, description, TINY_PNG).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();

    let entry = wait_finished(&state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    let job_id = entry.job_id.clone().expect("jobId de l'ingestion");
    let pending = db
        .playback_jobs()
        .list_pending_by_guild(&guild())
        .await
        .unwrap();
    let job = pending
        .iter()
        .find(|job| job.id.to_canonical() == job_id)
        .expect("job persisté");
    assert_eq!(job.duration_sec, 12);
    assert_eq!(job.duration_cs, Some(1200));
}

/// Le temps d'affichage d'un envoi est borné à 1..=600 s entiers et n'est
/// accepté qu'avec « Jouer une fois » : rien n'est enregistré sinon.
#[tokio::test]
async fn play_once_upload_validates_the_display_time() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    for seconds in [json!(0), json!(601), json!(1.5)] {
        let description = json!({
            "filename": "photo.png",
            "size": 10,
            "playOnce": true,
            "displayDurationSec": seconds,
        });
        let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{seconds} : {body}");
        assert_eq!(body["error"], "invalid_payload", "{seconds} : {body}");
    }
    let description = json!({
        "filename": "photo.png",
        "size": 10,
        "displayDurationSec": 12,
    });
    let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["message"],
        "La durée d’affichage n’est autorisée que pour une lecture unique."
    );
    assert!(state.uploads.is_empty());
}

/// « Jouer une fois » par fichier exige `TriggerPlayback` (403 comme les
/// autres refus), et refuse un `replaceItemId` : rien ne remplacera un item
/// d'un média qui ne rejoindra pas le board.
fn other_guild() -> GuildId {
    GuildId::parse("223456789012345678").unwrap()
}

fn lookup_request(token: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri("/overlay/media-board/uploads/lookup")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

/// Inserts a READY upload-cache asset whose bytes exist on disk.
pub(super) async fn insert_cached_upload(db: &Db, media_dir: &Path, hex: &str) -> MediaAsset {
    let path = media_dir.join(format!("cached-upload-{hex}.mp4"));
    tokio::fs::write(&path, b"cached-media").await.unwrap();
    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: format!("upload:sha256:{hex}"),
        source_url: format!("upload:sha256:{hex}"),
        source_title: None,
        kind: MediaKind::Video,
        mime: "video/mp4".to_owned(),
        duration_sec: Some(10),
        duration_cs: Some(1000),
        width: Some(640),
        height: Some(360),
        is_vertical: false,
        crop: None,
        storage_path: path.to_string_lossy().into_owned(),
        size_bytes: 12,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: fixed_now(),
        expires_at: fixed_now() + Duration::days(1),
        created_at: fixed_now(),
    };
    db.media_assets().insert(&asset).await.unwrap();
    asset
}

pub(super) async fn insert_board_item_for(db: &Db, guild_id: &GuildId, asset_id: MediaAssetId) {
    let item = MediaBoardItem {
        id: MediaBoardItemId::new_v4(),
        guild_id: guild_id.clone(),
        media_asset_id: asset_id,
        title: Some("cached".to_owned()),
        message: None,
        created_by_discord_user_id: None,
        created_by_name: None,
        created_at: fixed_now(),
        artwork_asset_id: None,
        artwork_on_overlay: false,
        display_duration_sec: None,
        display_scale_percent: None,
        start_offset_cs: None,
    };
    db.media_board().create(&item).await.unwrap();
}

#[tokio::test]
async fn upload_lookup_only_reveals_owned_or_boarded_media() {
    let dir = TempDir::new().unwrap();
    let (app, db, _state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let (status, body) = send_json(
        &app,
        lookup_request(Some(TOKEN), json!({"sha256": "a".repeat(64)})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"cached": false, "onBoard": false}));

    let hex = "b".repeat(64);
    let asset = insert_cached_upload(&db, dir.path(), &hex).await;
    let lookup = json!({"sha256": hex});
    let (status, body) = send_json(&app, lookup_request(Some(TOKEN), lookup.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"cached": false, "onBoard": false}));

    db.guild_upload_cache()
        .record(&other_guild(), &asset.source_hash, fixed_now())
        .await
        .unwrap();
    let (status, body) = send_json(&app, lookup_request(Some(TOKEN), lookup.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"cached": false, "onBoard": false}));

    db.guild_upload_cache()
        .record(&guild(), &asset.source_hash, fixed_now())
        .await
        .unwrap();
    let (status, body) = send_json(&app, lookup_request(Some(TOKEN), lookup.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"cached": true, "onBoard": false}));

    insert_board_item_for(&db, &guild(), asset.id).await;
    let (status, body) = send_json(&app, lookup_request(Some(TOKEN), lookup)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"cached": true, "onBoard": true}));

    let other_hex = "c".repeat(64);
    let other_asset = insert_cached_upload(&db, dir.path(), &other_hex).await;
    insert_board_item_for(&db, &other_guild(), other_asset.id).await;
    let (status, body) = send_json(
        &app,
        lookup_request(Some(TOKEN), json!({"sha256": other_hex})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"cached": false, "onBoard": false}));
}

#[tokio::test]
async fn upload_lookup_rejects_invalid_or_unauthorized_requests() {
    let dir = TempDir::new().unwrap();
    let (app, db, _state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    insert_client(&db, OverlaySessionMode::InviteReadOnly, READ_ONLY_TOKEN).await;

    let (status, body) =
        send_json(&app, lookup_request(Some(TOKEN), json!({"sha256": "zz"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_payload");

    let (status, body) = send_json(&app, lookup_request(Some(TOKEN), json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "Le sha256 est requis.");

    let (status, body) = send_json(
        &app,
        lookup_request(Some(READ_ONLY_TOKEN), json!({"sha256": "a".repeat(64)})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "read_only_session");

    let (status, body) = send_json(
        &app,
        lookup_request(None, json!({"sha256": "a".repeat(64)})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

#[tokio::test]
async fn upload_start_imports_a_cached_upload_without_bytes() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let hex = "d".repeat(64);
    let asset = insert_cached_upload(&db, dir.path(), &hex).await;
    db.guild_upload_cache()
        .record(&guild(), &asset.source_hash, fixed_now())
        .await
        .unwrap();

    let (status, body) = send_json(
        &app,
        create_request(
            TOKEN,
            &json!({"filename": "clip.mp4", "size": 12, "sha256": hex}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(body["uploadId"].is_null(), "{body}");
    let ingestion_id = body["ingestionId"].as_str().unwrap().to_owned();
    assert!(state.uploads.is_empty());

    let entry = wait_finished(&state, client.id.as_uuid(), &ingestion_id).await;
    assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
    let items = db.media_board().list_by_guild(&guild()).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].media_asset_id, asset.id);
}

#[tokio::test]
async fn upload_start_keeps_the_bytes_when_force_refresh_is_set() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let hex = "e".repeat(64);
    let asset = insert_cached_upload(&db, dir.path(), &hex).await;
    db.guild_upload_cache()
        .record(&guild(), &asset.source_hash, fixed_now())
        .await
        .unwrap();

    let (status, body) = send_json(
        &app,
        create_request(
            TOKEN,
            &json!({
                "filename": "clip.mp4",
                "size": 12,
                "sha256": hex,
                "forceRefresh": true,
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(body["uploadId"].as_str().is_some(), "{body}");
    assert!(body["ingestionId"].is_null(), "{body}");
    assert_eq!(state.uploads.len(), 1);
}

#[tokio::test]
async fn a_montage_upload_never_takes_the_cache_shortcut() {
    // The cache shortcut adds the cached media to the board and answers an
    // ingestion: a montage upload must stay a temporary source, so it always
    // receives the bytes, even for a file the guild already has.
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let hex = "f".repeat(64);
    let asset = insert_cached_upload(&db, dir.path(), &hex).await;
    db.guild_upload_cache()
        .record(&guild(), &asset.source_hash, fixed_now())
        .await
        .unwrap();

    let (status, body) = send_json(
        &app,
        create_request(
            TOKEN,
            &json!({
                "filename": "clip.mp4",
                "size": 12,
                "sha256": hex,
                "purpose": "montage",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(body["uploadId"].as_str().is_some(), "{body}");
    assert!(body["ingestionId"].is_null(), "{body}");
    assert_eq!(state.uploads.len(), 1);
    assert!(db
        .media_board()
        .list_by_guild(&guild())
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn a_montage_upload_requires_the_add_media_right() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let mut table = RightsTable::new();
    table.set_override(
        Surface::Overlay,
        Action::AddMedia,
        RightsRole::Member,
        false,
    );
    state.rights.replace(table);

    let description = json!({"filename": "clip.mp4", "size": 12, "purpose": "montage"});
    let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
    assert_eq!(state.uploads.len(), 0);
}

#[tokio::test]
async fn a_montage_upload_neither_plays_once_nor_replaces_an_item() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    for extra in [
        json!({"playOnce": true}),
        json!({"replaceItemId": MediaBoardItemId::new_v4().to_canonical()}),
    ] {
        let mut description = json!({"filename": "clip.mp4", "size": 12, "purpose": "montage"});
        description
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{extra}: {body}");
        assert_eq!(body["error"], "invalid_payload", "{extra}: {body}");
    }
    assert_eq!(state.uploads.len(), 0);
}

#[tokio::test]
async fn a_montage_upload_refuses_an_unsupported_extension_before_receiving_bytes() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let description = json!({"filename": "clip.ts", "size": 12, "purpose": "montage"});
    let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
    assert_eq!(body["error"], "unsupported_media");
    assert_eq!(
        body["message"],
        "Ce format ne peut pas servir dans un montage."
    );
    assert!(state.uploads.is_empty());
}

#[tokio::test]
async fn a_montage_source_is_classified_from_its_streams_not_its_extension() {
    // An audio-only file named `.mp4`: the extension would say video, the probe
    // says audio and the composition must refuse a video-track clip on it.
    let dir = TempDir::new().unwrap();
    let probe = fake_ffprobe(dir.path(), AUDIO_PROBE_JSON);
    let (app, db, _state, _hub) = harness_with_probe(&dir.path().join("media"), 4, &probe).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let (status, body) = upload_file(
        &app,
        TOKEN,
        json!({"filename": "voice.mp4", "purpose": "montage"}),
        b"ID3fake audio",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let source_id = body["sourceId"].as_str().expect("sourceId").to_owned();

    let body = json!({
        "sources": [format!("upload:{source_id}")],
        "recipe": {"clips": [
            {"source": 0, "track": "video", "startSec": 0.0, "inSec": 0.0, "outSec": 2.0}
        ]}
    });
    let (status, body) = send_json(&app, compose_request(TOKEN, body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_payload");

    // The refused request gave the source back; discard it and its directory.
    let (status, _) = send_json(&app, discard_montage_source_request(TOKEN, &source_id)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_montage_source_with_a_picture_and_a_sound_is_a_video() {
    // Named `.mp3`, but the probe finds a video stream next to the sound: the
    // picture wins, so a video-track clip on it is accepted.
    let dir = TempDir::new().unwrap();
    let probe = fake_ffprobe(
        dir.path(),
        r#"{"streams":[{"codec_type":"video","codec_name":"h264","width":320,"height":240},{"codec_type":"audio","codec_name":"aac"}],"format":{"duration":"10.0","format_name":"mov,mp4,m4a,3gp,3g2,mj2"}}"#,
    );
    let (app, db, _state, _hub) = harness_with_probe(&dir.path().join("media"), 4, &probe).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let (status, body) = upload_file(
        &app,
        TOKEN,
        json!({"filename": "clip.mp3", "purpose": "montage"}),
        b"fake video",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let source_id = body["sourceId"].as_str().expect("sourceId").to_owned();

    let body = json!({
        "sources": [format!("upload:{source_id}")],
        "recipe": {"clips": [
            {"source": 0, "track": "video", "startSec": 0.0, "inSec": 0.0, "outSec": 2.0}
        ]}
    });
    let (status, body) = send_json(&app, compose_request(TOKEN, body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

/// The montage reads the file later: it must outlive the upload.
#[tokio::test]
async fn a_montage_source_keeps_its_file_until_it_is_discarded() {
    let dir = TempDir::new().unwrap();
    let probe = fake_ffprobe(dir.path(), AUDIO_PROBE_JSON);
    let (app, db, state, _hub) = harness_with_probe(&dir.path().join("media"), 4, &probe).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let content = b"fake sound";
    let upload_id = open_upload(
        &app,
        TOKEN,
        json!({"filename": "son.mp3", "purpose": "montage", "size": content.len()}),
    )
    .await;
    let file = state.uploads.file(&upload_id).expect("upload file");
    let (status, body) = send_json(
        &app,
        part_request(TOKEN, &upload_id, 0, Body::from(content.to_vec())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send_json(&app, complete_request(TOKEN, &upload_id)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    assert_eq!(std::fs::read(file.path()).unwrap(), content);
    assert_eq!(file.failure(), None, "the file was received whole");

    let source_id = body["sourceId"].as_str().expect("sourceId");
    let (status, _) = send_json(&app, discard_montage_source_request(TOKEN, source_id)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    wait_until("the montage file was kept", || !file.path().exists()).await;
}

#[tokio::test]
async fn a_montage_upload_without_any_readable_stream_is_refused() {
    let dir = TempDir::new().unwrap();
    let probe = fake_ffprobe(dir.path(), r#"{"streams":[],"format":{}}"#);
    let (app, db, state, _hub) = harness_with_probe(&dir.path().join("media"), 4, &probe).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let (status, body) = upload_file(
        &app,
        TOKEN,
        json!({"filename": "broken.mp4", "purpose": "montage"}),
        b"not a media",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_payload");
    assert_eq!(body["message"], "Ce fichier n’a ni image ni son lisible.");
    assert!(state.uploads.is_empty());
}

#[tokio::test]
async fn a_failed_compose_gives_its_uploaded_sources_back_for_a_retry() {
    let dir = TempDir::new().unwrap();
    let probe = fake_ffprobe(dir.path(), AUDIO_PROBE_JSON);
    let (app, db, state, _hub) = harness_with_probe(&dir.path().join("media"), 4, &probe).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let (status, body) = upload_file(
        &app,
        TOKEN,
        json!({"filename": "voice.mp3", "purpose": "montage"}),
        b"ID3fake audio",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let source_id = body["sourceId"].as_str().expect("sourceId").to_owned();
    let compose_body = json!({
        "sources": [format!("upload:{source_id}")],
        "recipe": {"clips": [
            {"source": 0, "track": "audio", "startSec": 0.0, "inSec": 0.0, "outSec": 2.0}
        ]}
    });

    // The render fails (no ffmpeg in this harness); it must give the source back
    // instead of deleting it, so the retry of the same body is accepted.
    for attempt in 1..=2 {
        let (status, body) = send_json(&app, compose_request(TOKEN, compose_body.clone())).await;
        assert_eq!(status, StatusCode::ACCEPTED, "tentative {attempt} : {body}");
        let ingestion_id = body["ingestionId"]
            .as_str()
            .expect("ingestionId")
            .to_owned();
        let entry = wait_finished(&state, client.id.as_uuid(), &ingestion_id).await;
        assert_eq!(entry.status, IngestionStatus::Failed, "{entry:?}");
    }

    let (status, body) = send_json(&app, discard_montage_source_request(TOKEN, &source_id)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let (status, body) = send_json(&app, compose_request(TOKEN, compose_body)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "montage_source_not_found");
}

#[tokio::test]
async fn montage_sources_are_capped_per_guild() {
    let dir = TempDir::new().unwrap();
    let probe = fake_ffprobe(dir.path(), AUDIO_PROBE_JSON);
    let (app, db, _state, _hub) = harness_with_probe(&dir.path().join("media"), 4, &probe).await;
    let token = "6".repeat(64);
    let other_token = "7".repeat(64);
    let guild_id = GuildId::generate();
    let other_guild_id = GuildId::generate();
    insert_client_for_guild(&db, &guild_id, OverlaySessionMode::Normal, &token).await;
    insert_client_for_guild(
        &db,
        &other_guild_id,
        OverlaySessionMode::Normal,
        &other_token,
    )
    .await;

    let mut source_ids = Vec::new();
    for index in 0..super::media_upload::MAX_MONTAGE_SOURCES_PER_GUILD {
        let description = json!({
            "filename": format!("clip-{index}.mp3"),
            "purpose": "montage",
        });
        let (status, body) = upload_file(&app, &token, description, b"ID3audio").await;
        assert_eq!(status, StatusCode::CREATED, "source {index} : {body}");
        source_ids.push(body["sourceId"].as_str().expect("sourceId").to_owned());
    }

    let description = json!({"filename": "one-more.mp3", "size": 4, "purpose": "montage"});
    let (status, body) = send_json(&app, create_request(&token, &description)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"], "montage_sources_full");
    assert_eq!(
        body["message"],
        "Trop de médias importés pour des montages en cours. Termine ou ferme un montage, puis réessaie."
    );

    // Another guild has its own quota.
    let (status, body) = send_json(
        &app,
        create_request(
            &other_token,
            &json!({"filename": "other.mp3", "size": 4, "purpose": "montage"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let other_upload_id = body["uploadId"].as_str().expect("uploadId").to_owned();

    // Discarding a source frees its slot.
    let (status, _) = send_json(&app, discard_montage_source_request(&token, &source_ids[0])).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = send_json(&app, create_request(&token, &description)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let free_upload_id = body["uploadId"].as_str().expect("uploadId").to_owned();
    // That session is still open, yet it already holds the freed slot.
    let (status, body) = send_json(&app, create_request(&token, &description)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");

    for source_id in &source_ids[1..] {
        let (status, _) = send_json(&app, discard_montage_source_request(&token, source_id)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    for (token, upload_id) in [(&token, &free_upload_id), (&other_token, &other_upload_id)] {
        let (status, _) = send_json(&app, cancel_request(token, upload_id)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}

#[tokio::test]
async fn montage_sources_are_also_capped_by_declared_bytes() {
    // One MiB per file: the guild cap is four maximal uploads.
    let dir = TempDir::new().unwrap();
    let (app, db, _state, _hub) = harness(&dir.path().join("media"), 1).await;
    let token = "8".repeat(64);
    let other_token = "9".repeat(64);
    let guild_id = GuildId::generate();
    let other_guild_id = GuildId::generate();
    insert_client_for_guild(&db, &guild_id, OverlaySessionMode::Normal, &token).await;
    insert_client_for_guild(
        &db,
        &other_guild_id,
        OverlaySessionMode::Normal,
        &other_token,
    )
    .await;

    let mut upload_ids = Vec::new();
    for index in 0..4 {
        let description = json!({
            "filename": format!("clip-{index}.mp3"),
            "size": 1024 * 1024,
            "purpose": "montage",
        });
        upload_ids.push(open_upload(&app, &token, description).await);
    }

    let description = json!({"filename": "one-byte.mp3", "size": 1, "purpose": "montage"});
    let (status, body) = send_json(&app, create_request(&token, &description)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"], "montage_sources_full");

    // The same declaration fits in another guild's quota.
    let (status, body) = send_json(
        &app,
        create_request(
            &other_token,
            &json!({
                "filename": "other.mp3",
                "size": 1024 * 1024,
                "purpose": "montage",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let other_upload_id = body["uploadId"].as_str().expect("uploadId").to_owned();

    for upload_id in &upload_ids {
        let (status, _) = send_json(&app, cancel_request(&token, upload_id)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let (status, _) = send_json(&app, cancel_request(&other_token, &other_upload_id)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn play_once_upload_checks_the_right_and_refuses_a_replacement() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness(&dir.path().join("media"), 4).await;
    insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;

    let mut table = RightsTable::new();
    table.set_override(
        Surface::Overlay,
        Action::TriggerPlayback,
        RightsRole::Member,
        false,
    );
    state.rights.replace(table);
    let description = json!({"filename": "photo.png", "size": 10, "playOnce": true});
    let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
    assert!(state.uploads.is_empty());

    let mut table = RightsTable::new();
    table.set_override(
        Surface::Overlay,
        Action::TriggerPlayback,
        RightsRole::Member,
        true,
    );
    state.rights.replace(table);
    let description = json!({
        "filename": "photo.png",
        "size": 10,
        "playOnce": true,
        "replaceItemId": Uuid::new_v4().to_string(),
    });
    let (status, body) = send_json(&app, create_request(TOKEN, &description)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_payload");
    assert_eq!(
        body["message"],
        "Une lecture unique ne peut pas remplacer un item du board."
    );
    assert!(state.uploads.is_empty());
}

#[tokio::test]
#[ignore = "nécessite ffmpeg/ffprobe installés"]
async fn an_uploaded_video_is_composed_with_real_ffmpeg() {
    let dir = TempDir::new().unwrap();
    let (app, db, state, _hub) = harness_with_real_tools(&dir.path().join("media"), 16).await;
    let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
    let client_id = client.id.as_uuid();

    let sample = dir.path().join("sample.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args(["-y", "-hide_banner", "-v", "error", "-f", "lavfi", "-i"])
        .arg("testsrc=duration=4:size=320x240:rate=30")
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=4"])
        .args([
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&sample)
        .status()
        .expect("ffmpeg lancé");
    assert!(status.success());

    // Uploaded for the montage only: probed as a video, never on the board.
    let (status, body) = upload_file(
        &app,
        TOKEN,
        json!({"filename": "clip.mp4", "purpose": "montage"}),
        &std::fs::read(&sample).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let source_id = body["sourceId"].as_str().expect("sourceId").to_owned();

    // Two pieces of one edit (rendered once, 1 s each at speed 2), then a
    // plain second: 3 s on the canvas of the source.
    let edit = json!({"speed": 2.0});
    let body = json!({
        "title": "Montage réel",
        "sources": [format!("upload:{source_id}")],
        "recipe": {"clips": [
            {"source": 0, "track": "video", "startSec": 0.0, "inSec": 0.0, "outSec": 2.0, "edit": edit},
            {"source": 0, "track": "video", "startSec": 1.0, "inSec": 2.0, "outSec": 4.0, "edit": edit},
            {"source": 0, "track": "video", "startSec": 2.0, "inSec": 0.0, "outSec": 1.0}
        ]}
    });
    let (status, body) = send_json(&app, compose_request(TOKEN, body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = wait_finished(&state, client_id, body["ingestionId"].as_str().unwrap()).await;
    assert_eq!(done.status, IngestionStatus::Ready, "{done:?}");
    let item_id = done.item_id.expect("item du montage");

    let (_, items) = send_json(&app, items_request(TOKEN)).await;
    let montage = items["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == item_id.as_str())
        .expect("montage listé");
    assert_eq!(montage["title"], "Montage réel");
    assert_eq!(montage["media"]["kind"], "video");
    assert_eq!(montage["media"]["width"], 320);
    assert_eq!(montage["media"]["height"], 240);
    let duration = montage["media"]["durationSec"]
        .as_i64()
        .expect("durationSec");
    assert!(
        (3..=4).contains(&duration),
        "durationSec {duration}, attendu 3 s"
    );

    // A successful render deleted its uploaded source: it cannot be reused.
    let body = json!({
        "sources": [format!("upload:{source_id}")],
        "recipe": {"clips": [
            {"source": 0, "track": "video", "startSec": 0.0, "inSec": 0.0, "outSec": 1.0}
        ]}
    });
    let (status, body) = send_json(&app, compose_request(TOKEN, body)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "montage_source_not_found");
}
