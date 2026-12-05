//! Ce que protègent ces tests : `GET /overlay/media/{assetId}` sert un flux
//! progressif (`state.progressive`) par tranches de 64 Kio qui attendent les
//! octets manquants, honore `Range`/`HEAD` quand la taille totale est connue,
//! ignore `Range` quand elle ne l'est pas, et conserve les gardes de la route
//! (asset `PROCESSING` sans flux → `404`, liaison playback de la guilde → `403`).
//!
//! Sans ce contrat, un média encore en cours d'ingestion serait soit tronqué
//! dès la première lecture vide, soit servi sans `Content-Range`/`416`, et un
//! asset `PROCESSING` pourrait être lu sans le job de lecture qui l'autorise.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::Router;
use futures_util::StreamExt as _;
use lc_db::{Db, DbConfig};
use lc_domain::{
    FixedClock, GuildId, JobStatus, MediaAsset, MediaAssetId, MediaKind, MediaStatus,
    OverlayClient, OverlayClientId, OverlaySessionMode, PlaybackJob, PlaybackJobId,
};
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::progressive_head::ProgressiveHead;
use lc_media::transcode::AudioLevel;
use serde_json::Value;
use tempfile::TempDir;
use time::{Duration, UtcDateTime};
use tokio::sync::watch;
use tower::ServiceExt as _;

use crate::app::AppState;
use crate::config::Config;
use crate::media::normalizing::NormalizedOutcome;
use crate::media::progressive::{FinalizeInputs, ProgressiveSource, WaitingItem};
use crate::shutdown::Shutdown;

use super::auth;
use super::media::{
    known_duration_cs, parse_progressive_range, read_ready_window_stderr, start_cs_is_past_end,
    ProgressiveRange,
};
use super::media_ingestion::{finalize_route, FinalizeRoute};

/// Secret HMAC fixe des tests (jamais utilisé en production).
const MEDIA_SECRET: &str = "secret-progressive-route-test";

/// Instant figé des tests (2026-11-10T12:00:00Z).
fn fixed_now() -> UtcDateTime {
    time::macros::utc_datetime!(2026-11-10 12:00:00)
}

/// Secondes UNIX de l'horloge de test.
fn fixed_now_secs() -> u64 {
    u64::try_from(fixed_now().unix_timestamp()).expect("horodatage positif")
}

/// Guilde du client des tests.
fn guild() -> GuildId {
    GuildId::parse("123456789012345678").expect("guild id valide")
}

/// Autre guilde (un job de lecture qui ne lie pas le média au client).
fn other_guild() -> GuildId {
    GuildId::parse("987654321098765432").expect("guild id valide")
}

/// Configuration serveur minimale pointant sur un répertoire média temporaire.
fn test_config(media_dir: &Path) -> Config {
    let pairs: Vec<(String, String)> = vec![
        ("API_URL".to_owned(), "http://127.0.0.1:8099".to_owned()),
        ("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()),
        (
            "MEDIA_STORAGE_DIR".to_owned(),
            media_dir.to_string_lossy().into_owned(),
        ),
        ("MEDIA_BOARD_MAX_TOTAL_MB".to_owned(), "64".to_owned()),
    ];
    Config::from_pairs(pairs).expect("configuration de test valide")
}

/// Base mémoire + routeur complet + état (pour enregistrer un flux progressif).
async fn harness(media_dir: &Path) -> (Router, Db, AppState) {
    let db = Db::open_in_memory(&DbConfig::default())
        .await
        .expect("base en mémoire");
    let clock: Arc<dyn lc_domain::Clock> = Arc::new(FixedClock::new(fixed_now()));
    let state = AppState::new(
        Arc::new(test_config(media_dir)),
        Some(db.clone()),
        Shutdown::detached(),
    )
    .with_clock(clock);
    let app = crate::app::router(state.clone());
    (app, db, state)
}

/// Client overlay actif de la guilde indiquée.
async fn insert_client(db: &Db, guild_id: &GuildId) -> OverlayClient {
    let client = OverlayClient {
        id: OverlayClientId::new_v4(),
        guild_id: guild_id.clone(),
        label: "progressive-route-test".to_owned(),
        token_hash: auth::hash_token("progressive-route-token"),
        session_mode: OverlaySessionMode::Normal,
        default_author_name: Some("Alice".to_owned()),
        default_author_image: None,
        created_by_discord_user_id: None,
        device_hash: None,
        last_seen_at: None,
        created_at: fixed_now(),
        revoked_at: None,
    };
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client overlay");
    client
}

/// Asset `PROCESSING` : la route ne le sert que grâce au flux progressif.
async fn insert_processing_asset(db: &Db) -> MediaAsset {
    let now = fixed_now();
    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: "hash-progressive-route-test".to_owned(),
        source_url: "https://example.test/progressive.mp4".to_owned(),
        source_title: None,
        kind: MediaKind::Video,
        mime: "video/mp4".to_owned(),
        duration_sec: Some(10),
        duration_cs: Some(1_000),
        width: Some(1_280),
        height: Some(720),
        is_vertical: false,
        crop: None,
        // Aucun fichier final : le corps vient uniquement de la source.
        storage_path: String::new(),
        size_bytes: 10,
        status: MediaStatus::Processing,
        error: None,
        last_accessed_at: now,
        expires_at: now + Duration::days(1),
        created_at: now,
    };
    db.media_assets()
        .insert(&asset)
        .await
        .expect("insertion média PROCESSING");
    asset
}

/// Asset `READY` dont le fichier est déjà sur disque.
async fn insert_ready_asset(db: &Db, file: &Path) -> MediaAsset {
    insert_ready_media(db, MediaKind::Video, "video/mp4", Some(30), file).await
}

/// Asset image `READY` (sans timeline) dont le fichier est déjà sur disque.
async fn insert_ready_image(db: &Db, file: &Path) -> MediaAsset {
    insert_ready_media(db, MediaKind::Image, "image/png", None, file).await
}

