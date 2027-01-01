//! An action that takes a member or a device out, whose client goes away.
//!
//! The server drops a request's future when its client goes away. These
//! actions take several writes, then close the sessions: stopped in between, a
//! banned member would stay in the guild with their session open. Each test
//! drops its request the first time it waits, before any write: the action must
//! still be whole in the end, down to its row in the audit journal.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Waker};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use lc_domain::{GuildMemberId, GuildRole, OverlayClientId, OverlaySessionMode, PairingMode};
use serde_json::{json, Value};
use tower::ServiceExt as _;

use super::guild_tests::{call_app, fixed_now, token, Harness, RecordingAdminHub};
use super::profile_discord_tests::pair_code;
use crate::http::admin::hub::AdminHub;
use crate::http::admin::{create_secret_session, SESSION_COOKIE_NAME};

/// How long an action may go on after its request is gone.
const WHOLE_WITHIN: Duration = Duration::from_secs(10);

/// What an action leaves of a member and of one of their two overlays.
#[derive(Debug, PartialEq, Eq)]
struct Traces {
    banned: bool,
    member_removed: bool,
    invites_revoked: bool,
    client_revoked: bool,
    session_closed: bool,
    journal: Vec<String>,
}

/// A guild with an admin, and Léa with two overlays and an invite she issued.
struct Scene {
    harness: Harness,
    hub: Arc<RecordingAdminHub>,
    app: Router,
    admin_token: String,
    console_cookie: String,
    member_id: GuildMemberId,
    client_id: OverlayClientId,
    other_token: String,
}

impl Scene {
    async fn new() -> Self {
        let harness = Harness::new().await;
        let hub = Arc::new(RecordingAdminHub::default());
        let state = harness
            .state
            .clone()
            .with_admin_hub(hub.clone() as Arc<dyn AdminHub>);
        let app = crate::app::router(state);
        let admin = harness
            .join(&harness.server_invite(GuildRole::Admin).await, "Quentin")
            .await;
        let lea = harness
            .join(&harness.server_invite(GuildRole::Member).await, "Léa")
            .await;
        let (status, code) = harness
            .call(
                Method::POST,
                "/overlay/device-code",
                Some(&token(&lea)),
                None,
            )
            .await;
        assert!(status.is_success(), "{code}");
        let other = harness
            .join(code["invite"]["code"].as_str().unwrap(), "Léa")
            .await;
        assert_eq!(other["memberId"], lea["memberId"], "a device of Léa's");
        let member_id: GuildMemberId = lea["memberId"].as_str().unwrap().parse().unwrap();
        super::guild::create_invite(
            &harness.db,
            super::guild::NewInvite {
                guild_id: harness.guild_id.clone(),
                role: GuildRole::Member,
                member_id: None,
                max_uses: Some(1),
                created_by_member_id: Some(member_id),
                expires_at: None,
            },
            fixed_now(),
        )
        .await
        .unwrap()
        .unwrap();
        let (session, _) =
            create_secret_session(&harness.db, lc_domain::datetime_to_ms(fixed_now()))
                .await
                .unwrap();
        sqlx::query("DELETE FROM admin_audit")
            .execute(harness.db.pool())
            .await
            .unwrap();
        Self {
            app,
            hub,
            admin_token: token(&admin),
            console_cookie: format!("{SESSION_COOKIE_NAME}={session}"),
            member_id,
            client_id: lea["clientId"].as_str().unwrap().parse().unwrap(),
            other_token: token(&other),
            harness,
        }
    }

    /// Sends a request and drops it the first time it waits.
    fn abandon(&self, method: Method, uri: &str, token: Option<&str>) {
        self.abandon_with(method, uri, token, None);
    }

    fn abandon_with(&self, method: Method, uri: &str, token: Option<&str>, body: Option<Value>) {
        let console = [
            ("cookie", self.console_cookie.as_str()),
            ("origin", "http://127.0.0.1:8099"),
        ];
        let headers = if token.is_none() { &console[..] } else { &[] };
        let request = pin!(call_app(&self.app, method, uri, token, headers, body));
        let answered = request
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready();
        assert!(!answered, "{uri}: the request never waited");
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .bind(self.member_id.to_canonical())
            .fetch_one(self.harness.db.pool())
            .await
            .unwrap()
    }

