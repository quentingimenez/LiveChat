//! `/ingest` links play while they are converted (progressive stream).
//!
//! The route's source guard resolves the host, so routed links use a public
//! IP literal (the fake opener never connects). The fallback tests hand an
//! unresolvable `.invalid` link straight to the task instead.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use lc_db::{Db, DbConfig};
use lc_domain::entities::{GuildMember, IngestClient, PlaybackJob};
use lc_domain::ids::{GuildId, GuildMemberId, IngestClientId, PlaybackJobId};
use lc_domain::{
    FixedClock, GuildRole, MediaAsset, MediaAssetId, MediaBoardItem, MediaBoardItemId, MediaKind,
    MediaStatus,
};
use lc_media::source::MediaSource;
use serde_json::{json, Value};
use tempfile::TempDir;
use time::UtcDateTime;
use tokio::sync::Semaphore;
use tower::ServiceExt as _;

use crate::app::AppState;
use crate::config::Config;
use crate::media::progressive_fake::{ProgressivePlan, TestProgressiveOpener};
use crate::media::tokens::hash_ingest_token;
use crate::shutdown::Shutdown;

use super::task::{IngestSource, IngestTask};
use super::test_support::wait_ingestion;

const GUILD: &str = "123456789012345678";
const TOKEN: &str = "token-de-test-ingestion-progressive";

fn fixed_now() -> UtcDateTime {
    time::macros::utc_datetime!(2026-11-10 12:00:00)
}

fn guild() -> GuildId {
    GuildId::parse(GUILD).unwrap()
}

fn test_config(media_dir: &Path) -> Config {
    let pairs = vec![
        ("API_URL".to_owned(), "http://127.0.0.1:8099".to_owned()),
        (
            "MEDIA_URL_SECRET".to_owned(),
            "secret-test-ingest-progressive".to_owned(),
        ),
        (
            "MEDIA_STORAGE_DIR".to_owned(),
            media_dir.to_string_lossy().into_owned(),
        ),
        ("MEDIA_BOARD_MAX_TOTAL_MB".to_owned(), "64".to_owned()),
    ];
    Config::from_pairs(pairs).unwrap()
}

struct Harness {
    app: Router,
    state: AppState,
    db: Db,
    client: IngestClient,
    _media: TempDir,
}

impl Harness {
    async fn build(plan: &Arc<ProgressivePlan>) -> Self {
        let media = TempDir::new().unwrap();
        let media_dir = media.path().join("media");
        std::fs::create_dir_all(&media_dir).unwrap();
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        let clock = Arc::new(FixedClock::new(fixed_now()));
        let state = AppState::new(
            Arc::new(test_config(&media_dir)),
            Some(db.clone()),
            Shutdown::detached(),
        )
        .with_clock(clock)
        .with_progressive_opener(Arc::new(TestProgressiveOpener {
            plan: Arc::clone(plan),
        }));
        let app = super::router().with_state(state.clone());
        let client = insert_client(&db).await;
        Self {
            app,
            state,
            db,
            client,
            _media: media,
        }
    }
}

/// The member « Alice » (discord id 42) and her ingest client.
async fn insert_client(db: &Db) -> IngestClient {
    let now = fixed_now();
    let member = GuildMember {
        id: GuildMemberId::new_v4(),
        guild_id: guild(),
        display_name: "Alice".into(),
        avatar: None,
        role: GuildRole::Member,
        created_at: now,
        removed_at: None,
        discord_user_id: Some("42".to_owned()),
        profile_custom: false,
        discord_synced_at: None,
    };
    db.guild_members().create(&member).await.unwrap();
    let client = IngestClient {
        id: IngestClientId::new_v4(),
        guild_id: guild(),
        label: "Extension-Test".into(),
        token_hash: hash_ingest_token(TOKEN),
        default_author_name: "LiveChat Extension".into(),
        default_author_image: None,
        created_by_discord_user_id: "42".into(),
        last_seen_at: None,
        created_at: now,
        revoked_at: None,
    };
    db.ingest_clients().create(&client).await.unwrap();
    client
}

impl Harness {
    /// `POST /ingest`, `202` expected; returns the final ingestion state.
    async fn ingest(&self, body: Value) -> Value {
        let request = Request::builder()
            .method("POST")
            .uri("/ingest")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {TOKEN}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let accepted: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        wait_ingestion(&self.app, TOKEN, &accepted).await
    }

