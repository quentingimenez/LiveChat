//! Integration tests of `GET` / `PUT /admin/api/rights` and of the enforcement
//! of the configurable rights.
//!
//! They reuse the admin harness of [`super::tests`] (complete router, in-memory
//! database, authenticated session) and add the overlay/extension fixtures the
//! surfaces need.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{header, Method, Request as HttpRequest, StatusCode};
use lc_domain::{
    GuildId, GuildMember, GuildMemberId, GuildRole, IngestClient, IngestClientId, MediaBoardItemId,
    OverlayClient, OverlaySessionMode, PairingCode, PlaybackJobId,
};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use time::UtcDateTime;

use super::tests::{guild_member, json_or_null, overlay_client, Harness};

const GUILD: &str = "123456789012345678";

fn guild_id() -> GuildId {
    GuildId::parse(GUILD).expect("identifiant de guilde valide")
}

fn sha256_hex(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Guest overlay (member role `GUEST`, read-only session) with a known token.
async fn guest_overlay(harness: &Harness) -> (OverlayClient, String) {
    let member = guild_member(&guild_id(), GuildRole::Guest);
    harness
        .db
        .guild_members()
        .create(&member)
        .await
        .expect("membre invité");
    let token = "a".repeat(64);
    let mut client = overlay_client(&guild_id(), OverlaySessionMode::InviteReadOnly);
    client.token_hash = sha256_hex(&token);
    harness
        .db
        .overlay_clients()
        .create(&client)
        .await
        .expect("client overlay");
    harness
        .db
        .overlay_clients()
        .set_member(client.id, member.id)
        .await
        .expect("rattachement du client");
    (client, token)
}

/// Member overlay (member role `MEMBER`, normal session) with a known token.
async fn member_overlay(harness: &Harness, name: &str) -> (GuildMember, String) {
    let mut member = guild_member(&guild_id(), GuildRole::Member);
    member.display_name = name.to_owned();
    harness
        .db
        .guild_members()
        .create(&member)
        .await
        .expect("membre");
    let token = "c".repeat(64);
    let mut client = overlay_client(&guild_id(), OverlaySessionMode::Normal);
    client.token_hash = sha256_hex(&token);
    harness
        .db
        .overlay_clients()
        .create(&client)
        .await
        .expect("client overlay");
    harness
        .db
        .overlay_clients()
        .set_member(client.id, member.id)
        .await
        .expect("rattachement du client");
    (member, token)
}

/// Member (with a linked Discord account) owning an ingest client.
async fn ingest_fixture(harness: &Harness) -> (GuildMember, String) {
    let member = GuildMember {
        id: GuildMemberId::new_v4(),
        guild_id: guild_id(),
        display_name: "Alice".to_owned(),
        avatar: None,
        role: GuildRole::Member,
        created_at: UtcDateTime::now(),
        removed_at: None,
        discord_user_id: Some("1001".to_owned()),
        profile_custom: false,
        discord_synced_at: None,
    };
    harness
        .db
        .guild_members()
        .create(&member)
        .await
        .expect("membre d'ingestion");
    let token = "b".repeat(64);
    let client = IngestClient {
        id: IngestClientId::new_v4(),
        guild_id: guild_id(),
        label: "Extension-Test".to_owned(),
        token_hash: crate::media::tokens::hash_ingest_token(&token),
        default_author_name: "Alice".to_owned(),
        default_author_image: None,
        created_by_discord_user_id: "1001".to_owned(),
        last_seen_at: None,
        created_at: UtcDateTime::now(),
        revoked_at: None,
    };
    harness
        .db
        .ingest_clients()
        .create(&client)
        .await
        .expect("client d'ingestion");
    (member, token)
}

fn bearer_request(method: Method, uri: &str, token: &str) -> HttpRequest<Body> {
    HttpRequest::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("requête de test valide")
}

fn ingest_request(token: &str, body: &Value) -> HttpRequest<Body> {
    HttpRequest::builder()
        .method(Method::POST)
        .uri("/ingest")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("requête de test valide")
}

async fn overlay_call(
    harness: &Harness,
    method: Method,
    uri: &str,
    token: &str,
) -> (StatusCode, Value) {
    let (status, _, bytes) = harness.send(bearer_request(method, uri, token)).await;
    (status, json_or_null(&bytes))
}

/// Overlay call carrying a JSON body.
async fn overlay_json(
    harness: &Harness,
    method: Method,
    uri: &str,
    token: &str,
    payload: &Value,
) -> (StatusCode, Value) {
    let request = HttpRequest::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_string()))
        .expect("requête de test valide");
    let (status, _, bytes) = harness.send(request).await;
    (status, json_or_null(&bytes))
}

