//! What one text message costs in SQL, and when the client heartbeat is
//! written.
//!
//! Both are invisible in the responses: only the statements sent to SQLite and
//! the stored `last_seen_at` tell them apart.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use lc_db::{Db, DbConfig};
use lc_domain::entities::{GuildMember, IngestClient};
use lc_domain::ids::{GuildId, GuildMemberId, IngestClientId};
use lc_domain::{FixedClock, GuildRole};
use lc_playback::{PlaybackConfig, PlaybackEngine, PlaybackSink};
use lc_protocol::{PausePayload, PlayPayload, StopPayload};
use serde_json::{json, Value};
use time::{Duration, UtcDateTime};
use tower::ServiceExt as _;

use crate::app::AppState;
use crate::config::Config;
use crate::media::tokens::hash_ingest_token;
use crate::shutdown::Shutdown;
use crate::test_sql::SqlProbe;

const GUILD: &str = "123456789012345678";
const TOKEN: &str = "token-de-test-sql";
const TOUCH_SQL: &str = "UPDATE ingest_clients SET last_seen_at";

fn start() -> UtcDateTime {
    time::macros::utc_datetime!(2026-11-10 12:00:00)
}

fn guild() -> GuildId {
    GuildId::parse(GUILD).unwrap()
}

/// One overlay is always connected, so a dispatched job stays `PLAYING`.
struct OneOverlay;

impl PlaybackSink for OneOverlay {
    async fn on_play(&self, _guild_id: &GuildId, _payload: PlayPayload) -> usize {
        1
    }

    async fn on_stop(&self, _guild_id: &GuildId, _payload: StopPayload) {}

    async fn on_pause(&self, _guild_id: &GuildId, _payload: PausePayload) {}
}

struct Harness {
    app: Router,
    db: Db,
    clock: Arc<FixedClock>,
    client: IngestClientId,
    probe: SqlProbe,
}

impl Harness {
    /// A member and her ingest client, last seen at `last_seen_at`. The
    /// in-memory database has one connection, which the probe follows.
    async fn new(last_seen_at: Option<UtcDateTime>) -> Self {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        let member = GuildMember {
            id: GuildMemberId::new_v4(),
            guild_id: guild(),
            display_name: "Alice".into(),
            avatar: None,
            role: GuildRole::Member,
            created_at: start(),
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
            last_seen_at,
            created_at: start() - Duration::days(1),
            revoked_at: None,
        };
        db.ingest_clients().create(&client).await.unwrap();

        let config =
            Config::from_pairs([("API_URL".to_owned(), "http://localhost:3000".to_owned())])
                .unwrap();
        let clock = Arc::new(FixedClock::new(start()));
        let state = AppState::new(Arc::new(config), Some(db.clone()), Shutdown::detached())
            .with_clock(clock.clone());
        let probe = SqlProbe::attach(&db).await;
        Self {
            app: super::router().with_state(state),
            db,
            clock,
            client: client.id,
            probe,
        }
    }

    /// `POST /ingest` of a text at `at`.
    async fn post_at(&self, at: UtcDateTime) -> StatusCode {
        self.clock.set(at);
        let request = Request::builder()
            .method("POST")
            .uri("/ingest")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {TOKEN}"))
            .body(Body::from(json!({ "text": "bonjour" }).to_string()))
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap().status()
    }

    async fn last_seen_at(&self) -> Option<UtcDateTime> {
        let client = self.db.ingest_clients().get(self.client).await.unwrap();
        client.unwrap().last_seen_at
    }

    /// Posts at `at` and returns how many heartbeats were written.
    async fn touches_at(&self, at: UtcDateTime) -> usize {
        self.probe.reset();
        assert_eq!(self.post_at(at).await, StatusCode::CREATED);
        self.probe.count_containing(TOUCH_SQL)
    }
}