    async fn traces(&self) -> Traces {
        let db = &self.harness.db;
        let client = db.overlay_clients().get(self.client_id).await.unwrap();
        let member = db.guild_members().get(self.member_id).await.unwrap();
        Traces {
            banned: self
                .count("SELECT COUNT(*) FROM guild_bans WHERE member_id = ?")
                .await
                == 1,
            member_removed: !member.unwrap().is_active(),
            invites_revoked: self
                .count(
                    "SELECT COUNT(*) FROM guild_invites \
                      WHERE created_by_member_id = ? AND revoked_at IS NULL",
                )
                .await
                == 0,
            client_revoked: client.unwrap().revoked_at.is_some(),
            session_closed: self
                .hub
                .closes()
                .iter()
                .any(|(client_id, _, _)| *client_id == self.client_id.as_uuid()),
            journal: sqlx::query_scalar("SELECT method || ' ' || path FROM admin_audit")
                .fetch_all(db.pool())
                .await
                .unwrap(),
        }
    }

    async fn ends_with(&self, expected: Traces) {
        let deadline = tokio::time::Instant::now() + WHOLE_WITHIN;
        loop {
            let traces = self.traces().await;
            if traces == expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the action stopped with its request: {traces:?}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    fn member_uri(&self) -> String {
        format!("/overlay/admin/members/{}", self.member_id.to_canonical())
    }
}

/// The member is gone for good.
fn gone(banned: bool, journal: Vec<String>) -> Traces {
    Traces {
        banned,
        member_removed: true,
        invites_revoked: true,
        client_revoked: true,
        session_closed: true,
        journal,
    }
}

/// Only the overlay is revoked: the member stays.
fn without_overlay(journal: Vec<String>) -> Traces {
    Traces {
        banned: false,
        member_removed: false,
        invites_revoked: false,
        client_revoked: true,
        session_closed: true,
        journal,
    }
}

#[tokio::test]
async fn an_abandoned_ban_is_whole_and_journalled() {
    let scene = Scene::new().await;
    let uri = format!("{}/ban", scene.member_uri());
    scene.abandon(Method::POST, &uri, Some(&scene.admin_token));
    scene
        .ends_with(gone(true, vec![format!("POST {uri}")]))
        .await;
}

#[tokio::test]
async fn an_abandoned_ban_from_the_console_is_whole_and_journalled() {
    let scene = Scene::new().await;
    let uri = format!(
        "/admin/api/guilds/{}/members/{}/ban",
        scene.harness.guild_id,
        scene.member_id.to_canonical()
    );
    scene.abandon(Method::POST, &uri, None);
    scene
        .ends_with(gone(true, vec![format!("POST {uri}")]))
        .await;
}

#[tokio::test]
async fn an_abandoned_exclusion_is_whole_and_journalled() {
    let scene = Scene::new().await;
    let uri = scene.member_uri();
    scene.abandon(Method::DELETE, &uri, Some(&scene.admin_token));
    scene
        .ends_with(gone(false, vec![format!("DELETE {uri}")]))
        .await;
}

#[tokio::test]
async fn an_abandoned_departure_is_whole() {
    let scene = Scene::new().await;
    scene.abandon(Method::POST, "/overlay/leave", Some(&scene.other_token));
    scene.ends_with(gone(false, Vec::new())).await;
}

#[tokio::test]
async fn an_abandoned_device_revocation_closes_its_session() {
    let scene = Scene::new().await;
    let uri = format!("/overlay/admin/devices/{}", scene.client_id.to_canonical());
    scene.abandon(Method::DELETE, &uri, Some(&scene.admin_token));
    scene
        .ends_with(without_overlay(vec![format!("DELETE {uri}")]))
        .await;
}

#[tokio::test]
async fn an_abandoned_personal_device_revocation_closes_its_session() {
    let scene = Scene::new().await;
    let uri = format!(
        "/overlay/devices/overlay/{}",
        scene.client_id.to_canonical()
    );
    scene.abandon(Method::DELETE, &uri, Some(&scene.other_token));
    scene.ends_with(without_overlay(Vec::new())).await;
}

#[tokio::test]
async fn an_abandoned_promotion_by_discord_code_is_whole() {
    let scene = Scene::new().await;
    let harness = &scene.harness;
    let guest = harness
        .join(&harness.server_invite(GuildRole::Guest).await, "Zoé")
        .await;
    let member_id: GuildMemberId = guest["memberId"].as_str().unwrap().parse().unwrap();
    let client_id: OverlayClientId = guest["clientId"].as_str().unwrap().parse().unwrap();
    pair_code(
        harness,
        "LINK2345",
        &harness.guild_id,
        "777",
        PairingMode::Normal,
        true,
        None,
    )
    .await;
    scene.abandon_with(
        Method::POST,
        "/overlay/profile/discord-link",
        Some(&token(&guest)),
        Some(json!({"code": "LINK2345"})),
    );

    let deadline = tokio::time::Instant::now() + WHOLE_WITHIN;
    loop {
        let member = harness.db.guild_members().get(member_id).await.unwrap();
        let client = harness.db.overlay_clients().get(client_id).await.unwrap();
        let state = (
            member.unwrap().role,
            client.unwrap().session_mode,
            scene
                .hub
                .closes()
                .iter()
                .any(|(closed, _, _)| *closed == client_id.as_uuid()),
        );
        if state == (GuildRole::Admin, OverlaySessionMode::Normal, true) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the promotion stopped with its request: {state:?}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// A session nobody receives is of no use: the login stops with its request.
#[tokio::test]
async fn an_abandoned_login_opens_no_session() {
    async fn sessions(scene: &Scene) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM admin_sessions")
            .fetch_one(scene.harness.db.pool())
            .await
            .unwrap()
    }
    const LOGIN: &str = "/admin/auth/secret";
    let scene = Scene::new().await;
    let secret = json!({"secret": scene.harness.state.config.admin_ui_token.expose_secret()});
    let before = sessions(&scene).await;
    scene.abandon_with(Method::POST, LOGIN, None, Some(secret.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(sessions(&scene).await, before);

    // The same login, waited for, does open one.
    let origin = [("origin", "http://127.0.0.1:8099")];
    let (status, body) =
        call_app(&scene.app, Method::POST, LOGIN, None, &origin, Some(secret)).await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(sessions(&scene).await, before + 1);
}

/// A body the server refuses does not take its request out of the console's
/// own layers: the journal keeps the attempt, the answer its headers.
#[tokio::test]
async fn a_refused_body_is_still_journalled() {
    let scene = Scene::new().await;
    let uri = format!("/admin/api/guilds/{}/purge", scene.harness.guild_id);
    let request = Request::builder()
        .method(Method::POST)
        .uri(&uri)
        .header("cookie", &scene.console_cookie)
        .header("origin", "http://127.0.0.1:8099")
        .header("content-type", "application/json")
        .body(Body::from(vec![
            b' ';
            crate::app::MAX_REQUEST_BODY_BYTES + 1
        ]))
        .unwrap();
    let response = scene.app.clone().oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(scene.traces().await.journal, [format!("POST {uri}")]);
}

/// A body too large to be carried is refused by every carried route, even where
/// nothing reads it: the action would otherwise run without the protection of
/// the layer.
#[tokio::test]
async fn every_carried_route_refuses_a_body_too_large() {
    let scene = Scene::new().await;
    let guild = format!("/admin/api/guilds/{}", scene.harness.guild_id);
    let member = scene.member_id.to_canonical();
    let client = scene.client_id.to_canonical();
    let ingest = uuid::Uuid::new_v4();
    let as_admin = Some(scene.admin_token.as_str());
    let as_lea = Some(scene.other_token.as_str());
    let (delete, patch, post, put) = (Method::DELETE, Method::PATCH, Method::POST, Method::PUT);
    // The ids of Léa and of her overlay are real; the others need not be, a
    // body is refused before anything is looked for.
    let routes = [
        (&post, as_lea, "/overlay/leave".to_owned()),
        (&post, as_lea, "/overlay/profile/discord-link".to_owned()),
        (
            &delete,
            as_lea,
            format!("/overlay/devices/overlay/{client}"),
        ),
        (&patch, as_admin, scene.member_uri()),
        (&delete, as_admin, scene.member_uri()),
        (&post, as_admin, format!("{}/ban", scene.member_uri())),
        (&delete, as_admin, "/overlay/admin/bans/1".to_owned()),
        (&patch, as_admin, format!("/overlay/admin/devices/{client}")),
        (
            &delete,
            as_admin,
            format!("/overlay/admin/devices/{client}"),
        ),
        (
            &patch,
            as_admin,
            format!("/overlay/admin/devices/{client}/guild-settings"),
        ),
        (&post, as_admin, "/overlay/admin/device-codes".to_owned()),
        (&post, as_admin, "/overlay/admin/invites".to_owned()),
        (
            &post,
            as_admin,
            "/overlay/admin/invites/A/revoke".to_owned(),
        ),
        (
            &delete,
            as_admin,
            "/overlay/admin/pairing-codes/expired".to_owned(),
        ),
        (
            &post,
            as_admin,
            "/overlay/admin/pairing-codes/A/revoke".to_owned(),
        ),
        (&patch, as_admin, "/overlay/admin/settings".to_owned()),
        (
            &post,
            as_admin,
            "/overlay/admin/media-board/clear".to_owned(),
        ),
        (&post, as_admin, "/overlay/admin/purge".to_owned()),
        (&post, as_admin, "/overlay/admin/discord-leave".to_owned()),
        (
            &post,
            as_admin,
            "/overlay/admin/discord-link-code".to_owned(),
        ),
        (&delete, as_admin, "/overlay/admin/discord-link".to_owned()),
        (&patch, None, "/admin/api/runtime-settings".to_owned()),
        (&put, None, "/admin/api/rights".to_owned()),
        (&post, None, "/admin/api/ingest-clients".to_owned()),
        (
            &post,
            None,
            format!("/admin/api/ingest-clients/{ingest}/revoke"),
        ),
        (&patch, None, format!("/admin/api/overlay-clients/{client}")),
        (
            &patch,
            None,
            format!("/admin/api/overlay-clients/{client}/guild-settings"),
        ),
        (
            &post,
            None,
            format!("/admin/api/overlay-clients/{client}/revoke"),
        ),
        (&delete, None, "/admin/api/pairing-codes/expired".to_owned()),
        (&post, None, "/admin/api/pairing-codes/A/revoke".to_owned()),
        (&post, None, "/admin/api/media/cache/purge".to_owned()),
        (&post, None, "/admin/api/media/orphans/clean".to_owned()),
        (&post, None, "/admin/api/guilds".to_owned()),
        (&post, None, format!("{guild}/admin-code")),
        (&patch, None, format!("{guild}/settings")),
        (&post, None, format!("{guild}/stop")),
        (&post, None, format!("{guild}/purge")),
        (&post, None, format!("{guild}/revoke-clients")),
        (&post, None, format!("{guild}/media-board/clear")),
        (&post, None, format!("{guild}/discord-unlink")),
        (&post, None, format!("{guild}/discord-leave")),
        (&patch, None, format!("{guild}/members/{member}")),
        (&delete, None, format!("{guild}/members/{member}")),
        (&post, None, format!("{guild}/members/{member}/ban")),
        (&delete, None, format!("{guild}/bans/1")),
        (&post, None, format!("{guild}/invites")),
        (&post, None, format!("{guild}/invites/A/revoke")),
        (&post, None, format!("{guild}/discord-link-code")),
        (&post, None, format!("{guild}/device-code")),
        (&delete, None, format!("{guild}/queue")),
        (&post, None, format!("{guild}/queue/reorder")),
        (&delete, None, format!("{guild}/queue/{ingest}")),
        (&patch, None, format!("{guild}/media-board/items/{ingest}")),
        (&delete, None, format!("{guild}/media-board/items/{ingest}")),
    ];
    let mut let_through = Vec::new();
    for (method, token, uri) in &routes {
        let mut request = Request::builder()
            .method(*method)
            .uri(uri)
            .header("content-type", "application/json");
        request = match token {
            Some(token) => request.header("authorization", format!("Bearer {token}")),
            None => request
                .header("cookie", &scene.console_cookie)
                .header("origin", "http://127.0.0.1:8099"),
        };
        let body = Body::from(vec![b' '; crate::app::MAX_REQUEST_BODY_BYTES + 1]);
        let request = request.body(body).unwrap();
        let response = scene.app.clone().oneshot(request).await.unwrap();
        if response.status() != StatusCode::PAYLOAD_TOO_LARGE {
            let_through.push(format!("{method} {uri}: {}", response.status()));
        }
    }
    assert!(let_through.is_empty(), "not refused: {let_through:#?}");

    // Nothing changed. Only the console journals a refused attempt.
    let console = routes.iter().filter(|(_, token, _)| token.is_none());
    let journal: Vec<String> = console
        .map(|(method, _, uri)| format!("{method} {uri}"))
        .collect();
    let untouched = Traces {
        banned: false,
        member_removed: false,
        invites_revoked: false,
        client_revoked: false,
        session_closed: false,
        journal,
    };
    assert_eq!(scene.traces().await, untouched);
}