/// Asset `READY` générique, dont le fichier est déjà sur disque.
async fn insert_ready_media(
    db: &Db,
    kind: MediaKind,
    mime: &str,
    duration_sec: Option<i64>,
    file: &Path,
) -> MediaAsset {
    let now = fixed_now();
    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: "hash-ready-window-route-test".to_owned(),
        source_url: "https://example.test/ready-window".to_owned(),
        source_title: None,
        kind,
        mime: mime.to_owned(),
        duration_sec,
        duration_cs: duration_sec.map(|seconds| seconds.saturating_mul(100)),
        width: Some(320),
        height: Some(180),
        is_vertical: false,
        crop: None,
        storage_path: file.to_string_lossy().into_owned(),
        size_bytes: 1,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: now,
        expires_at: now + Duration::days(1),
        created_at: now,
    };
    db.media_assets()
        .insert(&asset)
        .await
        .expect("insertion média READY");
    asset
}

/// Job de lecture `PENDING` qui lie l'asset à la guilde.
async fn insert_playback_job(db: &Db, guild_id: &GuildId, asset_id: MediaAssetId) -> PlaybackJob {
    let now = fixed_now();
    let job = PlaybackJob {
        id: PlaybackJobId::new_v4(),
        guild_id: guild_id.clone(),
        media_asset_id: Some(asset_id),
        text: None,
        show_text: false,
        author_name: None,
        author_image: None,
        duration_sec: 10,
        duration_cs: Some(1_000),
        source: lc_domain::enums::JobSource::Board,
        status: JobStatus::Pending,
        resume_offset_sec: 0,
        start_offset_cs: None,
        last_playback_state_at: None,
        submission_date: now,
        execution_date: now,
        scheduled_at: now,
        started_at: None,
        finished_at: None,
    };
    db.playback_jobs()
        .create(&job)
        .await
        .expect("insertion job de lecture");
    job
}

/// URL média signée (format protocole v2) pour le client donné.
fn signed_uri(asset: &MediaAsset, client: &OverlayClient, exp: u64) -> String {
    let signature = crate::media_url::sign(
        MEDIA_SECRET.as_bytes(),
        &asset.id.to_canonical(),
        &client.id.to_canonical(),
        exp,
    )
    .expect("signature HMAC");
    format!(
        "/overlay/media/{}?clientId={}&exp={}&sig={}",
        asset.id.to_canonical(),
        client.id.to_canonical(),
        exp,
        signature
    )
}

/// Requête vide avec `Range` optionnel.
fn get_request(uri: &str, method: Method, range: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(range) = range {
        builder = builder.header(header::RANGE, range);
    }
    builder.body(Body::empty()).expect("requête valide")
}

/// Exécute une requête et renvoie statut, en-têtes et corps brut.
async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.clone().oneshot(request).await.expect("réponse HTTP");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("corps lisible");
    (status, headers, bytes.to_vec())
}

/// Corps JSON décodé.
fn body_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("corps JSON")
}

/// Lit la prochaine tranche du corps, avec un délai qui transforme une attente
/// infinie en échec explicite.
async fn next_bytes(body: &mut axum::body::BodyDataStream) -> Vec<u8> {
    tokio::time::timeout(StdDuration::from_secs(1), body.next())
        .await
        .expect("octets libérés")
        .expect("tranche présente")
        .expect("tranche lisible")
        .to_vec()
}

/// Source progressive en mémoire dont les octets sont publiés par paliers.
struct FakeSource {
    head: ProgressiveHead,
    spool: PathBuf,
    data: Vec<u8>,
    /// Nombre d'octets publiés aux lecteurs (le spool réel fait de même).
    visible: watch::Sender<usize>,
    /// Offset à partir duquel `read_at` échoue (flux interrompu), si demandé.
    fail_at: Option<usize>,
    /// Nombre de lectures qui ont dû attendre des octets.
    waits: AtomicUsize,
}

impl FakeSource {
    /// Source qui publie les octets au rythme des appels à [`Self::release`].
    fn new(data: &[u8], total: Option<u64>) -> Arc<Self> {
        Self::with_failure(data, total, None)
    }

    /// Source qui échoue à partir de `fail_at`, après avoir servi le préfixe.
    fn with_failure(data: &[u8], total: Option<u64>, fail_at: Option<usize>) -> Arc<Self> {
        let (visible, _receiver) = watch::channel(0_usize);
        Arc::new(Self {
            head: ProgressiveHead {
                content_type: "video/mp4".to_owned(),
                total_bytes: total,
                duration_cs: Some(1_000),
                width: Some(1_280),
                height: Some(720),
                crop: None,
            },
            spool: PathBuf::from("progressive-route-test.mp4"),
            data: data.to_vec(),
            visible,
            fail_at,
            waits: AtomicUsize::new(0),
        })
    }

    /// Publie les `visible` premiers octets.
    fn release(&self, visible: usize) {
        self.visible.send_replace(visible.min(self.data.len()));
    }

    /// Publie tout le tampon (la source a fini d'écrire).
    fn release_all(&self) {
        self.release(self.data.len());
    }
}

#[async_trait]
impl ProgressiveSource for FakeSource {
    fn head(&self) -> &ProgressiveHead {
        &self.head
    }

    fn spool_path(&self) -> &Path {
        &self.spool
    }

    fn received_bytes(&self) -> u64 {
        u64::try_from(*self.visible.borrow()).unwrap_or(u64::MAX)
    }