/// `PUT /admin/api/rights` with a single cell.
async fn put_cell(
    harness: &Harness,
    surface: &str,
    action: &str,
    role: &str,
    allowed: bool,
) -> (StatusCode, Value) {
    harness
        .call_json(
            Method::PUT,
            "/admin/api/rights",
            &json!({"cells": [{
                "surface": surface,
                "action": action,
                "role": role,
                "allowed": allowed,
            }]}),
        )
        .await
}

fn find_action<'a>(body: &'a Value, surface: &str, action: &str) -> &'a Value {
    body["surfaces"]
        .as_array()
        .expect("surfaces")
        .iter()
        .find(|entry| entry["id"] == surface)
        .expect("surface")
        .get("actions")
        .and_then(Value::as_array)
        .expect("actions")
        .iter()
        .find(|entry| entry["id"] == action)
        .expect("action")
}

fn find_surface<'a>(body: &'a Value, id: &str) -> &'a Value {
    body["surfaces"]
        .as_array()
        .expect("surfaces")
        .iter()
        .find(|entry| entry["id"] == id)
        .expect("surface")
}

#[tokio::test]
async fn get_returns_the_complete_default_table() {
    let harness = Harness::new().await;
    let (status, body) = harness.call(Method::GET, "/admin/api/rights").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["discordAdminIsAdmin"], true);
    assert_eq!(body["surfaces"].as_array().map(Vec::len), Some(3));

    let overlay = find_surface(&body, "overlay");
    assert_eq!(overlay["columns"], json!(["guest", "member", "admin"]));
    assert_eq!(
        overlay["actions"].as_array().map(Vec::len),
        Some(13),
        "one entry per Permission variant"
    );
    let add_media = find_action(&body, "overlay", "addMedia");
    assert_eq!(
        add_media["cells"]["guest"],
        json!({"allowed": false, "fixed": false, "default": false})
    );
    assert_eq!(
        add_media["cells"]["member"],
        json!({"allowed": true, "fixed": false, "default": true})
    );
    assert_eq!(
        add_media["cells"]["admin"],
        json!({"allowed": true, "fixed": true, "default": true})
    );
    let receive = find_action(&body, "overlay", "receiveMedia");
    for role in ["guest", "member", "admin"] {
        assert_eq!(receive["cells"][role]["fixed"], true);
        assert_eq!(receive["cells"][role]["allowed"], true);
    }

    let extension = find_surface(&body, "extension");
    assert_eq!(extension["columns"], json!(["guest", "member", "admin"]));
    let pair = find_action(&body, "extension", "pair");
    assert_eq!(pair["cells"]["guest"]["allowed"], false);
    assert_eq!(pair["cells"]["member"]["allowed"], true);
    assert_eq!(pair["cells"]["admin"]["fixed"], true);

    let discord = find_surface(&body, "discord");
    assert_eq!(
        discord["columns"],
        json!(["none", "guest", "member", "admin"])
    );
    let msg = find_action(&body, "discord", "msg");
    assert_eq!(msg["cells"]["none"]["allowed"], false);
    assert_eq!(msg["cells"]["member"]["allowed"], true);
    let stop = find_action(&body, "discord", "stop");
    assert_eq!(stop["cells"]["member"]["allowed"], false);
    assert_eq!(stop["cells"]["admin"]["allowed"], true);
    let info = find_action(&body, "discord", "info");
    for role in ["none", "guest", "member", "admin"] {
        assert_eq!(info["cells"][role]["fixed"], true);
        assert_eq!(info["cells"][role]["allowed"], true);
    }
}

#[tokio::test]
async fn put_override_then_get_returns_it() {
    let harness = Harness::new().await;
    let (status, body) = put_cell(&harness, "overlay", "triggerPlayback", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        find_action(&body, "overlay", "triggerPlayback")["cells"]["guest"],
        json!({"allowed": true, "fixed": false, "default": false})
    );
    // The response is already the same payload as the GET.
    let (status, get) = harness.call(Method::GET, "/admin/api/rights").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(get, body);

    // The override is persisted.
    let stored: i64 = sqlx::query_scalar(
        "SELECT allowed FROM role_rights \
         WHERE surface = 'overlay' AND action = 'triggerPlayback' AND role = 'guest'",
    )
    .fetch_one(harness.db().pool())
    .await
    .expect("surcharge persistée");
    assert_eq!(stored, 1);
}