    /// Hands a link straight to the background task, past the route's source
    /// guard: an unresolvable `.invalid` host then makes the full ingestion
    /// fail without network.
    async fn accept_link(&self, url: &str, force_refresh: bool) -> Value {
        let service = crate::media::MediaService::for_state(&self.state).unwrap();
        let task = IngestTask {
            client: self.client.clone(),
            source: IngestSource::Link {
                url: Some(url.to_owned()),
                media: None,
                force_refresh,
            },
            job_text: None,
            title: None,
            show_text: false,
            author_name: "Alice".to_owned(),
            author_image: None,
            duration_sec: None,
            offset_cs: None,
            save_to_board: false,
        };
        let response = super::task::accept(&self.state, service, task);
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let accepted: Value = serde_json::from_slice(&bytes).unwrap();
        wait_ingestion(&self.app, TOKEN, &accepted).await
    }

    async fn job(&self, done: &Value) -> PlaybackJob {
        let id = PlaybackJobId::parse(done["jobId"].as_str().expect("jobId")).unwrap();
        self.db
            .playback_jobs()
            .get(id)
            .await
            .unwrap()
            .expect("job persisté")
    }

    async fn asset(&self, raw: &str) -> Option<MediaAsset> {
        let source = MediaSource::from_raw(raw).unwrap();
        self.db
            .media_assets()
            .get_by_source_hash(&source.source_hash)
            .await
            .unwrap()
    }

    /// Bounded wait for the asset of `raw` to reach `status`.
    async fn wait_asset_status(&self, raw: &str, status: MediaStatus) -> MediaAsset {
        let deadline = Instant::now() + StdDuration::from_secs(10);
        loop {
            if let Some(asset) = self.asset(raw).await {
                if asset.status == status {
                    return asset;
                }
            }
            assert!(
                Instant::now() < deadline,
                "l'asset de {raw} n'atteint pas {status:?}"
            );
            tokio::time::sleep(StdDuration::from_millis(5)).await;
        }
    }

    /// Bounded wait for the stream of `asset_id` to leave the registry: it
    /// does once its cards are settled, or once it is abandoned.
    async fn wait_stream_inactive(&self, asset_id: &MediaAssetId) {
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while self.state.progressive.is_active(asset_id).await {
            assert!(Instant::now() < deadline, "le flux reste actif");
            tokio::time::sleep(StdDuration::from_millis(5)).await;
        }
    }

    /// Makes every insert into `table` fail.
    async fn fail_inserts_into(&self, table: &str) {
        sqlx::query(&format!(
            "CREATE TRIGGER fail_{table}_insert \
               BEFORE INSERT ON {table} \
             BEGIN SELECT RAISE(ABORT, '{table} boom'); END"
        ))
        .execute(self.db.pool())
        .await
        .unwrap();
    }

    /// Row left by an earlier failed ingestion of `url`, and its card: the
    /// stream reuses the row, so its add finds the card already there.
    async fn insert_failed_asset_with_card(&self, url: &str) -> (MediaAssetId, MediaBoardItemId) {
        let asset_id = MediaAssetId::new_v4();
        let source = MediaSource::from_raw(url).unwrap();
        self.db
            .media_assets()
            .insert(&MediaAsset {
                id: asset_id,
                source_hash: source.source_hash,
                source_url: url.to_owned(),
                source_title: None,
                kind: MediaKind::Video,
                mime: "video/mp4".to_owned(),
                duration_sec: Some(10),
                duration_cs: Some(1_000),
                width: None,
                height: None,
                is_vertical: false,
                crop: None,
                storage_path: "media/older.mp4".to_owned(),
                size_bytes: 10,
                status: MediaStatus::Failed,
                error: None,
                last_accessed_at: fixed_now(),
                expires_at: fixed_now() + time::Duration::days(1),
                created_at: fixed_now(),
            })
            .await
            .unwrap();
        let item_id = MediaBoardItemId::new_v4();
        self.db
            .media_board()
            .create(&MediaBoardItem {
                id: item_id,
                guild_id: guild(),
                media_asset_id: asset_id,
                title: Some("older".to_owned()),
                message: None,
                created_by_discord_user_id: Some("42".to_owned()),
                created_by_name: Some("Alice".to_owned()),
                created_at: fixed_now(),
                artwork_asset_id: None,
                artwork_on_overlay: false,
                display_duration_sec: None,
                display_scale_percent: None,
                start_offset_cs: None,
            })
            .await
            .unwrap();
        (asset_id, item_id)
    }

    /// The stream of `url` was abandoned: out of the registry, its row
    /// `FAILED`, its source cut.
    async fn assert_abandoned(&self, plan: &ProgressivePlan, url: &str) {
        let asset_id = self.asset(url).await.expect("asset du flux").id;
        self.wait_stream_inactive(&asset_id).await;
        self.wait_asset_status(url, MediaStatus::Failed).await;
        let aborted = plan.aborted_flags();
        assert_eq!(aborted.len(), 1);
        assert!(aborted[0].load(Ordering::SeqCst), "la source reste ouverte");
        assert!(!plan.finish_started());
    }
}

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

fn item_id(done: &Value) -> MediaBoardItemId {
    MediaBoardItemId::parse(done["itemId"].as_str().expect("itemId")).unwrap()
}