    fn is_finished(&self) -> bool {
        *self.visible.borrow() >= self.data.len()
    }

    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        let offset = usize::try_from(offset).unwrap_or(usize::MAX);
        let fail_at = self.fail_at.unwrap_or(usize::MAX);
        if offset >= fail_at {
            return Err(MediaError::new(
                MediaErrorCode::DownloadFailed,
                "flux interrompu",
            ));
        }
        loop {
            let visible = (*self.visible.borrow()).min(self.data.len());
            if visible > offset {
                let end = offset
                    .saturating_add(max)
                    .min(visible)
                    .min(fail_at)
                    .min(self.data.len());
                return Ok(self.data[offset..end].to_vec());
            }
            if offset >= self.data.len() {
                return Ok(Vec::new());
            }
            // Le vrai spool attend le téléchargement : la lecture ne doit pas
            // rendre un corps vide, elle doit rester en attente.
            self.waits.fetch_add(1, Ordering::SeqCst);
            let mut receiver = self.visible.subscribe();
            if *receiver.borrow_and_update() > offset {
                continue;
            }
            if receiver.changed().await.is_err() {
                return Ok(Vec::new());
            }
        }
    }

    async fn finish(&self) -> MediaResult<u64> {
        Ok(u64::try_from(self.data.len()).unwrap_or(u64::MAX))
    }

    fn abort(&self) {}
}

/// Source progressive qui enregistre les `window(cs)` demandées et rend une
/// fenêtre aux octets distincts de ceux de la source.
struct WindowedSource {
    head: ProgressiveHead,
    spool: PathBuf,
    data: Vec<u8>,
    window_data: Vec<u8>,
    calls: Arc<std::sync::Mutex<Vec<u64>>>,
    window_drops: Arc<AtomicUsize>,
    fail_window: bool,
}

impl WindowedSource {
    fn new(
        duration_cs: Option<i64>,
        fail_window: bool,
    ) -> (Arc<Self>, Arc<std::sync::Mutex<Vec<u64>>>, Arc<AtomicUsize>) {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let window_drops = Arc::new(AtomicUsize::new(0));
        let source = Arc::new(Self {
            head: ProgressiveHead {
                content_type: "video/mp4".to_owned(),
                total_bytes: None,
                duration_cs,
                width: Some(1_280),
                height: Some(720),
                crop: None,
            },
            spool: PathBuf::from("progressive-window-test.mp4"),
            data: b"source-bytes".to_vec(),
            window_data: b"window-1234-bytes".to_vec(),
            calls: Arc::clone(&calls),
            window_drops: Arc::clone(&window_drops),
            fail_window,
        });
        (source, calls, window_drops)
    }
}

#[async_trait]
impl ProgressiveSource for WindowedSource {
    fn head(&self) -> &ProgressiveHead {
        &self.head
    }

    fn spool_path(&self) -> &Path {
        &self.spool
    }

    fn received_bytes(&self) -> u64 {
        u64::try_from(self.data.len()).unwrap_or(u64::MAX)
    }

    fn is_finished(&self) -> bool {
        true
    }

    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        if start >= self.data.len() {
            return Ok(Vec::new());
        }
        let end = start.saturating_add(max).min(self.data.len());
        Ok(self.data[start..end].to_vec())
    }

    async fn finish(&self) -> MediaResult<u64> {
        Ok(u64::try_from(self.data.len()).unwrap_or(u64::MAX))
    }

    fn abort(&self) {}

    async fn window(&self, start_cs: u64) -> MediaResult<Arc<dyn ProgressiveSource>> {
        self.calls
            .lock()
            .expect("verrou des appels window")
            .push(start_cs);
        if self.fail_window {
            return Err(MediaError::new(
                MediaErrorCode::TranscodeFailed,
                "aucun slot NVENC libre",
            ));
        }
        Ok(Arc::new(FakeWindow {
            head: ProgressiveHead {
                content_type: "video/mp4".to_owned(),
                total_bytes: None,
                duration_cs: self.head.duration_cs,
                width: self.head.width,
                height: self.head.height,
                crop: None,
            },
            spool: PathBuf::from("progressive-window-output.mp4"),
            data: self.window_data.clone(),
            drops: Arc::clone(&self.window_drops),
        }))
    }
}

/// Fenêtre retournée par [`WindowedSource`] ; son `Drop` prouve sa libération.
struct FakeWindow {
    head: ProgressiveHead,
    spool: PathBuf,
    data: Vec<u8>,
    drops: Arc<AtomicUsize>,
}

impl Drop for FakeWindow {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ProgressiveSource for FakeWindow {
    fn head(&self) -> &ProgressiveHead {
        &self.head
    }

    fn spool_path(&self) -> &Path {
        &self.spool
    }

    fn received_bytes(&self) -> u64 {
        u64::try_from(self.data.len()).unwrap_or(u64::MAX)
    }

    fn is_finished(&self) -> bool {
        true
    }

    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        if start >= self.data.len() {
            return Ok(Vec::new());
        }
        let end = start.saturating_add(max).min(self.data.len());
        Ok(self.data[start..end].to_vec())
    }

    async fn finish(&self) -> MediaResult<u64> {
        Ok(u64::try_from(self.data.len()).unwrap_or(u64::MAX))
    }

    fn abort(&self) {}
}

// --------------------------------------------------------------------------
// Tests unitaires de `parse_progressive_range`
// --------------------------------------------------------------------------

/// Analyse un en-tête `Range` comme le ferait la route.
fn parsed(value: &str, total: Option<u64>) -> Option<ProgressiveRange> {
    parse_progressive_range(
        &HeaderValue::from_str(value).expect("en-tête Range valide"),
        total,
    )
}

#[test]
fn range_without_total_is_ignored() {
    assert_eq!(parsed("bytes=0-", None), None);
    assert_eq!(parsed("bytes=2-5", None), None);
    assert_eq!(parsed("bytes=-5", None), None);
}

#[test]
fn open_ended_and_bounded_ranges_are_served() {
    assert_eq!(
        parsed("bytes=0-", Some(10)),
        Some(ProgressiveRange::Partial { start: 0, end: 9 })
    );
    assert_eq!(
        parsed("bytes=10-19", Some(20)),
        Some(ProgressiveRange::Partial { start: 10, end: 19 })
    );
    assert_eq!(
        parsed("bytes=0-0", Some(10)),
        Some(ProgressiveRange::Partial { start: 0, end: 0 })
    );
}