/// The path of a message sent while another one plays: HTTP route, then the
/// scheduler woken by the ingest hook (called directly, the hook is global).
/// One read per question, one write.
#[tokio::test]
async fn a_text_message_costs_five_statements_and_one_write() {
    let harness = Harness::new(None).await;
    let engine = PlaybackEngine::new(
        harness.db.clone(),
        PlaybackConfig::default(),
        OneOverlay,
        FixedClock::new(start()),
    );
    // First message: recorded as the client's first use, then dispatched.
    assert_eq!(harness.post_at(start()).await, StatusCode::CREATED);
    engine.notify(&guild()).await.unwrap();
    assert!(engine.current_job(&guild()).await.unwrap().is_some());

    harness.probe.reset();
    let status = harness.post_at(start() + Duration::seconds(1)).await;
    let route = harness.probe.statements();
    engine.notify(&guild()).await.unwrap();
    let log = harness.probe.log();

    assert_eq!(status, StatusCode::CREATED);
    let writes = log
        .iter()
        .filter(|sql| !sql.trim_start().starts_with("SELECT"))
        .count();
    assert_eq!(
        (route, log.len() - route, writes),
        (4, 1, 1),
        "(route, scheduler, writes) for one text message; statements sent:\n{}",
        log.join("\n")
    );
}

/// The heartbeat is written at most once per minute: not 1 ms before the
/// minute, again at the exact minute, then the minute restarts from there.
#[tokio::test]
async fn heartbeat_is_written_once_per_minute() {
    let harness = Harness::new(Some(start())).await;
    let minute = Duration::minutes(1);
    let ms = Duration::milliseconds(1);

    assert_eq!(harness.touches_at(start()).await, 0, "same instant");
    assert_eq!(harness.touches_at(start() + minute - ms).await, 0, "-1 ms");
    assert_eq!(harness.last_seen_at().await, Some(start()));

    assert_eq!(harness.touches_at(start() + minute).await, 1, "exact");
    assert_eq!(harness.last_seen_at().await, Some(start() + minute));

    let second = start() + minute + minute;
    assert_eq!(harness.touches_at(second - ms).await, 0, "next -1 ms");
    assert_eq!(harness.touches_at(second + ms).await, 1, "next +1 ms");
    assert_eq!(harness.last_seen_at().await, Some(second + ms));
}

/// The first use is recorded at once: an iOS token stops being an unused one
/// (hidden, then deleted after 7 days) with its first request.
#[tokio::test]
async fn first_use_is_recorded_at_once() {
    let harness = Harness::new(None).await;
    assert_eq!(harness.touches_at(start()).await, 1);
    assert_eq!(harness.last_seen_at().await, Some(start()));
}

/// A stored date ahead of the clock (clock set back) is replaced: kept, it
/// would postpone the idle expiry and stop the heartbeat until caught up.
#[tokio::test]
async fn heartbeat_follows_a_clock_set_back() {
    let harness = Harness::new(Some(start())).await;
    let earlier = start() - Duration::milliseconds(1);
    assert_eq!(harness.touches_at(earlier).await, 1);
    assert_eq!(harness.last_seen_at().await, Some(earlier));
}

/// Neither an expired nor a revoked client is touched, however old its last
/// heartbeat is.
#[tokio::test]
async fn refused_clients_are_never_touched() {
    let stale = start() - Duration::days(180);
    let harness = Harness::new(Some(stale)).await;
    harness.probe.reset();
    assert_eq!(harness.post_at(start()).await, StatusCode::UNAUTHORIZED);
    // Usable again 1 ms before the limit, then revoked.
    let usable = start() - Duration::milliseconds(1);
    let clients = harness.db.ingest_clients();
    clients.revoke(harness.client, usable).await.unwrap();
    let refused = harness.post_at(usable).await;
    assert_eq!(refused, StatusCode::SERVICE_UNAVAILABLE);

    assert_eq!(harness.probe.count_containing(TOUCH_SQL), 0);
    assert_eq!(harness.last_seen_at().await, Some(stale));
}

/// `GET /ingest/whoami` answers the same whether or not a heartbeat is due.
#[tokio::test]
async fn whoami_answer_does_not_depend_on_the_heartbeat() {
    let harness = Harness::new(None).await;
    let mut answers: Vec<Value> = Vec::new();
    for _ in 0..2 {
        let request = Request::builder()
            .uri("/ingest/whoami")
            .header("authorization", format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let response = harness.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        answers.push(serde_json::from_slice(&bytes).unwrap());
    }
    assert_eq!(answers[0], answers[1]);
}