/// The job is created as soon as the stream opens: it plays while the media is
/// converted, and the end of the stream makes the media `READY`.
#[tokio::test]
async fn a_sent_link_plays_while_its_stream_runs() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(ProgressivePlan::success().with_finish_gate(Arc::clone(&gate)));
    let harness = Harness::build(&plan).await;
    let url = "https://93.184.215.14/ingest-plays.mp4";

    let done = harness.ingest(json!({ "url": url })).await;
    assert_eq!(done["status"], "ready", "{done}");
    let job = harness.job(&done).await;
    let asset = harness.asset(url).await.expect("asset du flux");
    assert_eq!(job.media_asset_id, Some(asset.id));
    assert_eq!(asset.status, MediaStatus::Processing);
    assert_eq!(job.duration_cs, Some(4_200), "{job:?}");

    wait_finish_started(&plan).await;
    gate.add_permits(1);
    harness.wait_asset_status(url, MediaStatus::Ready).await;
    assert_eq!(plan.opens(), 1);
}

/// A link saved to the board gets its card at once; the end of the stream
/// keeps it and pins its media.
#[tokio::test]
async fn a_link_saved_to_the_board_keeps_its_card() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(ProgressivePlan::success().with_finish_gate(Arc::clone(&gate)));
    let harness = Harness::build(&plan).await;
    let url = "https://93.184.215.14/ingest-board.mp4";

    let done = harness
        .ingest(json!({ "url": url, "saveToBoard": true }))
        .await;
    assert_eq!(done["status"], "ready", "{done}");
    let item_id = item_id(&done);
    let item = harness.db.media_board().get(item_id).await.unwrap();
    let item = item.expect("carte créée pendant le flux");
    let asset = harness.asset(url).await.expect("asset du flux");
    assert_eq!(item.media_asset_id, asset.id);
    assert_eq!(asset.status, MediaStatus::Processing);

    wait_finish_started(&plan).await;
    gate.add_permits(1);
    let asset = harness.wait_asset_status(url, MediaStatus::Ready).await;
    let deadline = Instant::now() + StdDuration::from_secs(10);
    // The pin is applied right after the status, by the end of the stream.
    while harness.asset(url).await.unwrap().expires_at
        != crate::media::assets::pinned_expiry(fixed_now())
    {
        assert!(Instant::now() < deadline, "asset jamais épinglé: {asset:?}");
        tokio::time::sleep(StdDuration::from_millis(5)).await;
    }
    assert!(harness
        .db
        .media_board()
        .get(item_id)
        .await
        .unwrap()
        .is_some());
}

/// A card created for a stream goes with it when the stream fails.
#[tokio::test]
async fn a_saved_card_goes_with_a_failed_stream() {
    let plan = Arc::new(ProgressivePlan::failing_finish("flux interrompu"));
    let harness = Harness::build(&plan).await;
    let url = "https://93.184.215.14/ingest-board-failure.mp4";

    let done = harness
        .ingest(json!({ "url": url, "saveToBoard": true }))
        .await;
    assert_eq!(done["status"], "ready", "{done}");
    let item_id = item_id(&done);

    harness.wait_asset_status(url, MediaStatus::Failed).await;
    let deadline = Instant::now() + StdDuration::from_secs(10);
    while harness
        .db
        .media_board()
        .get(item_id)
        .await
        .unwrap()
        .is_some()
    {
        assert!(Instant::now() < deadline, "la carte reste au board");
        tokio::time::sleep(StdDuration::from_millis(5)).await;
    }
}

/// A stream the opener refuses falls back to the full ingestion, whose row
/// says it failed.
#[tokio::test]
async fn a_refused_stream_falls_back_to_the_full_ingestion() {
    let plan = Arc::new(ProgressivePlan::failing_open());
    let harness = Harness::build(&plan).await;
    let url = "https://example.invalid/ingest-fallback.mp4";

    let done = harness.accept_link(url, false).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(plan.opens(), 1);
    let asset = harness
        .asset(url)
        .await
        .expect("ligne de l'ingestion complète");
    assert_eq!(asset.status, MediaStatus::Failed);
}

/// `forceRefresh` always runs the full ingestion.
#[tokio::test]
async fn force_refresh_never_opens_a_stream() {
    let plan = Arc::new(ProgressivePlan::success());
    let harness = Harness::build(&plan).await;
    let url = "https://example.invalid/ingest-refresh.mp4";

    let done = harness.accept_link(url, true).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(plan.opens(), 0);
}