#[test]
fn end_past_total_is_clamped() {
    assert_eq!(
        parsed("bytes=5-99", Some(10)),
        Some(ProgressiveRange::Partial { start: 5, end: 9 })
    );
    assert_eq!(
        parsed("bytes=10-19", Some(15)),
        Some(ProgressiveRange::Partial { start: 10, end: 14 })
    );
}

#[test]
fn suffix_range_uses_the_tail() {
    assert_eq!(
        parsed("bytes=-5", Some(10)),
        Some(ProgressiveRange::Partial { start: 5, end: 9 })
    );
    // Une suffixe plus longue que le média démarre à zéro.
    assert_eq!(
        parsed("bytes=-20", Some(10)),
        Some(ProgressiveRange::Partial { start: 0, end: 9 })
    );
}

#[test]
fn empty_suffix_and_zero_total_are_unsatisfiable() {
    assert_eq!(
        parsed("bytes=-0", Some(10)),
        Some(ProgressiveRange::Unsatisfiable)
    );
    assert_eq!(
        parsed("bytes=-5", Some(0)),
        Some(ProgressiveRange::Unsatisfiable)
    );
    assert_eq!(
        parsed("bytes=0-", Some(0)),
        Some(ProgressiveRange::Unsatisfiable)
    );
}

#[test]
fn start_at_or_past_total_is_unsatisfiable() {
    assert_eq!(
        parsed("bytes=10-", Some(10)),
        Some(ProgressiveRange::Unsatisfiable)
    );
    assert_eq!(
        parsed("bytes=11-12", Some(10)),
        Some(ProgressiveRange::Unsatisfiable)
    );
}

#[test]
fn inverted_range_is_unsatisfiable() {
    assert_eq!(
        parsed("bytes=5-4", Some(10)),
        Some(ProgressiveRange::Unsatisfiable)
    );
}

#[test]
fn malformed_ranges_are_ignored() {
    for value in [
        "items=0-1",
        "bytes=a-b",
        "bytes=5",
        "bytes=",
        "bytes=0-1,3-4",
        "bytes=-a",
    ] {
        assert_eq!(parsed(value, Some(10)), None, "{value}");
    }
}

#[test]
fn whitespace_around_range_spec_is_tolerated() {
    assert_eq!(
        parsed(" bytes=2-5 ", Some(10)),
        Some(ProgressiveRange::Partial { start: 2, end: 5 })
    );
    assert_eq!(
        parsed("bytes= 2 - 5 ", Some(10)),
        Some(ProgressiveRange::Partial { start: 2, end: 5 })
    );
    assert_eq!(
        parsed("bytes= 2 - ", Some(10)),
        Some(ProgressiveRange::Partial { start: 2, end: 9 })
    );
    // Le préfixe, lui, reste exact.
    assert_eq!(parsed("bytes =2-5", Some(10)), None);
}

#[test]
fn partial_ranges_always_keep_start_le_end_below_total() {
    for total in 1..=64_u64 {
        let specs = [
            "bytes=0-".to_owned(),
            format!("bytes=0-{}", total - 1),
            format!("bytes={total}-"),
            "bytes=-1".to_owned(),
            format!("bytes=-{total}"),
            format!("bytes={}-{}", total / 2, total / 2 + 1),
        ];
        for spec in specs {
            if let Some(ProgressiveRange::Partial { start, end }) = parsed(&spec, Some(total)) {
                assert!(start <= end, "{spec} pour {total} octets");
                assert!(end < total, "{spec} pour {total} octets");
            }
        }
    }
}

// --------------------------------------------------------------------------
// Tests de la route progressive
// --------------------------------------------------------------------------

#[tokio::test]
async fn progressive_get_waits_for_late_bytes_and_serves_the_whole_body() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let source = FakeSource::new(b"0123456789", Some(10));
    state
        .progressive
        .insert_for_test(asset.id, guild(), source.clone(), Some(1_000))
        .await;

    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);
    let response = app
        .clone()
        .oneshot(get_request(&uri, Method::GET, None))
        .await
        .expect("réponse HTTP");
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers[header::CONTENT_LENGTH], "10");
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");

    let mut body = response.into_body().into_data_stream();
    // En-têtes déjà partis, aucun octet publié : le corps doit attendre au lieu
    // de se terminer sur une lecture vide.
    assert!(
        tokio::time::timeout(StdDuration::from_millis(100), body.next())
            .await
            .is_err(),
        "le corps s'est terminé avant la publication des octets"
    );
    assert!(
        source.waits.load(Ordering::SeqCst) > 0,
        "le corps n'a pas attendu les octets"
    );

    source.release(4);
    assert_eq!(next_bytes(&mut body).await, b"0123");
    source.release(8);
    assert_eq!(next_bytes(&mut body).await, b"4567");
    source.release_all();
    let mut tail = Vec::new();
    loop {
        match tokio::time::timeout(StdDuration::from_secs(1), body.next()).await {
            Ok(Some(Ok(chunk))) => tail.extend_from_slice(&chunk),
            Ok(Some(Err(error))) => panic!("tranche illisible : {error}"),
            Ok(None) => break,
            Err(_) => panic!("le corps n'a pas repris après publication des octets"),
        }
    }
    assert_eq!(tail, b"89");
}

#[tokio::test]
async fn progressive_range_serves_partial_content() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let source = FakeSource::new(b"0123456789", Some(10));
    source.release_all();
    state
        .progressive
        .insert_for_test(asset.id, guild(), source, Some(1_000))
        .await;

    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);
    let (status, headers, body) =
        send(&app, get_request(&uri, Method::GET, Some("bytes=2-5"))).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes 2-5/10");
    assert_eq!(headers[header::CONTENT_LENGTH], "4");
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
    assert_eq!(body, b"2345");
}