#[tokio::test]
async fn discord_admin_flag_round_trip() {
    let harness = Harness::new().await;
    let (status, body) = harness
        .call_json(
            Method::PUT,
            "/admin/api/rights",
            &json!({"cells": [], "discordAdminIsAdmin": false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["discordAdminIsAdmin"], false);

    let (status, body) = harness.call(Method::GET, "/admin/api/rights").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["discordAdminIsAdmin"], false);

    // A PUT without the flag keeps the current value.
    let (status, body) = put_cell(&harness, "discord", "stop", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["discordAdminIsAdmin"], false);
}

#[tokio::test]
async fn fixed_cells_are_refused() {
    let harness = Harness::new().await;
    for (surface, action, role) in [
        ("overlay", "addMedia", "admin"),
        ("overlay", "receiveMedia", "guest"),
        ("extension", "send", "admin"),
        ("discord", "info", "none"),
    ] {
        let (status, body) = put_cell(&harness, surface, action, role, false).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{surface}.{action}.{role}");
        assert_eq!(body["error"], "fixed_right");
    }
    // Nothing was written.
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM role_rights")
        .fetch_one(harness.db().pool())
        .await
        .expect("comptage");
    assert_eq!(count, 0);
}

#[tokio::test]
async fn invalid_cells_are_refused() {
    let harness = Harness::new().await;
    let invalid = [
        json!({"surface": "inconnue", "action": "msg", "role": "member", "allowed": true}),
        json!({"surface": "overlay", "action": "inconnue", "role": "member", "allowed": true}),
        json!({"surface": "overlay", "action": "addMedia", "role": "owner", "allowed": true}),
        // Known ids, but the action does not belong to the surface.
        json!({"surface": "overlay", "action": "send", "role": "member", "allowed": true}),
        json!({"surface": "extension", "action": "msg", "role": "member", "allowed": true}),
        json!({"surface": "discord", "action": "pair", "role": "member", "allowed": true}),
        // Missing `allowed`.
        json!({"surface": "overlay", "action": "addMedia", "role": "guest"}),
    ];
    for cell in invalid {
        let (status, body) = harness
            .call_json(Method::PUT, "/admin/api/rights", &json!({"cells": [cell]}))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_right", "{body}");
    }

    let (status, body) = harness
        .call_json(Method::PUT, "/admin/api/rights", &json!({}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_payload");
}

#[tokio::test]
async fn rights_routes_require_a_session() {
    let harness = Harness::new().await;
    for method in [Method::GET, Method::PUT] {
        let (status, _, bytes) = harness
            .send(harness.request_without_session(method.clone(), "/admin/api/rights"))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}");
        assert_eq!(json_or_null(&bytes)["error"], "unauthorized");
    }
}

#[tokio::test]
async fn overlay_enforcement_follows_an_override() {
    let harness = Harness::new().await;
    let (_client, token) = guest_overlay(&harness).await;

    // A guest has neither `triggerPlayback` nor `moderateQueue` by default.
    let (status, body) = overlay_call(&harness, Method::GET, "/overlay/guild", &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["permissions"]["play"], false);
    assert_eq!(body["permissions"]["moderateQueue"], false);

    let (status, body) = overlay_call(&harness, Method::DELETE, "/overlay/queue", &token).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");

    // Allowing `triggerPlayback` to guests is reported by `GET /overlay/guild`.
    let (status, body) = put_cell(&harness, "overlay", "triggerPlayback", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = overlay_call(&harness, Method::GET, "/overlay/guild", &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["permissions"]["play"], true);

    // Allowing `moderateQueue` lets the previously refused request through.
    let (status, body) = put_cell(&harness, "overlay", "moderateQueue", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = overlay_call(&harness, Method::DELETE, "/overlay/queue", &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["removedCount"], 0);

    // The extension surface is separate: pairing still needs `extension.pair`.
    let (status, body) = overlay_call(&harness, Method::POST, "/overlay/ingest-code", &token).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
    let (status, body) = put_cell(&harness, "extension", "pair", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = overlay_call(&harness, Method::POST, "/overlay/ingest-code", &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["code"]
        .as_str()
        .is_some_and(|code| PairingCode::parse(code).is_ok()));
}

#[tokio::test]
async fn ingest_is_refused_when_extension_send_is_denied_or_the_member_is_removed() {
    let harness = Harness::new().await;
    let (member, token) = ingest_fixture(&harness).await;

    // Linked member: the default `extension.send` lets the submission through.
    let payload = json!({"text": "bonjour"});
    let (status, _, bytes) = harness.send(ingest_request(&token, &payload)).await;
    assert_eq!(status, StatusCode::CREATED, "{}", json_or_null(&bytes));

    let (status, body) = put_cell(&harness, "extension", "send", "member", false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, bytes) = harness.send(ingest_request(&token, &payload)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_or_null(&bytes)["error"], "forbidden_role");

    // Re-allow the action, then remove the member: the client has no owner
    // any more, so the submission is refused as well.
    let (status, body) = put_cell(&harness, "extension", "send", "member", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    harness
        .db
        .guild_members()
        .remove(member.id, UtcDateTime::now())
        .await
        .expect("exclusion du membre");
    let (status, _, bytes) = harness.send(ingest_request(&token, &payload)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_or_null(&bytes)["error"], "forbidden_role");
}

/// A `PUT` carries only the cells the operator changed: previous overrides are
/// kept.
#[tokio::test]
async fn put_merges_with_previous_overrides() {
    let harness = Harness::new().await;
    let (status, _) = put_cell(&harness, "overlay", "triggerPlayback", "guest", true).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = put_cell(&harness, "overlay", "addMedia", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        find_action(&body, "overlay", "triggerPlayback")["cells"]["guest"]["allowed"],
        true
    );
    assert_eq!(
        find_action(&body, "overlay", "addMedia")["cells"]["guest"]["allowed"],
        true
    );
}

/// Role of a member in a `GET /overlay/admin/members` body.
fn listed_role(body: &Value, member_id: &str) -> String {
    body["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|entry| entry["id"] == member_id)
        .and_then(|entry| entry["role"].as_str())
        .expect("membre listé")
        .to_owned()
}

/// Adding a board item — by link or by upload — is an `AddMedia` operation.
/// `editOwnMedia`/`editAnyMedia` only govern later edits.
#[tokio::test]
async fn board_adds_require_the_add_media_right() {
    let harness = Harness::new().await;
    let (_member, token) = member_overlay(&harness, "Bob").await;

    let (status, body) = put_cell(&harness, "overlay", "addMedia", "member", false).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let item = json!({"url": "https://example.invalid/clip.mp4"});
    let (status, body) = overlay_json(
        &harness,
        Method::POST,
        "/overlay/media-board/items",
        &token,
        &item,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");

    let upload = json!({
        "filename": "clip.mp4",
        "size": 1024,
        "sha256": "ab".repeat(32),
        "contentType": "video/mp4",
    });
    let (status, body) = overlay_json(
        &harness,
        Method::POST,
        "/overlay/media-board/uploads",
        &token,
        &upload,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");

    // Granting the right reopens both add paths.
    let (status, body) = put_cell(&harness, "overlay", "addMedia", "member", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = overlay_json(
        &harness,
        Method::POST,
        "/overlay/media-board/items",
        &token,
        &item,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(body["ingestionId"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));

    let (status, body) = overlay_json(
        &harness,
        Method::POST,
        "/overlay/media-board/uploads",
        &token,
        &upload,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let upload_id = body["uploadId"].as_str().expect("uploadId");
    let (status, _) = overlay_call(
        &harness,
        Method::DELETE,
        &format!("/overlay/media-board/uploads/{upload_id}"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// A read-only session is a guest for the rights matrix, but it never writes
/// the media board: the hard block wins even when `addMedia`/`edit*` is granted.
#[tokio::test]
async fn read_only_board_writes_stay_blocked_when_rights_are_granted() {
    let harness = Harness::new().await;
    let (_client, token) = guest_overlay(&harness).await;
    for action in ["addMedia", "editOwnMedia", "editAnyMedia"] {
        let (status, body) = put_cell(&harness, "overlay", action, "guest", true).await;
        assert_eq!(status, StatusCode::OK, "{action}: {body}");
    }

    let item_id = MediaBoardItemId::new_v4().to_canonical();
    let item_uri = format!("/overlay/media-board/items/{item_id}");
    let cases: Vec<(Method, String, Option<Value>)> = vec![
        (
            Method::POST,
            "/overlay/media-board/items".to_owned(),
            Some(json!({"url": "https://example.invalid/clip.mp4"})),
        ),
        (
            Method::POST,
            "/overlay/media-board/uploads".to_owned(),
            Some(json!({
                "filename": "clip.mp4",
                "size": 1024,
                "sha256": "ab".repeat(32),
                "contentType": "video/mp4",
            })),
        ),
        (
            Method::POST,
            "/overlay/media-board/import".to_owned(),
            Some(json!({"itemIds": []})),
        ),
        (
            Method::POST,
            "/overlay/media-board/compose".to_owned(),
            Some(json!({"sources": []})),
        ),
        (
            Method::PATCH,
            item_uri.clone(),
            Some(json!({"title": "pirate"})),
        ),
        (Method::DELETE, item_uri.clone(), None),
        (
            Method::POST,
            format!("{item_uri}/edit"),
            Some(json!({"sources": []})),
        ),
        (Method::POST, format!("{item_uri}/cover"), None),
        (
            Method::POST,
            format!(
                "/overlay/queue/{}/board",
                PlaybackJobId::new_v4().to_canonical()
            ),
            None,
        ),
        (
            Method::PUT,
            format!("{item_uri}/artwork?filename=cover.png"),
            Some(json!({})),
        ),
    ];
    for (method, uri, payload) in cases {
        let (status, body) = match payload {
            Some(payload) => overlay_json(&harness, method, &uri, &token, &payload).await,
            None => overlay_call(&harness, method, &uri, &token).await,
        };
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
        assert_eq!(body["error"], "read_only_session", "{uri}: {body}");
    }
}

/// Without a management right, a guest cannot even list or touch the guild.
#[tokio::test]
async fn guest_management_routes_are_denied_by_default() {
    let harness = Harness::new().await;
    let (_client, token) = guest_overlay(&harness).await;
    let victim = guild_member(&guild_id(), GuildRole::Member);
    harness
        .db
        .guild_members()
        .create(&victim)
        .await
        .expect("membre à retirer");
    let victim_uri = format!("/overlay/admin/members/{}", victim.id);
    let calls = [
        (Method::GET, "/overlay/admin/members".to_owned(), None),
        (
            Method::POST,
            "/overlay/admin/invites".to_owned(),
            Some(json!({"role": "member"})),
        ),
        (
            Method::PATCH,
            "/overlay/admin/settings".to_owned(),
            Some(json!({"name": "pirate"})),
        ),
        (
            Method::POST,
            "/overlay/admin/purge".to_owned(),
            Some(json!({"confirmGuildId": GUILD})),
        ),
        (Method::DELETE, victim_uri.clone(), None),
        (Method::POST, format!("{victim_uri}/ban"), None),
    ];
    for (method, uri, payload) in calls {
        let (status, body) = match payload {
            Some(payload) => overlay_json(&harness, method, &uri, &token, &payload).await,
            None => overlay_call(&harness, method, &uri, &token).await,
        };
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
        assert_eq!(body["error"], "forbidden", "{uri}: {body}");
    }
    let (status, body) =
        overlay_call(&harness, Method::GET, "/overlay/admin/members", &token).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// The matrix governs the management families a guest operates from its own
/// overlay: `manageMembers`/`manageInvites`/`manageSettings`/`purgeGuild` are
/// applied, while role changes and admin invites still require the admin role.
#[tokio::test]
async fn guest_management_routes_allow_when_granted() {
    let harness = Harness::new().await;
    let (_client, token) = guest_overlay(&harness).await;

    // `manageMembers` opens the list; changing a role still needs admin.
    let (status, body) = put_cell(&harness, "overlay", "manageMembers", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) =
        overlay_call(&harness, Method::GET, "/overlay/admin/members", &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let guest_member_id = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|entry| entry["role"] == "guest")
        .and_then(|entry| entry["id"].as_str())
        .expect("membre invité listé")
        .to_owned();
    let (status, body) = overlay_json(
        &harness,
        Method::PATCH,
        &format!("/overlay/admin/members/{guest_member_id}"),
        &token,
        &json!({"role": "member"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
    let (status, body) =
        overlay_call(&harness, Method::GET, "/overlay/admin/members", &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(listed_role(&body, &guest_member_id), "guest");

    // The same right opens removal and ban, which stay recorded in the guild.
    let removed = guild_member(&guild_id(), GuildRole::Member);
    harness
        .db
        .guild_members()
        .create(&removed)
        .await
        .expect("membre à retirer");
    let (status, body) = overlay_call(
        &harness,
        Method::DELETE,
        &format!("/overlay/admin/members/{}", removed.id),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["removed"], true);
    let banned = guild_member(&guild_id(), GuildRole::Member);
    harness
        .db
        .guild_members()
        .create(&banned)
        .await
        .expect("membre à bannir");
    let (status, body) = overlay_call(
        &harness,
        Method::POST,
        &format!("/overlay/admin/members/{}/ban", banned.id),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["banned"], true);

    // `manageInvites` opens invitations; admin invites still need admin.
    let (status, body) = put_cell(&harness, "overlay", "manageInvites", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = overlay_json(
        &harness,
        Method::POST,
        "/overlay/admin/invites",
        &token,
        &json!({"role": "member", "expiresInHours": 1, "maxUses": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let code = body["invite"]["code"]
        .as_str()
        .expect("code d'invitation")
        .to_owned();
    let (status, body) = overlay_call(
        &harness,
        Method::POST,
        &format!("/overlay/admin/invites/{code}/revoke"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revoked"], true);
    let (status, body) = overlay_json(
        &harness,
        Method::POST,
        "/overlay/admin/invites",
        &token,
        &json!({"role": "admin"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");

    // `manageSettings` opens the settings route and is reflected immediately.
    let (status, body) = put_cell(&harness, "overlay", "manageSettings", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = overlay_json(
        &harness,
        Method::PATCH,
        "/overlay/admin/settings",
        &token,
        &json!({"name": "Matrice Invités"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = overlay_call(&harness, Method::GET, "/overlay/guild", &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["guild"]["name"], "Matrice Invités");

    // Meanwhile the board stays a hard read-only block for the same guest.
    let (status, body) = put_cell(&harness, "overlay", "addMedia", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = overlay_json(
        &harness,
        Method::POST,
        "/overlay/media-board/items",
        &token,
        &json!({"url": "https://example.invalid/clip.mp4"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "read_only_session");

    // `purgeGuild` keeps its strong confirmation, then deletes the guild.
    let (status, body) = put_cell(&harness, "overlay", "purgeGuild", "guest", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = overlay_json(
        &harness,
        Method::POST,
        "/overlay/admin/purge",
        &token,
        &json!({"confirmGuildId": "1"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "confirm_guild_id_mismatch");
    let (status, body) = overlay_call(&harness, Method::GET, "/overlay/guild", &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = overlay_json(
        &harness,
        Method::POST,
        "/overlay/admin/purge",
        &token,
        &json!({"confirmGuildId": GUILD}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["purged"], true);
    let (status, _) = overlay_call(&harness, Method::GET, "/overlay/guild", &token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// Rows of the `rights.update` audit action, oldest first.
async fn rights_audit_rows(harness: &Harness) -> Vec<(String, String, String, i64)> {
    sqlx::query_as(
        "SELECT action, method, path, status FROM admin_audit \
         WHERE action = 'rights.update' ORDER BY id",
    )
    .fetch_all(harness.db().pool())
    .await
    .expect("audit rows")
}

/// Stored `role_rights` row of one cell, `None` when the default applies.
async fn stored_cell(harness: &Harness, surface: &str, action: &str, role: &str) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT allowed FROM role_rights \
         WHERE surface = ? AND action = ? AND role = ?",
    )
    .bind(surface)
    .bind(action)
    .bind(role)
    .fetch_optional(harness.db().pool())
    .await
    .expect("stored cell")
}

/// `PUT` of the Discord flag alone.
async fn set_discord_flag(harness: &Harness, value: bool) -> (StatusCode, Value) {
    harness
        .call_json(
            Method::PUT,
            "/admin/api/rights",
            &json!({"cells": [], "discordAdminIsAdmin": value}),
        )
        .await
}

#[tokio::test]
async fn get_exposes_all_73_cells_with_their_flags() {
    let harness = Harness::new().await;
    let (status, body) = harness.call(Method::GET, "/admin/api/rights").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut editable = 0;
    let mut fixed = 0;
    for surface in body["surfaces"].as_array().expect("surfaces") {
        for action in surface["actions"].as_array().expect("actions") {
            for cell in action["cells"].as_object().expect("cells").values() {
                assert!(cell["allowed"].is_boolean(), "{cell}");
                assert!(cell["default"].is_boolean(), "{cell}");
                if cell["fixed"] == true {
                    fixed += 1;
                } else {
                    editable += 1;
                }
            }
        }
    }
    assert_eq!(editable, 52, "editable cells of the three surfaces");
    assert_eq!(
        fixed, 21,
        "fixed cells: 13 admin overlay + receiveMedia, 2 admin extension, 4 discord.info"
    );
    assert_eq!(editable + fixed, 73);
}

/// Couverture exhaustive : chaque cellule éditable bascule dans les deux sens,
/// le GET reflète la valeur, et le retour au défaut ne laisse aucune ligne.
#[tokio::test]
async fn every_editable_cell_toggles_both_ways() {
    let harness = Harness::new().await;
    let (status, body) = harness.call(Method::GET, "/admin/api/rights").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut cells: Vec<(String, String, String, bool)> = Vec::new();
    for surface in body["surfaces"].as_array().expect("surfaces") {
        let surface_id = surface["id"].as_str().expect("surface id").to_owned();
        for action in surface["actions"].as_array().expect("actions") {
            let action_id = action["id"].as_str().expect("action id").to_owned();
            for (role, cell) in action["cells"].as_object().expect("cells") {
                if cell["fixed"] == false {
                    cells.push((
                        surface_id.clone(),
                        action_id.clone(),
                        role.clone(),
                        cell["default"].as_bool().expect("default"),
                    ));
                }
            }
        }
    }
    assert_eq!(cells.len(), 52);

    for (surface, action, role, default) in cells {
        let id = format!("{surface}.{action}.{role}");
        let (status, response) = put_cell(&harness, &surface, &action, &role, !default).await;
        assert_eq!(status, StatusCode::OK, "{id}: {response}");

        let (status, get) = harness.call(Method::GET, "/admin/api/rights").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            find_action(&get, &surface, &action)["cells"][&role]["allowed"],
            !default,
            "{id}: GET after PUT"
        );

        // Back to the built-in default: the contract says a missing row means
        // the default, so the override must be deleted, not rewritten.
        let (status, _) = put_cell(&harness, &surface, &action, &role, default).await;
        assert_eq!(status, StatusCode::OK, "{id}: reset");
        assert_eq!(
            stored_cell(&harness, &surface, &action, &role).await,
            None,
            "{id}: reset must delete the override row"
        );
    }
}

#[tokio::test]
async fn every_fixed_cell_is_refused_without_partial_write() {
    let harness = Harness::new().await;
    let overlay_admin = [
        "receiveMedia",
        "viewQueue",
        "viewBoard",
        "triggerPlayback",
        "stopPlayback",
        "addMedia",
        "editOwnMedia",
        "editAnyMedia",
        "moderateQueue",
        "manageMembers",
        "manageInvites",
        "manageSettings",
        "purgeGuild",
    ];
    let mut fixed: Vec<(&str, &str, &str)> = overlay_admin
        .iter()
        .map(|action| ("overlay", *action, "admin"))
        .collect();
    fixed.push(("overlay", "receiveMedia", "guest"));
    fixed.push(("overlay", "receiveMedia", "member"));
    fixed.push(("extension", "pair", "admin"));
    fixed.push(("extension", "send", "admin"));
    for role in ["none", "guest", "member", "admin"] {
        fixed.push(("discord", "info", role));
    }
    assert_eq!(fixed.len(), 21);

    for (surface, action, role) in fixed {
        // A valid cell precedes the fixed one: the whole request must be
        // rejected before anything is written.
        let request = json!({"cells": [
            {"surface": "overlay", "action": "triggerPlayback", "role": "guest", "allowed": true},
            {"surface": surface, "action": action, "role": role, "allowed": false},
        ]});
        let (status, response) = harness
            .call_json(Method::PUT, "/admin/api/rights", &request)
            .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{surface}.{action}.{role}: {response}"
        );
        assert_eq!(response["error"], "fixed_right");
    }

    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM role_rights")
        .fetch_one(harness.db().pool())
        .await
        .expect("comptage");
    assert_eq!(rows, 0, "a refused request must not write its valid cell");
}

#[tokio::test]
async fn setting_the_discord_flag_back_to_true_removes_the_override() {
    let harness = Harness::new().await;

    let (status, body) = set_discord_flag(&harness, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["discordAdminIsAdmin"], false);
    let stored: Option<String> =
        sqlx::query_scalar("SELECT value FROM server_flags WHERE key = 'discordAdminIsAdmin'")
            .fetch_optional(harness.db().pool())
            .await
            .expect("flag stocké");
    assert_eq!(stored.as_deref(), Some("false"));

    // `true` is the built-in default: the row must be deleted so a future
    // default change applies instead of being shadowed.
    let (status, body) = set_discord_flag(&harness, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["discordAdminIsAdmin"], true);
    let stored: Option<String> =
        sqlx::query_scalar("SELECT value FROM server_flags WHERE key = 'discordAdminIsAdmin'")
            .fetch_optional(harness.db().pool())
            .await
            .expect("flag stocké");
    assert_eq!(stored, None);
}

#[tokio::test]
async fn duplicate_cells_are_refused_without_writing() {
    let harness = Harness::new().await;
    let cell = json!({
        "surface": "overlay",
        "action": "triggerPlayback",
        "role": "guest",
        "allowed": true,
    });
    let (status, body) = harness
        .call_json(
            Method::PUT,
            "/admin/api/rights",
            &json!({"cells": [cell.clone(), cell]}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_payload");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM role_rights")
        .fetch_one(harness.db().pool())
        .await
        .expect("comptage");
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn empty_cells_only_audits_one_row() {
    let harness = Harness::new().await;
    let (status, body) = harness
        .call_json(Method::PUT, "/admin/api/rights", &json!({"cells": []}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["discordAdminIsAdmin"], true);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM role_rights")
        .fetch_one(harness.db().pool())
        .await
        .expect("comptage");
    assert_eq!(rows, 0);
    assert_eq!(
        rights_audit_rows(&harness).await,
        vec![(
            "rights.update".to_owned(),
            "PUT".to_owned(),
            "/admin/api/rights".to_owned(),
            200
        )]
    );
}

#[tokio::test]
async fn a_failed_put_still_writes_exactly_one_audit_row() {
    let harness = Harness::new().await;
    let (status, body) = put_cell(&harness, "overlay", "addMedia", "admin", false).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        rights_audit_rows(&harness).await,
        vec![(
            "rights.update".to_owned(),
            "PUT".to_owned(),
            "/admin/api/rights".to_owned(),
            400
        )]
    );
}

#[tokio::test]
async fn a_put_from_a_foreign_origin_is_refused_without_writing() {
    let harness = Harness::new().await;
    let mut request = harness.request_json(
        Method::PUT,
        "/admin/api/rights",
        &json!({"cells": [{
            "surface": "overlay",
            "action": "triggerPlayback",
            "role": "guest",
            "allowed": true,
        }]}),
    );
    request.headers_mut().insert(
        header::ORIGIN,
        header::HeaderValue::from_static("https://evil.example"),
    );
    let (status, _, bytes) = harness.send(request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_or_null(&bytes)["error"], "invalid_origin");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM role_rights")
        .fetch_one(harness.db().pool())
        .await
        .expect("comptage");
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn two_concurrent_puts_on_the_same_cell_do_not_fail() {
    // A file-backed database gives two real SQLite writers, unlike the
    // single-connection in-memory harness.
    let harness = Harness::with_file_db(2).await;
    let (first, second) = tokio::join!(
        put_cell(&harness, "overlay", "triggerPlayback", "guest", true),
        put_cell(&harness, "overlay", "triggerPlayback", "guest", false),
    );
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(second.0, StatusCode::OK, "{}", second.1);

    // Last writer wins; the stored state stays consistent with the GET.
    let (status, body) = harness.call(Method::GET, "/admin/api/rights").await;
    assert_eq!(status, StatusCode::OK);
    let allowed = find_action(&body, "overlay", "triggerPlayback")["cells"]["guest"]["allowed"]
        .as_bool()
        .expect("allowed");
    assert_eq!(
        stored_cell(&harness, "overlay", "triggerPlayback", "guest").await,
        if allowed { Some(1) } else { None }
    );
}