/// Nothing holds a stream whose job could not be written: it is abandoned.
#[tokio::test]
async fn a_job_that_cannot_be_written_abandons_its_stream() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(ProgressivePlan::success().with_finish_gate(Arc::clone(&gate)));
    let harness = Harness::build(&plan).await;
    harness.fail_inserts_into("playback_jobs").await;
    let url = "https://93.184.215.14/ingest-job-boom.mp4";

    let done = harness.ingest(json!({ "url": url })).await;
    assert_eq!(done["status"], "failed", "{done}");
    harness.assert_abandoned(&plan, url).await;
}

/// Nothing holds a stream whose card could not be written: it is abandoned.
#[tokio::test]
async fn a_card_that_cannot_be_written_abandons_its_stream() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(ProgressivePlan::success().with_finish_gate(Arc::clone(&gate)));
    let harness = Harness::build(&plan).await;
    harness.fail_inserts_into("media_board_items").await;
    let url = "https://93.184.215.14/ingest-card-boom.mp4";

    let done = harness
        .ingest(json!({ "url": url, "saveToBoard": true }))
        .await;
    assert_eq!(done["status"], "failed", "{done}");
    harness.assert_abandoned(&plan, url).await;
}

/// Sending again a link whose card is already on the board: a failed stream
/// leaves that card, as a failed download would.
#[tokio::test]
async fn an_older_card_survives_a_failed_stream() {
    let plan = Arc::new(ProgressivePlan::failing_finish("flux interrompu"));
    let harness = Harness::build(&plan).await;
    let url = "https://93.184.215.14/ingest-older-card.mp4";
    let (older, older_item) = harness.insert_failed_asset_with_card(url).await;

    let done = harness
        .ingest(json!({ "url": url, "saveToBoard": true }))
        .await;
    assert_eq!(done["status"], "ready", "{done}");
    assert_eq!(item_id(&done), older_item);
    harness.wait_stream_inactive(&older).await;

    assert_eq!(plan.opens(), 1);
    let asset = harness.asset(url).await.expect("asset du flux");
    assert_eq!(asset.id, older, "the stream reuses the row");
    assert_eq!(asset.status, MediaStatus::Failed);
    let item = harness.db.media_board().get(older_item).await.unwrap();
    assert!(item.is_some(), "the older card is gone");
}

/// A second submission of a running link joins its stream; the stream ends
/// once for both.
#[tokio::test]
async fn two_submissions_of_the_same_link_open_one_stream() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(ProgressivePlan::success().with_finish_gate(Arc::clone(&gate)));
    let harness = Harness::build(&plan).await;
    let url = "https://93.184.215.14/ingest-twice.mp4";

    let first = harness.ingest(json!({ "url": url })).await;
    let second = harness.ingest(json!({ "url": url })).await;
    assert_eq!(first["status"], "ready", "{first}");
    assert_eq!(second["status"], "ready", "{second}");
    let first = harness.job(&first).await;
    let second = harness.job(&second).await;
    assert!(first.media_asset_id.is_some());
    assert_eq!(first.media_asset_id, second.media_asset_id);
    assert_ne!(first.id, second.id);
    assert_eq!(plan.opens(), 1);

    wait_finish_started(&plan).await;
    gate.add_permits(1);
    harness.wait_asset_status(url, MediaStatus::Ready).await;
    assert_eq!(plan.opens(), 1);
}

/// A second submission that joins a running stream and then fails leaves the
/// stream of the first one running.
#[tokio::test]
async fn a_failed_second_submission_keeps_the_first_stream() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(ProgressivePlan::success().with_finish_gate(Arc::clone(&gate)));
    let harness = Harness::build(&plan).await;
    let url = "https://93.184.215.14/ingest-second-fails.mp4";

    let first = harness.ingest(json!({ "url": url })).await;
    assert_eq!(first["status"], "ready", "{first}");
    harness.fail_inserts_into("playback_jobs").await;
    let second = harness.ingest(json!({ "url": url })).await;
    assert_eq!(second["status"], "failed", "{second}");

    wait_finish_started(&plan).await;
    gate.add_permits(1);
    harness.wait_asset_status(url, MediaStatus::Ready).await;
    assert_eq!(plan.opens(), 1);
    assert!(!plan.aborted_flags()[0].load(Ordering::SeqCst));
    harness.job(&first).await;
}

/// `media` wins over `url`: the stream reads the media.
#[tokio::test]
async fn the_stream_reads_media_before_url() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(ProgressivePlan::success().with_finish_gate(Arc::clone(&gate)));
    let harness = Harness::build(&plan).await;
    let page = "https://example.invalid/ingest-page";
    let media = "https://93.184.215.14/ingest-media.mp4";

    let done = harness.ingest(json!({ "url": page, "media": media })).await;
    assert_eq!(done["status"], "ready", "{done}");
    let job = harness.job(&done).await;
    let asset = harness.asset(media).await.expect("asset du média");
    assert_eq!(job.media_asset_id, Some(asset.id));
    assert_eq!(plan.opens(), 1);
    gate.add_permits(1);
}