#[tokio::test]
async fn progressive_range_beyond_total_is_unsatisfiable() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let source = FakeSource::new(b"0123456789", Some(10));
    source.release_all();
    state
        .progressive
        .insert_for_test(asset.id, guild(), source, Some(1_000))
        .await;

    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);
    let (status, headers, _body) =
        send(&app, get_request(&uri, Method::GET, Some("bytes=10-14"))).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes */10");
}

#[tokio::test]
async fn progressive_head_returns_headers_without_body() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let source = FakeSource::new(b"0123456789", Some(10));
    source.release_all();
    state
        .progressive
        .insert_for_test(asset.id, guild(), source, Some(1_000))
        .await;

    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);
    let (status, headers, body) = send(&app, get_request(&uri, Method::HEAD, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(headers[header::CONTENT_LENGTH], "10");
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
}

#[tokio::test]
async fn progressive_unknown_total_has_no_content_length_and_ignores_range() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let source = FakeSource::new(b"abcdef", None);
    source.release_all();
    state
        .progressive
        .insert_for_test(asset.id, guild(), source, Some(1_000))
        .await;

    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);
    let (status, headers, body) =
        send(&app, get_request(&uri, Method::GET, Some("bytes=2-5"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key(header::CONTENT_LENGTH));
    assert!(!headers.contains_key(header::CONTENT_RANGE));
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(body, b"abcdef");
}

#[tokio::test]
async fn progressive_source_error_ends_the_body_without_panicking() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let source = FakeSource::with_failure(b"abcdef", Some(6), Some(4));
    source.release_all();
    state
        .progressive
        .insert_for_test(asset.id, guild(), source, Some(1_000))
        .await;

    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);
    let (status, headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    // Les en-têtes sont déjà partis : le préfixe est rendu, puis le corps
    // s'arrête proprement sur l'erreur de lecture.
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_LENGTH], "6");
    assert_eq!(body, b"abcd");
}

#[tokio::test]
async fn processing_asset_without_stream_is_not_found() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, _state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;

    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);
    let (status, _headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&body)["error"], "media_not_found");
}

#[tokio::test]
async fn processing_asset_without_playback_binding_is_forbidden() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    // Le job existe, mais dans une autre guilde : la liaison requise manque.
    insert_playback_job(&db, &other_guild(), asset.id).await;
    let source = FakeSource::new(b"0123456789", Some(10));
    source.release_all();
    state
        .progressive
        .insert_for_test(asset.id, guild(), source, Some(1_000))
        .await;

    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);
    let (status, _headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&body)["error"], "forbidden");
}

// --------------------------------------------------------------------------
// Fenêtres `startCs` d'un flux progressif
// --------------------------------------------------------------------------

/// Ajoute `startCs` à une URL signée existante (le paramètre n'est pas signé).
fn with_start_cs(uri: &str, start_cs: u64) -> String {
    format!("{uri}&startCs={start_cs}")
}

/// Corrompt un caractère de la signature HMAC d'une URL signée.
fn tampered_signature(uri: &str) -> String {
    let sig_start = uri.rfind("sig=").expect("signature dans l'URL") + 4;
    let mut bytes = uri.as_bytes().to_vec();
    bytes[sig_start] = if bytes[sig_start] == b'0' { b'1' } else { b'0' };
    String::from_utf8(bytes).expect("URL UTF-8")
}

/// Installe une source fenêtrée dans le registre du serveur de test.
async fn install_window_stream(state: &AppState, asset: &MediaAsset, source: Arc<WindowedSource>) {
    state
        .progressive
        .insert_for_test(asset.id, guild(), source, Some(10_000))
        .await;
}

#[tokio::test]
async fn start_cs_serves_a_window_from_the_progressive_source() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let (source, calls, _drops) = WindowedSource::new(Some(10_000), false);
    install_window_stream(&state, &asset, source).await;

    let uri = with_start_cs(&signed_uri(&asset, &client, fixed_now_secs() + 300), 1_234);
    let (status, headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(headers[header::ACCEPT_RANGES], "none");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(body, b"window-1234-bytes");
    assert_eq!(
        *calls.lock().expect("appels window"),
        vec![1_234],
        "la route doit demander exactement la fenêtre startCs"
    );
}

#[tokio::test]
async fn head_with_start_cs_opens_no_window() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let (source, calls, _drops) = WindowedSource::new(Some(10_000), false);
    install_window_stream(&state, &asset, source).await;

    let uri = with_start_cs(&signed_uri(&asset, &client, fixed_now_secs() + 300), 1_234);
    let (status, headers, body) = send(&app, get_request(&uri, Method::HEAD, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(headers[header::ACCEPT_RANGES], "none");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(body.is_empty());
    assert!(
        calls.lock().expect("appels window").is_empty(),
        "un HEAD avec startCs ne doit pas ouvrir de fenêtre"
    );
}

#[tokio::test]
async fn start_cs_zero_serves_the_source_itself() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let (source, calls, _drops) = WindowedSource::new(Some(10_000), false);
    install_window_stream(&state, &asset, source).await;

    let uri = with_start_cs(&signed_uri(&asset, &client, fixed_now_secs() + 300), 0);
    let (status, _headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"source-bytes");
    assert!(
        calls.lock().expect("appels window").is_empty(),
        "startCs=0 sert la source elle-même, sans fenêtre"
    );
}

#[tokio::test]
async fn start_cs_past_the_end_is_unsatisfiable() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let (source, calls, _drops) = WindowedSource::new(Some(1_000), false);
    install_window_stream(&state, &asset, source).await;

    let uri = with_start_cs(&signed_uri(&asset, &client, fixed_now_secs() + 300), 1_000);
    let (status, _headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(body_json(&body)["error"], "media_position_out_of_range");
    assert!(
        calls.lock().expect("appels window").is_empty(),
        "une position au-delà de la fin ne doit pas lancer de fenêtre"
    );
}

#[tokio::test]
async fn unparsable_start_cs_is_a_bad_request() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let (source, calls, _drops) = WindowedSource::new(Some(10_000), false);
    install_window_stream(&state, &asset, source).await;

    let uri = with_start_cs(&signed_uri(&asset, &client, fixed_now_secs() + 300), 0)
        .replace("startCs=0", "startCs=abc");
    let (status, _headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&body)["error"], "media_bad_position");
    assert!(calls.lock().expect("appels window").is_empty());
}

/// The title of a link is found while it plays: untitled cards take it, a typed
/// title is never replaced.
#[tokio::test]
async fn the_title_found_during_playback_reaches_untitled_items_only() {
    let dir = TempDir::new().expect("répertoire temporaire");
    let (_app, db, state) = harness(dir.path()).await;
    let asset = insert_processing_asset(&db).await;
    let (source, _calls, _drops) = WindowedSource::new(Some(1_000), false);
    install_window_stream(&state, &asset, source).await;
    let mut ids = Vec::new();
    for (guild_id, title) in [(guild(), None), (other_guild(), Some("Typed"))] {
        let item = lc_domain::MediaBoardItem {
            id: lc_domain::MediaBoardItemId::new_v4(),
            guild_id: guild_id.clone(),
            media_asset_id: asset.id,
            title: title.map(str::to_owned),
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
        db.media_board().create(&item).await.expect("item");
        assert!(
            state
                .progressive
                .register_waiter(
                    &asset.id,
                    &guild_id,
                    Some(WaitingItem {
                        id: item.id,
                        created: true,
                    }),
                )
                .await
        );
        ids.push(item.id);
    }

    super::media_ingestion::apply_progressive_title(&state, &db, asset.id, "Found").await;

    let mut titles = Vec::new();
    for id in ids {
        let item = db.media_board().get(id).await.expect("read").expect("item");
        titles.push(item.title);
    }
    assert_eq!(titles, [Some("Found".to_owned()), Some("Typed".to_owned())]);
    let row = db.media_assets().get(asset.id).await.expect("read");
    assert_eq!(row.expect("asset").source_title.as_deref(), Some("Found"));
}

#[tokio::test]
async fn the_length_of_a_media_is_the_first_known_one() {
    let dir = TempDir::new().expect("temp dir");
    let (_app, db, _state) = harness(dir.path()).await;
    let mut asset = insert_processing_asset(&db).await;
    for (duration_cs, duration_sec, expected) in [
        (Some(250), Some(9), Some(250)),
        (Some(0), Some(9), Some(900)),
        (Some(-1), Some(9), Some(900)),
        (None, Some(1), Some(100)),
        (Some(1), None, Some(1)),
        (None, Some(0), None),
        (None, Some(-1), None),
        (None, Some(i64::MAX), None),
        (None, None, None),
    ] {
        asset.duration_cs = duration_cs;
        asset.duration_sec = duration_sec;
        assert_eq!(known_duration_cs(&asset), expected, "{duration_cs:?}");
    }
    assert!(start_cs_is_past_end(10, Some(10)));
    assert!(!start_cs_is_past_end(9, Some(10)));
    assert!(!start_cs_is_past_end(9, None));
    // A length of zero says nothing.
    assert!(!start_cs_is_past_end(9, Some(0)));
}

/// The log of a failed window keeps its end, where ffmpeg says what went wrong.
#[tokio::test]
async fn the_end_of_the_log_of_a_window_is_kept() {
    for (length, kept) in [(10, 10), (4_096, 4_096), (4_097, 4_096), (9_000, 4_096)] {
        let log: Vec<u8> = (0..length).map(|index| b'a' + (index % 23) as u8).collect();
        let tail = read_ready_window_stderr(&log[..]).await;
        assert_eq!(tail.as_bytes(), &log[length - kept..], "{length} bytes");
    }
}

/// A stream outlives the end of its ingestion (readers may still be on it), but
/// a new request of a `READY` asset must get the final file, which can seek.
#[tokio::test]
async fn a_ready_asset_is_served_from_its_file_while_its_stream_lives() {
    let dir = TempDir::new().expect("répertoire temporaire");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let file = dir.path().join("final.mp4");
    std::fs::write(&file, b"final-bytes").expect("fichier final");
    let asset = insert_ready_asset(&db, &file).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let (source, calls, _drops) = WindowedSource::new(Some(3_000), false);
    install_window_stream(&state, &asset, source).await;
    let uri = signed_uri(&asset, &client, fixed_now_secs() + 60);

    let (status, headers, body) =
        send(&app, get_request(&uri, Method::GET, Some("bytes=6-10"))).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"bytes");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");

    // The start of a progressive play needs no new encode either.
    let (status, _headers, body) = send(
        &app,
        get_request(&with_start_cs(&uri, 0), Method::GET, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"final-bytes");
    assert!(calls.lock().expect("calls").is_empty());
}

/// The row of a new link starts as `application/octet-stream`: the stream knows
/// the real type.
#[tokio::test]
async fn a_stream_is_served_with_its_own_content_type() {
    let dir = TempDir::new().expect("répertoire temporaire");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    sqlx::query("UPDATE media_assets SET mime = 'application/octet-stream' WHERE id = ?")
        .bind(asset.id.to_canonical())
        .execute(db.pool())
        .await
        .expect("type provisoire");
    insert_playback_job(&db, &guild(), asset.id).await;
    let (source, _calls, _drops) = WindowedSource::new(Some(1_000), false);
    install_window_stream(&state, &asset, source).await;
    let uri = signed_uri(&asset, &client, fixed_now_secs() + 60);

    let (status, headers, _body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
}

#[tokio::test]
async fn start_cs_is_ignored_for_an_image_asset() {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join("image.png");
    tokio::fs::write(&file, b"png-bytes")
        .await
        .expect("image écrite");
    let (app, db, _state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_ready_image(&db, &file).await;
    insert_playback_job(&db, &guild(), asset.id).await;

    // Un média sans timeline ignore `startCs`, même illisible : il reste servi
    // tel quel au lieu de répondre 400.
    let uri = with_start_cs(&signed_uri(&asset, &client, fixed_now_secs() + 300), 0)
        .replace("startCs=0", "startCs=abc");
    let (status, headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(body, b"png-bytes");
}

#[tokio::test]
async fn a_refused_window_is_service_unavailable() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let (source, calls, _drops) = WindowedSource::new(Some(10_000), true);
    install_window_stream(&state, &asset, source).await;

    let uri = with_start_cs(&signed_uri(&asset, &client, fixed_now_secs() + 300), 1_234);
    let (status, headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[header::RETRY_AFTER], "1");
    assert_eq!(body_json(&body)["error"], "media_window_unavailable");
    assert_eq!(*calls.lock().expect("appels window"), vec![1_234]);
}

#[tokio::test]
async fn a_dropped_window_response_releases_the_window() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let (source, _calls, drops) = WindowedSource::new(Some(10_000), false);
    install_window_stream(&state, &asset, source).await;

    let uri = with_start_cs(&signed_uri(&asset, &client, fixed_now_secs() + 300), 1_234);
    let response = app
        .clone()
        .oneshot(get_request(&uri, Method::GET, None))
        .await
        .expect("réponse HTTP");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "la fenêtre est vivante tant que le corps l'est"
    );
    drop(response);
    tokio::task::yield_now().await;
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "abandonner le corps doit libérer la fenêtre (et arrêter sa sortie)"
    );
}

#[tokio::test]
async fn signature_still_covers_asset_and_client_only() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db, state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_processing_asset(&db).await;
    insert_playback_job(&db, &guild(), asset.id).await;
    let (source, _calls, _drops) = WindowedSource::new(Some(10_000), false);
    install_window_stream(&state, &asset, source).await;

    let valid = signed_uri(&asset, &client, fixed_now_secs() + 300);
    let (status, _headers, body) = send(
        &app,
        get_request(&with_start_cs(&valid, 1_234), Method::GET, None),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "startCs ne casse pas une URL signée"
    );
    assert_eq!(body, b"window-1234-bytes");

    let tampered = tampered_signature(&valid);
    let (plain_status, _plain_headers, plain_body) =
        send(&app, get_request(&tampered, Method::GET, None)).await;
    let (cs_status, _cs_headers, cs_body) = send(
        &app,
        get_request(&with_start_cs(&tampered, 1_234), Method::GET, None),
    )
    .await;
    assert_eq!(plain_status, StatusCode::FORBIDDEN);
    assert_eq!(cs_status, plain_status);
    assert_eq!(cs_body, plain_body);
    assert_eq!(
        body_json(&cs_body)["error"],
        "media_url_invalid",
        "la signature ne couvre que assetId|clientId|exp"
    );
}

/// Génère un MP4 de 30 s (testsrc + sine, H.264/AAC) avec un GOP de 250 images
/// à 25 fps, comme la production : une keyframe toutes les 10 s. Une fenêtre
/// copiée démarrerait donc à 10 s au lieu de 12,34 s.
async fn make_ready_window_source(path: &Path) {
    let config = lc_media::config::MediaConfig::default();
    let output = tokio::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-hide_banner",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=30",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=30:sample_rate=48000",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "250",
            "-keyint_min",
            "250",
            "-sc_threshold",
            "0",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-movflags",
            "+faststart",
            path.to_str().expect("chemin UTF-8"),
        ])
        .output()
        .await
        .expect("ffmpeg s'exécute");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Génère un MP3 de 30 s (sinus) pour une fenêtre audio exacte sans GPU.
async fn make_ready_audio_source(path: &Path) {
    let config = lc_media::config::MediaConfig::default();
    let output = tokio::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-hide_banner",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=30:sample_rate=48000",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "192k",
            path.to_str().expect("chemin UTF-8"),
        ])
        .output()
        .await
        .expect("ffmpeg s'exécute");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg/ffprobe installés"]
async fn start_cs_on_a_ready_asset_starts_exactly_there() {
    let dir = TempDir::new().expect("tempdir");
    let config = lc_media::config::MediaConfig::default();
    if !lc_media::transcode::has_nvenc(&config.tools.ffmpeg, config.download.timeout).await {
        println!("NVENC absent: skipped");
        return;
    }
    let source_file = dir.path().join("ready-window-source.mp4");
    make_ready_window_source(&source_file).await;

    let (app, db, _state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset = insert_ready_asset(&db, &source_file).await;
    insert_playback_job(&db, &guild(), asset.id).await;

    let uri = with_start_cs(&signed_uri(&asset, &client, fixed_now_secs() + 300), 1_234);
    let (status, headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(headers[header::ACCEPT_RANGES], "none");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(!headers.contains_key(header::CONTENT_LENGTH));

    let window_file = dir.path().join("ready-window-output.mp4");
    tokio::fs::write(&window_file, &body)
        .await
        .expect("fenêtre écrite");
    let probed = lc_media::probe::probe(
        &config.tools.ffprobe,
        &window_file,
        StdDuration::from_secs(30),
    )
    .await
    .expect("ffprobe lit la fenêtre");
    let duration = probed.duration_sec.expect("durée de la fenêtre");
    // `-ss` avant `-i` recale les timestamps de sortie à zéro (pas de
    // `-copyts`) : `start_time` ne prouverait rien ici. Le réencodage NVENC
    // décode depuis la keyframe puis jette jusqu'à 12,34 s exactement ; la
    // durée restante vaut donc 30 s - 12,34 s, à 0,3 s près (un GOP de 250
    // images ferait démarrer une copie à 10 s, soit ~20,08 s).
    assert!(
        (duration - (30.0 - 12.34)).abs() <= 0.3,
        "durée de la fenêtre {duration}, attendue ~17,66 s"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg/ffprobe installés"]
async fn start_cs_on_a_ready_audio_starts_exactly_there() {
    let dir = TempDir::new().expect("tempdir");
    let config = lc_media::config::MediaConfig::default();
    let source_file = dir.path().join("ready-window-source.mp3");
    make_ready_audio_source(&source_file).await;

    let (app, db, _state) = harness(dir.path()).await;
    let client = insert_client(&db, &guild()).await;
    let asset =
        insert_ready_media(&db, MediaKind::Audio, "audio/mpeg", Some(30), &source_file).await;
    insert_playback_job(&db, &guild(), asset.id).await;

    let uri = with_start_cs(&signed_uri(&asset, &client, fixed_now_secs() + 300), 1_234);
    let (status, headers, body) = send(&app, get_request(&uri, Method::GET, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "audio/mpeg");
    assert_eq!(headers[header::ACCEPT_RANGES], "none");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(!headers.contains_key(header::CONTENT_LENGTH));

    let window_file = dir.path().join("ready-window-output.mp3");
    tokio::fs::write(&window_file, &body)
        .await
        .expect("fenêtre écrite");
    let probed = lc_media::probe::probe(
        &config.tools.ffprobe,
        &window_file,
        StdDuration::from_secs(30),
    )
    .await
    .expect("ffprobe lit la fenêtre");
    let duration = probed.duration_sec.expect("durée de la fenêtre");
    // L'audio est toujours réencodé (MP3) : le seek fichier est exact, sans
    // dépendre des keyframes vidéo ni de NVENC.
    assert!(
        (duration - (30.0 - 12.34)).abs() <= 0.3,
        "durée de la fenêtre audio {duration}, attendue ~17,66 s"
    );
}

// --------------------------------------------------------------------------
// Fin d'un flux normalisé : finalisation au lieu d'une renormalisation
// --------------------------------------------------------------------------

/// Entrées de finalisation d'une source de test (reconstruites à chaque appel).
struct FakeFinalize {
    output: PathBuf,
    main: PathBuf,
    audio: Option<PathBuf>,
}

impl FakeFinalize {
    fn new() -> Self {
        Self {
            output: PathBuf::from("normalized.mp4"),
            main: PathBuf::from("main.mp4"),
            audio: Some(PathBuf::from("audio.m4a")),
        }
    }

    fn to_inputs(&self) -> FinalizeInputs {
        FinalizeInputs {
            output: self.output.clone(),
            main: self.main.clone(),
            audio: self.audio.clone(),
        }
    }
}

/// Source dont la fin expose (ou non) les entrées de finalisation.
struct FinalizingSource {
    head: ProgressiveHead,
    inputs: Option<FakeFinalize>,
    outcome: Option<NormalizedOutcome>,
}

impl FinalizingSource {
    fn new(inputs: Option<FakeFinalize>, outcome: Option<NormalizedOutcome>) -> Self {
        Self {
            head: ProgressiveHead {
                content_type: "video/mp4".to_owned(),
                total_bytes: None,
                duration_cs: Some(1_000),
                width: Some(1_280),
                height: Some(720),
                crop: None,
            },
            inputs,
            outcome,
        }
    }
}

#[async_trait]
impl ProgressiveSource for FinalizingSource {
    fn head(&self) -> &ProgressiveHead {
        &self.head
    }

    fn spool_path(&self) -> &Path {
        Path::new("progressive-finalize-route.mp4")
    }

    fn received_bytes(&self) -> u64 {
        0
    }

    fn is_finished(&self) -> bool {
        true
    }

    async fn read_at(&self, _offset: u64, _max: usize) -> MediaResult<Vec<u8>> {
        Ok(Vec::new())
    }

    async fn finish(&self) -> MediaResult<u64> {
        Ok(0)
    }

    fn abort(&self) {}

    fn outcome(&self) -> Option<NormalizedOutcome> {
        self.outcome.clone()
    }

    fn finalize_inputs(&self) -> Option<FinalizeInputs> {
        self.inputs.as_ref().map(FakeFinalize::to_inputs)
    }
}

fn finalize_inputs() -> FakeFinalize {
    FakeFinalize::new()
}

fn exact_outcome() -> NormalizedOutcome {
    NormalizedOutcome::Exact {
        level: AudioLevel::Keep,
    }
}

// Ce que protège ce test : une source qui expose ses entrées de finalisation
// et son verdict Exact va vers `finalize_progressive` (stockage du fichier
// déjà normalisé) au lieu de renormaliser tout le spool.
#[test]
fn a_normalized_stream_is_finalized_instead_of_normalized_again() {
    let source = FinalizingSource::new(Some(finalize_inputs()), Some(exact_outcome()));
    match finalize_route(&source) {
        FinalizeRoute::Normalized { inputs, outcome } => {
            assert_eq!(inputs.output, PathBuf::from("normalized.mp4"));
            assert_eq!(inputs.main, PathBuf::from("main.mp4"));
            assert_eq!(inputs.audio, Some(PathBuf::from("audio.m4a")));
            assert!(matches!(
                outcome,
                NormalizedOutcome::Exact {
                    level: AudioLevel::Keep
                }
            ));
        }
        FinalizeRoute::FullIngestion => {
            panic!("un flux déjà normalisé ne doit pas être renormalisé")
        }
    }
}

// Ce que protège ce test : il faut les deux informations ; une source qui n'en
// expose qu'une (ou aucune) garde la normalisation complète du spool.
#[test]
fn a_source_without_finalization_inputs_keeps_the_full_ingestion() {
    for (inputs, outcome) in [
        (None, Some(exact_outcome())),
        (Some(finalize_inputs()), None),
        (None, None),
    ] {
        let source = FinalizingSource::new(inputs, outcome);
        assert!(
            matches!(finalize_route(&source), FinalizeRoute::FullIngestion),
            "sans les deux entrées, la fin doit renormaliser le spool"
        );
    }
}
