//! Tests in-process des routes `/overlay/*` (Phase 3b).
//!
//! Ces tests montent le routeur *complet* (`crate::app::router`) pour exercer
//! la chaîne de middlewares réelle (body limit, normalisation d'erreurs, CORS,
//! compression, rate limiting) en plus des handlers overlay. Aucun réseau :
//! l'ingestion média (POST items avec URL) n'est pas testée ici, elle dépend
//! de `lc-media`/ffmpeg (Phase 5b).
//!
//! Convention : chaque test ouvre sa propre base SQLite en mémoire et son
//! propre `FixedClock`, pour rester déterministe et parallélisable.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use lc_db::{Db, DbConfig};
use lc_domain::{
    FixedClock, GuildId, GuildInvite, GuildMember, GuildMemberId, GuildRole, JobStatus, MediaAsset,
    MediaAssetId, MediaBoardItem, MediaBoardItemId, MediaKind, MediaStatus, OverlayClient,
    OverlayClientId, OverlaySessionMode, PairingCode, PairingCodeEntry, PairingMode, PlaybackJob,
    PlaybackJobId,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use time::{Duration, UtcDateTime};
use tower::ServiceExt as _;

use crate::app::AppState;
use crate::config::Config;
use crate::shutdown::Shutdown;

use super::auth;

/// Secret HMAC fixe des tests (jamais utilisé en production).
const MEDIA_SECRET: &str = "secret-de-test-overlay";
/// Jeton Bearer d'un client de test.
const BEARER_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// Deuxième jeton (client d'une autre guilde).
const OTHER_TOKEN: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

/// Instant figé des tests (2026-11-10T12:00:00Z).
fn fixed_now() -> UtcDateTime {
    time::macros::utc_datetime!(2026-11-10 12:00:00)
}

/// Secondes UNIX de l'horloge de test.
fn fixed_now_secs() -> u64 {
    u64::try_from(fixed_now().unix_timestamp()).expect("horodatage positif")
}

/// Guilde principale des tests.
fn guild() -> GuildId {
    GuildId::parse("123456789012345678").expect("guild id valide")
}

/// Autre guilde (isolation des contrôles d'appartenance).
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

/// Base mémoire + routeur complet avec horloge figée.
async fn harness(media_dir: &Path) -> (Router, Db) {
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
    (crate::app::router(state), db)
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

/// Construit une requête JSON (ou vide) avec Bearer optionnel.
fn request(method: Method, uri: &str, token: Option<&str>, body: Option<&Value>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            builder
                .body(Body::from(serde_json::to_vec(body).expect("JSON")))
                .expect("requête valide")
        }
        None => builder.body(Body::empty()).expect("requête valide"),
    }
}

/// Corps JSON décodé.
fn body_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("corps JSON")
}

/// Construit une requete avec un corps brut (JSON malforme volontaire).
fn raw_request(method: Method, uri: &str, token: Option<&str>, raw: &str) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder
        .body(Body::from(raw.to_owned()))
        .expect("requete valide")
}

/// Client overlay de test (jeton haché SHA-256).
fn make_client(
    guild_id: &GuildId,
    label: &str,
    token: &str,
    session_mode: OverlaySessionMode,
    author: Option<&str>,
) -> OverlayClient {
    let now = fixed_now();
    OverlayClient {
        id: OverlayClientId::new_v4(),
        guild_id: guild_id.clone(),
        label: label.to_owned(),
        token_hash: auth::hash_token(token),
        session_mode,
        default_author_name: author.map(str::to_owned),
        default_author_image: None,
        created_by_discord_user_id: Some("4242".to_owned()),
        device_hash: None,
        last_seen_at: None,
        created_at: now,
        revoked_at: None,
    }
}

/// Code d'appairage de test.
fn pairing_entry(
    code: &str,
    guild_id: &GuildId,
    mode: PairingMode,
    grants_admin: bool,
    author: Option<&str>,
    expires_at: Option<UtcDateTime>,
) -> PairingCodeEntry {
    PairingCodeEntry {
        code: PairingCode::parse(code).expect("code valide"),
        guild_id: guild_id.clone(),
        mode,
        grants_admin,
        created_by_discord_user_id: "4242".to_owned(),
        author_name: author.map(str::to_owned),
        author_image: None,
        expires_at,
        used_at: None,
        created_at: fixed_now() - Duration::minutes(1),
    }
}

/// Invitation de test (aucune identité Discord).
fn invite_entry(
    code: &str,
    guild_id: &GuildId,
    role: GuildRole,
    member_id: Option<GuildMemberId>,
    max_uses: Option<i64>,
) -> GuildInvite {
    GuildInvite {
        code: PairingCode::parse(code).expect("code valide"),
        guild_id: guild_id.clone(),
        role,
        member_id,
        max_uses,
        use_count: 0,
        created_by_member_id: None,
        expires_at: None,
        revoked_at: None,
        created_at: fixed_now() - Duration::minutes(1),
    }
}

/// Insère un média READY pointant sur un fichier réel du répertoire média.
async fn insert_asset(
    db: &Db,
    media_dir: &Path,
    file_name: &str,
    mime: &str,
    kind: MediaKind,
    bytes: &[u8],
    expires_at: UtcDateTime,
) -> MediaAsset {
    let path = media_dir.join(file_name);
    tokio::fs::write(&path, bytes)
        .await
        .expect("écriture média");
    let now = fixed_now();
    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: format!("hash-{file_name}"),
        source_url: format!("https://example.test/{file_name}"),
        source_title: None,
        kind,
        mime: mime.to_owned(),
        duration_sec: Some(30),
        duration_cs: Some(3000),
        width: None,
        height: None,
        is_vertical: false,
        crop: None,
        storage_path: path.to_string_lossy().into_owned(),
        size_bytes: i64::try_from(bytes.len()).expect("taille"),
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: now,
        expires_at,
        created_at: now,
    };
    db.media_assets()
        .insert(&asset)
        .await
        .expect("insertion média");
    asset
}

/// Insère un job de lecture `PENDING` référençant l'asset (binding média → guilde).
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
        duration_sec: 30,
        duration_cs: Some(3000),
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

/// Insère un item de board.
async fn insert_item(
    db: &Db,
    guild_id: &GuildId,
    asset: &MediaAsset,
    title: Option<&str>,
    message: Option<&str>,
    created_at: UtcDateTime,
) -> MediaBoardItem {
    let item = MediaBoardItem {
        id: MediaBoardItemId::new_v4(),
        guild_id: guild_id.clone(),
        media_asset_id: asset.id,
        title: title.map(str::to_owned),
        message: message.map(str::to_owned),
        created_by_discord_user_id: Some("4242".to_owned()),
        created_by_name: Some("Alice".to_owned()),
        created_at,
        artwork_asset_id: None,
        artwork_on_overlay: false,
        display_duration_sec: None,
        display_scale_percent: None,
        start_offset_cs: None,
    };
    db.media_board()
        .create(&item)
        .await
        .expect("insertion item");
    item
}

/// Insère un item de board dont l'auteur est un membre et/ou un compte Discord.
async fn insert_item_by(
    db: &Db,
    guild_id: &GuildId,
    asset: &MediaAsset,
    title: &str,
    created_by_discord_user_id: Option<&str>,
    created_by_name: &str,
    created_by_member_id: Option<GuildMemberId>,
) -> MediaBoardItem {
    let item = MediaBoardItem {
        id: MediaBoardItemId::new_v4(),
        guild_id: guild_id.clone(),
        media_asset_id: asset.id,
        title: Some(title.to_owned()),
        message: None,
        created_by_discord_user_id: created_by_discord_user_id.map(str::to_owned),
        created_by_name: Some(created_by_name.to_owned()),
        created_at: fixed_now(),
        artwork_asset_id: None,
        artwork_on_overlay: false,
        display_duration_sec: None,
        display_scale_percent: None,
        start_offset_cs: None,
    };
    db.media_board()
        .create(&item)
        .await
        .expect("insertion item");
    if let Some(member_id) = created_by_member_id {
        db.media_board()
            .set_creator_member(item.id, member_id)
            .await
            .expect("auteur membre");
    }
    item
}

/// Membre `Member` de la guilde des fixtures, auteur des médias de board.
async fn attach_member(db: &Db, display_name: &str) -> lc_domain::GuildMemberId {
    let member = lc_domain::GuildMember {
        id: GuildMemberId::new_v4(),
        guild_id: guild(),
        display_name: display_name.to_owned(),
        avatar: None,
        role: lc_domain::GuildRole::Member,
        created_at: fixed_now(),
        removed_at: None,
        discord_user_id: Some("4242".to_owned()),
        profile_custom: false,
        discord_synced_at: None,
    };
    db.guild_members()
        .create(&member)
        .await
        .expect("insertion membre");
    member.id
}

/// Rattache `client` à `member` : les médias du client lui appartiennent.
async fn link_member(db: &Db, client: &OverlayClient, member: GuildMemberId) {
    db.overlay_clients()
        .set_member(client.id, member)
        .await
        .expect("lien membre");
}

/// URL média signée (format protocole v2).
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

/// URL de média du board signée (`board:` namespace).
fn signed_board_uri(asset: &MediaAsset, client: &OverlayClient, exp: u64) -> String {
    let asset_key = asset.id.to_canonical();
    let client_key = client.id.to_canonical();
    let signature = crate::media_url::sign(
        MEDIA_SECRET.as_bytes(),
        &format!("board:{asset_key}"),
        &client_key,
        exp,
    )
    .expect("signature HMAC board");
    format!(
        "/overlay/media-board/media/{asset_key}?clientId={client_key}&exp={exp}&sig={signature}"
    )
}

// --------------------------------------------------------------------------
// POST /overlay/pair/consume
// --------------------------------------------------------------------------

#[tokio::test]
async fn pair_consume_creates_client_and_returns_legacy_payload() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let code = pairing_entry(
        "ABC123",
        &guild(),
        PairingMode::Normal,
        false,
        Some("Alice"),
        Some(fixed_now() + Duration::minutes(5)),
    );
    db.pairing_codes().create(&code).await.expect("code créé");

    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "  abc123 ", "deviceName": " Poste salon "})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    let token = body["clientToken"].as_str().expect("token").to_owned();
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(body["deviceName"], "Poste salon");
    assert_eq!(body["authorName"], "Alice");
    assert_eq!(body["sessionMode"], "normal");
    assert_eq!(body["protocolVersion"], 2);
    assert_eq!(body["apiBaseUrl"], "http://127.0.0.1:8099");
    assert_eq!(body["guildId"], guild().as_str());
    let client_id = body["clientId"].as_str().expect("clientId");

    // Le token brut n'est pas stocké : seul son SHA-256 l'est.
    let stored = db
        .overlay_clients()
        .get(OverlayClientId::parse(client_id).expect("uuid client"))
        .await
        .expect("lecture client")
        .expect("client créé");
    assert_eq!(stored.token_hash, auth::hash_token(&token));
    assert_eq!(stored.label, "Poste salon");
    assert_eq!(stored.session_mode, OverlaySessionMode::Normal);

    // Un code ne se consomme qu'une fois.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "ABC123"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(&bytes)["error"],
        "pairing_code_invalid_or_expired"
    );
}

#[tokio::test]
async fn pair_consume_rejects_missing_and_expired_codes() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;

    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"deviceName": "Poste"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes)["error"], "invalid_payload");

    db.pairing_codes()
        .create(&pairing_entry(
            "EXPIRED",
            &guild(),
            PairingMode::Normal,
            false,
            Some("Alice"),
            Some(fixed_now() - Duration::minutes(1)),
        ))
        .await
        .expect("code expiré créé");
    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "EXPIRED"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(&bytes)["error"],
        "pairing_code_invalid_or_expired"
    );
}

#[tokio::test]
async fn pair_consume_honors_invite_read_only_and_default_label() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    db.pairing_codes()
        .create(&pairing_entry(
            "INVITE",
            &guild(),
            PairingMode::InviteReadOnly,
            false,
            None,
            None,
        ))
        .await
        .expect("code invité créé");

    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "invite", "displayName": "Invité"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["sessionMode"], "invite_read_only");
    assert_eq!(body["deviceName"], "Overlay-User");
    assert_eq!(body["displayName"], "Invité");
    assert!(body["authorName"].is_null());

    let client_id =
        OverlayClientId::parse(body["clientId"].as_str().expect("clientId")).expect("uuid");
    let stored = db
        .overlay_clients()
        .get(client_id)
        .await
        .expect("lecture")
        .expect("client");
    assert_eq!(stored.session_mode, OverlaySessionMode::InviteReadOnly);
}

#[tokio::test]
async fn pair_consume_revokes_previous_client_with_same_label() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let previous = make_client(
        &guild(),
        "Poste salon",
        "previous-token",
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&previous)
        .await
        .expect("client précédent");
    db.pairing_codes()
        .create(&pairing_entry(
            "REVOKE",
            &guild(),
            PairingMode::Normal,
            false,
            Some("Alice"),
            None,
        ))
        .await
        .expect("code créé");

    let (status, _, _) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "REVOKE", "deviceName": "Poste salon"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let previous = db
        .overlay_clients()
        .get(previous.id)
        .await
        .expect("lecture")
        .expect("client");
    assert!(previous.revoked_at.is_some());
}

#[tokio::test]
async fn pair_consume_personal_code_does_not_revoke_another_creators_client() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let mut previous = make_client(
        &guild(),
        "Poste salon",
        "previous-token",
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    previous.created_by_discord_user_id = Some("9999".to_owned());
    db.overlay_clients()
        .create(&previous)
        .await
        .expect("client précédent");
    db.pairing_codes()
        .create(&pairing_entry(
            "OTHERUSER",
            &guild(),
            PairingMode::Normal,
            false,
            Some("Alice"),
            None,
        ))
        .await
        .expect("code créé");

    let (status, _, _) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "OTHERUSER", "deviceName": "Poste salon"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let previous = db
        .overlay_clients()
        .get(previous.id)
        .await
        .expect("lecture")
        .expect("client");
    assert!(previous.revoked_at.is_none());
}

#[tokio::test]
async fn pair_consume_invite_requires_a_display_name_without_consuming() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let invite = invite_entry("K7QXM2PD", &guild(), GuildRole::Member, None, Some(2));
    db.guild_invites()
        .create(&invite)
        .await
        .expect("invitation créée");

    // Un nom vide (ou uniquement des espaces) est refusé et ne consomme rien.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "k7qx-m2pd", "displayName": "   "})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes)["error"], "display_name_required");
    let stored = db
        .guild_invites()
        .get(&invite.code)
        .await
        .expect("lecture invitation")
        .expect("invitation conservée");
    assert_eq!(stored.use_count, 0, "le refus ne consomme pas l'invitation");

    // Avec un pseudo, l'invitation est consommée et le membre le reçoit.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "k7qx-m2pd", "displayName": "  Léa   B. "})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["displayName"], "Léa B.");
    assert_eq!(body["role"], "member");
    let stored = db
        .guild_invites()
        .get(&invite.code)
        .await
        .expect("lecture invitation")
        .expect("invitation conservée");
    assert_eq!(stored.use_count, 1);

    let client_id =
        OverlayClientId::parse(body["clientId"].as_str().expect("clientId")).expect("uuid");
    let client = db
        .overlay_clients()
        .get(client_id)
        .await
        .expect("lecture client")
        .expect("client créé");
    assert_eq!(client.default_author_name.as_deref(), Some("Léa B."));
    assert!(client.default_author_image.is_none());
}

#[tokio::test]
async fn pair_consume_pair_code_falls_back_to_the_discord_author() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let mut code = pairing_entry(
        "DISC42",
        &guild(),
        PairingMode::Normal,
        false,
        Some("Discordeur"),
        Some(fixed_now() + Duration::minutes(5)),
    );
    code.author_image = Some("https://cdn.example/avatar.png".to_owned());
    db.pairing_codes().create(&code).await.expect("code créé");

    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "DISC42"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["displayName"], "Discordeur");
    assert_eq!(body["role"], "member");

    let member_id =
        GuildMemberId::parse(body["memberId"].as_str().expect("memberId")).expect("uuid");
    let member = db
        .guild_members()
        .get(member_id)
        .await
        .expect("lecture membre")
        .expect("membre créé");
    assert_eq!(member.display_name, "Discordeur");
    assert_eq!(
        member.avatar.as_deref(),
        Some("https://cdn.example/avatar.png")
    );

    let client_id =
        OverlayClientId::parse(body["clientId"].as_str().expect("clientId")).expect("uuid");
    let client = db
        .overlay_clients()
        .get(client_id)
        .await
        .expect("lecture client")
        .expect("client créé");
    assert_eq!(client.default_author_name.as_deref(), Some("Discordeur"));
    assert_eq!(
        client.default_author_image.as_deref(),
        Some("https://cdn.example/avatar.png")
    );
}

#[tokio::test]
async fn pair_consume_personal_pair_code_uses_the_discord_identity() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let mut code = pairing_entry(
        "TYPED42",
        &guild(),
        PairingMode::Normal,
        false,
        Some("Discordeur"),
        Some(fixed_now() + Duration::minutes(5)),
    );
    code.author_image = Some("https://cdn.example/discord.png".to_owned());
    db.pairing_codes().create(&code).await.expect("code créé");

    // The overlay always sends its device profile: a personal code ignores it.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({
                "code": "TYPED42",
                "displayName": "  Léa  ",
                "avatar": " https://typed.example/lea.png ",
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["displayName"], "Discordeur");

    let member_id =
        GuildMemberId::parse(body["memberId"].as_str().expect("memberId")).expect("uuid");
    let member = db
        .guild_members()
        .get(member_id)
        .await
        .expect("lecture membre")
        .expect("membre créé");
    assert_eq!(member.display_name, "Discordeur");
    assert_eq!(
        member.avatar.as_deref(),
        Some("https://cdn.example/discord.png")
    );
    assert_eq!(member.discord_user_id.as_deref(), Some("4242"));
    assert!(member.follows_discord());
    assert_eq!(member.discord_synced_at, Some(fixed_now()));

    let client_id =
        OverlayClientId::parse(body["clientId"].as_str().expect("clientId")).expect("uuid");
    let client = db
        .overlay_clients()
        .get(client_id)
        .await
        .expect("lecture client")
        .expect("client créé");
    assert_eq!(client.default_author_name.as_deref(), Some("Discordeur"));
    assert_eq!(
        client.default_author_image.as_deref(),
        Some("https://cdn.example/discord.png")
    );
}

#[tokio::test]
async fn pair_consume_personal_pair_code_reuses_the_linked_member() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    for code in ["FIRST1", "AGAIN2"] {
        db.pairing_codes()
            .create(&pairing_entry(
                code,
                &guild(),
                PairingMode::Normal,
                false,
                Some("Discordeur"),
                Some(fixed_now() + Duration::minutes(5)),
            ))
            .await
            .expect("code créé");
    }
    let pair = |code: &'static str, device: &'static str| {
        let app = app.clone();
        async move {
            let (status, _, bytes) = send(
                &app,
                request(
                    Method::POST,
                    "/overlay/pair/consume",
                    None,
                    Some(&json!({"code": code, "deviceName": device})),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            body_json(&bytes)
        }
    };
    let first = pair("FIRST1", "PC salon").await;
    let first_member =
        GuildMemberId::parse(first["memberId"].as_str().expect("memberId")).expect("uuid");
    // An admin promoted the member meanwhile: pairing again keeps the role.
    db.guild_members()
        .set_role(first_member, GuildRole::Admin)
        .await
        .expect("rôle");
    // The member picked their own pseudo: the same account pairing again
    // proves it, so the Discord identity takes the profile back.
    db.guild_members()
        .update_profile(first_member, "Pseudo maison", None)
        .await
        .expect("profil");

    let second = pair("AGAIN2", "PC bureau").await;
    assert_eq!(second["memberId"], first["memberId"]);
    assert_eq!(second["role"], "admin");
    assert_eq!(second["displayName"], "Discordeur");
    let members = db
        .guild_members()
        .list_by_guild(&guild())
        .await
        .expect("membres");
    assert_eq!(members.len(), 1, "same Discord account, same member");
    let member = db
        .guild_members()
        .get(first_member)
        .await
        .expect("lecture membre")
        .expect("membre");
    assert_eq!(member.display_name, "Discordeur");
    assert!(member.follows_discord());
    let devices = db
        .overlay_clients()
        .list_active_by_member(first_member)
        .await
        .expect("overlays");
    assert_eq!(devices.len(), 2);
}

#[tokio::test]
async fn pair_consume_read_only_invitation_never_uses_its_author() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let code = pairing_entry(
        "GUEST7",
        &guild(),
        PairingMode::InviteReadOnly,
        false,
        Some("Admin Discord"),
        None,
    );
    db.pairing_codes().create(&code).await.expect("code créé");

    // Without a typed name, the author's identity is not borrowed.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "GUEST7"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes)["error"], "display_name_required");

    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "GUEST7", "displayName": "Spectateur"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["displayName"], "Spectateur");
    let member_id =
        GuildMemberId::parse(body["memberId"].as_str().expect("memberId")).expect("uuid");
    let member = db
        .guild_members()
        .get(member_id)
        .await
        .expect("lecture membre")
        .expect("membre créé");
    assert_eq!(member.discord_user_id, None);
    assert!(member.profile_custom);
}

#[tokio::test]
async fn pair_consume_pair_code_without_any_name_is_refused_without_consuming() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let code = pairing_entry(
        "NONAME",
        &guild(),
        PairingMode::Normal,
        false,
        None,
        Some(fixed_now() + Duration::minutes(5)),
    );
    db.pairing_codes().create(&code).await.expect("code créé");

    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "NONAME"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes)["error"], "display_name_required");
    let stored = db
        .pairing_codes()
        .get(&code.code)
        .await
        .expect("lecture code")
        .expect("code conservé");
    assert!(stored.used_at.is_none(), "le refus ne consomme pas le code");
}

#[tokio::test]
async fn pair_consume_device_code_needs_no_display_name() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let member = GuildMember {
        id: GuildMemberId::new_v4(),
        guild_id: guild(),
        display_name: "Porteur".to_owned(),
        avatar: Some("https://cdn.example/porteur.png".to_owned()),
        role: GuildRole::Member,
        created_at: fixed_now() - Duration::minutes(5),
        removed_at: None,
        discord_user_id: None,
        profile_custom: true,
        discord_synced_at: None,
    };
    db.guild_members()
        .create(&member)
        .await
        .expect("membre créé");
    let invite = invite_entry(
        "DEVICE22",
        &guild(),
        GuildRole::Member,
        Some(member.id),
        Some(1),
    );
    db.guild_invites()
        .create(&invite)
        .await
        .expect("code appareil créé");

    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "DEVICE22"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["displayName"], "Porteur");
    assert_eq!(body["memberId"], member.id.to_canonical());
    assert_eq!(body["role"], "member");

    let client_id =
        OverlayClientId::parse(body["clientId"].as_str().expect("clientId")).expect("uuid");
    let client = db
        .overlay_clients()
        .get(client_id)
        .await
        .expect("lecture client")
        .expect("client créé");
    assert_eq!(client.default_author_name.as_deref(), Some("Porteur"));
    assert_eq!(
        client.default_author_image.as_deref(),
        Some("https://cdn.example/porteur.png")
    );
}

#[tokio::test]
async fn pair_consume_admin_pairing_code_grants_admin() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let code = pairing_entry(
        "ADMIN42",
        &guild(),
        PairingMode::Normal,
        true,
        Some("Chef"),
        Some(fixed_now() + Duration::minutes(5)),
    );
    db.pairing_codes()
        .create(&code)
        .await
        .expect("code admin créé");

    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "ADMIN42"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["role"], "admin");
    assert_eq!(body["sessionMode"], "normal");

    let member_id =
        GuildMemberId::parse(body["memberId"].as_str().expect("memberId")).expect("uuid");
    let member = db
        .guild_members()
        .get(member_id)
        .await
        .expect("lecture membre")
        .expect("membre créé");
    assert_eq!(member.role, GuildRole::Admin);
}

#[tokio::test]
async fn pair_consume_code_without_grants_admin_creates_a_member() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    // Le code d'un administrateur Discord dont le drapeau
    // `discordAdminIsAdmin` est désactivé : `grants_admin = false`, donc le
    // rôle suit le mode normal (`member`).
    let code = pairing_entry(
        "MEMBER42",
        &guild(),
        PairingMode::Normal,
        false,
        Some("Chef"),
        Some(fixed_now() + Duration::minutes(5)),
    );
    db.pairing_codes()
        .create(&code)
        .await
        .expect("code membre créé");

    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/pair/consume",
            None,
            Some(&json!({"code": "MEMBER42"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["role"], "member");
    assert_eq!(body["sessionMode"], "normal");

    let member_id =
        GuildMemberId::parse(body["memberId"].as_str().expect("memberId")).expect("uuid");
    let member = db
        .guild_members()
        .get(member_id)
        .await
        .expect("lecture membre")
        .expect("membre créé");
    assert_eq!(member.role, GuildRole::Member);
}

// --------------------------------------------------------------------------
// GET /overlay/media/{assetId}
// --------------------------------------------------------------------------

#[tokio::test]
async fn signed_media_serves_file_with_legacy_headers_and_range() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let bytes = b"0123456789abcdef";
    let asset = insert_asset(
        &db,
        dir.path(),
        "clip.mp4",
        "video/mp4",
        MediaKind::Video,
        bytes,
        fixed_now() + Duration::hours(12),
    )
    .await;
    let client = make_client(
        &guild(),
        "Poste",
        "media-token",
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client média");
    insert_playback_job(&db, &guild(), asset.id).await;
    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);

    let (status, headers, body) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, bytes);
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");

    // `HEAD` (géré par la route `get` d'axum) : aucun corps.
    let (status, headers, body) = send(&app, request(Method::HEAD, &uri, None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(headers[header::CONTENT_LENGTH], bytes.len().to_string());

    // Range → 206 + Content-Range, corps partiel. `tower-http` ne compresse
    // jamais une réponse `Content-Range` : on vérifie qu'aucun encodage n'est
    // appliqué même si le client annonce gzip.
    let mut range_request = request(Method::GET, &uri, None, None);
    range_request.headers_mut().insert(
        header::RANGE,
        axum::http::HeaderValue::from_static("bytes=2-5"),
    );
    range_request.headers_mut().insert(
        header::ACCEPT_ENCODING,
        axum::http::HeaderValue::from_static("gzip"),
    );
    let (status, headers, body) = send(&app, range_request).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"2345");
    assert_eq!(
        headers[header::CONTENT_RANGE],
        format!("bytes 2-5/{}", bytes.len())
    );
    assert!(!headers.contains_key(header::CONTENT_ENCODING));

    // Range invalide → 416 (`Content-Range: bytes */total` conservé).
    let mut invalid_range = request(Method::GET, &uri, None, None);
    invalid_range.headers_mut().insert(
        header::RANGE,
        axum::http::HeaderValue::from_static("bytes=99-"),
    );
    let (status, headers, _) = send(&app, invalid_range).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        headers[header::CONTENT_RANGE],
        format!("bytes */{}", bytes.len())
    );
}

#[tokio::test]
async fn signed_media_requires_a_playback_job_in_the_client_guild() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let asset = insert_asset(
        &db,
        dir.path(),
        "binding.mp4",
        "video/mp4",
        MediaKind::Video,
        b"binding",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let client = make_client(
        &guild(),
        "Poste",
        "binding-token",
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client média");
    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);

    // Sans job de la guilde, le média n'est pas accessible (parité legacy 403).
    let (status, _, bytes) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "forbidden");

    // Un job d'une autre guilde ne suffit pas.
    insert_playback_job(&db, &other_guild(), asset.id).await;
    let (status, _, bytes) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "forbidden");

    // Un job de la guilde du client ouvre l'accès.
    insert_playback_job(&db, &guild(), asset.id).await;
    let (status, _, body) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"binding");
}

#[tokio::test]
async fn an_audio_picture_is_served_only_when_shown_on_overlays() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let audio = insert_asset(
        &db,
        dir.path(),
        "song.mp3",
        "audio/mpeg",
        MediaKind::Audio,
        b"song",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let picture = insert_asset(
        &db,
        dir.path(),
        "song.jpg",
        "image/jpeg",
        MediaKind::Image,
        b"picture",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let client = make_client(
        &guild(),
        "Poste",
        "artwork-token",
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients().create(&client).await.expect("client");
    let item = insert_item(&db, &guild(), &audio, None, None, fixed_now()).await;
    db.media_board()
        .set_artwork(item.id, Some(picture.id))
        .await
        .expect("image");
    let uri = signed_uri(&picture, &client, fixed_now_secs() + 300);

    let (status, _, _) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "case décochée");

    db.media_board()
        .set_artwork_on_overlay(item.id, true)
        .await
        .expect("case cochée");
    let (status, _, body) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"picture");

    // A client of another guild is still refused.
    let stranger = make_client(
        &other_guild(),
        "Autre",
        "artwork-stranger",
        OverlaySessionMode::Normal,
        None,
    );
    db.overlay_clients()
        .create(&stranger)
        .await
        .expect("client");
    let uri = signed_uri(&picture, &stranger, fixed_now_secs() + 300);
    let (status, _, _) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn signed_media_rejects_bad_signature_expiry_and_missing_params() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let asset = insert_asset(
        &db,
        dir.path(),
        "clip.mp4",
        "video/mp4",
        MediaKind::Video,
        b"payload",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let client = make_client(
        &guild(),
        "Poste",
        "media-token",
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client média");

    // Paramètres absents.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            &format!("/overlay/media/{}", asset.id.to_canonical()),
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_invalid");

    // Signature falsifiée.
    let uri = format!(
        "/overlay/media/{}?clientId={}&exp={}&sig={}",
        asset.id.to_canonical(),
        client.id.to_canonical(),
        fixed_now_secs() + 300,
        "0".repeat(64)
    );
    let (status, _, bytes) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_invalid");

    // `exp` mal formé.
    let uri = format!(
        "/overlay/media/{}?clientId={}&exp=demain&sig={}",
        asset.id.to_canonical(),
        client.id.to_canonical(),
        "0".repeat(64)
    );
    let (status, _, _) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Signature valide mais exp dépassée.
    let uri = signed_uri(&asset, &client, fixed_now_secs() - 10);
    let (status, _, bytes) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_expired");

    // Asset inconnu (UUID valide) → 404 media_not_found.
    let unknown = MediaAssetId::new_v4();
    let signature = crate::media_url::sign(
        MEDIA_SECRET.as_bytes(),
        &unknown.to_canonical(),
        &client.id.to_canonical(),
        fixed_now_secs() + 300,
    )
    .expect("signature");
    let uri = format!(
        "/overlay/media/{}?clientId={}&exp={}&sig={}",
        unknown.to_canonical(),
        client.id.to_canonical(),
        fixed_now_secs() + 300,
        signature
    );
    let (status, _, bytes) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&bytes)["error"], "media_not_found");
}

#[tokio::test]
async fn signed_media_rejects_revoked_client_and_expired_asset() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let asset = insert_asset(
        &db,
        dir.path(),
        "clip.mp4",
        "video/mp4",
        MediaKind::Video,
        b"payload",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let client = make_client(
        &guild(),
        "Poste",
        "media-token",
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client média");
    db.overlay_clients()
        .revoke(client.id, fixed_now())
        .await
        .expect("révocation");

    let uri = signed_uri(&asset, &client, fixed_now_secs() + 300);
    let (status, _, bytes) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_invalid");

    // Asset expiré → 404 media_not_found (après réactivation du client).
    let fresh_client = make_client(
        &guild(),
        "Poste 2",
        "media-token-2",
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&fresh_client)
        .await
        .expect("client frais");
    let expired_asset = insert_asset(
        &db,
        dir.path(),
        "expired.mp4",
        "video/mp4",
        MediaKind::Video,
        b"payload",
        fixed_now() - Duration::minutes(1),
    )
    .await;
    let uri = signed_uri(&expired_asset, &fresh_client, fixed_now_secs() + 300);
    let (status, _, bytes) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&bytes)["error"], "media_not_found");
}

#[tokio::test]
async fn signed_media_missing_or_escaped_file_is_rejected() {
    let dir = TempDir::new().expect("tempdir");
    let outside = TempDir::new().expect("tempdir hors zone");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        "media-token",
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client média");

    // Fichier absent.
    let now = fixed_now();
    let missing = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: "hash-missing".to_owned(),
        source_url: "https://example.test/missing.mp4".to_owned(),
        source_title: None,
        kind: MediaKind::Video,
        mime: "video/mp4".to_owned(),
        duration_sec: Some(1),
        duration_cs: Some(100),
        width: None,
        height: None,
        is_vertical: false,
        crop: None,
        storage_path: dir.path().join("absent.mp4").to_string_lossy().into_owned(),
        size_bytes: 1,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: now,
        expires_at: now + Duration::hours(12),
        created_at: now,
    };
    db.media_assets()
        .insert(&missing)
        .await
        .expect("asset manquant");
    insert_playback_job(&db, &guild(), missing.id).await;
    let uri = signed_uri(&missing, &client, fixed_now_secs() + 300);
    let (status, _, bytes) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&bytes)["error"], "media_not_found_on_disk");

    // Fichier hors de MEDIA_STORAGE_DIR (traversée refusée).
    let escaped_path = outside.path().join("escape.mp4");
    tokio::fs::write(&escaped_path, b"evil")
        .await
        .expect("écriture hors zone");
    let escaped = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: "hash-escaped".to_owned(),
        source_url: "https://example.test/escape.mp4".to_owned(),
        source_title: None,
        kind: MediaKind::Video,
        mime: "video/mp4".to_owned(),
        duration_sec: Some(1),
        duration_cs: Some(100),
        width: None,
        height: None,
        is_vertical: false,
        crop: None,
        storage_path: escaped_path.to_string_lossy().into_owned(),
        size_bytes: 4,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: now,
        expires_at: now + Duration::hours(12),
        created_at: now,
    };
    db.media_assets()
        .insert(&escaped)
        .await
        .expect("asset hors zone");
    insert_playback_job(&db, &guild(), escaped.id).await;
    let uri = signed_uri(&escaped, &client, fixed_now_secs() + 300);
    let (status, _, bytes) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&bytes)["error"], "media_not_found_on_disk");
}

// --------------------------------------------------------------------------
// /overlay/media-board/*
// --------------------------------------------------------------------------

#[tokio::test]
async fn media_board_requires_bearer_token_only() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");

    let (status, _, bytes) = send(
        &app,
        request(Method::GET, "/overlay/media-board/items", None, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(&bytes)["error"], "unauthorized");

    // Le repli `?token=` a été supprimé : un jeton valide en query n'est plus
    // accepté sur aucune route board.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            &format!("/overlay/media-board/items?token={BEARER_TOKEN}"),
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(&bytes)["error"], "unauthorized");

    // Mauvais jeton.
    let (status, _, _) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items",
            Some("mauvais-jeton"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Bon jeton.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["total"], 0);
    assert_eq!(body["limit"], 50);
    assert!(body["nextCursor"].is_null());
    assert!(body.get("offset").is_none());

    // `guildId` d'une autre guilde → 403.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            &format!(
                "/overlay/media-board/items?guildId={}",
                other_guild().as_str()
            ),
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "forbidden");
}

#[tokio::test]
async fn media_board_lists_filters_and_paginates() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");

    let asset_a = insert_asset(
        &db,
        dir.path(),
        "alpha.mp4",
        "video/mp4",
        MediaKind::Video,
        b"aaa",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let asset_b = insert_asset(
        &db,
        dir.path(),
        "beta.mp4",
        "video/mp4",
        MediaKind::Video,
        b"bbb",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let asset_c = insert_asset(
        &db,
        dir.path(),
        "clip-gamma.mp4",
        "video/mp4",
        MediaKind::Video,
        b"ccc",
        fixed_now() + Duration::hours(12),
    )
    .await;
    insert_item(
        &db,
        &guild(),
        &asset_a,
        Some("Alpha"),
        None,
        fixed_now() - Duration::minutes(3),
    )
    .await;
    insert_item(
        &db,
        &guild(),
        &asset_b,
        Some("Beta"),
        Some("deux"),
        fixed_now() - Duration::minutes(2),
    )
    .await;
    insert_item(
        &db,
        &guild(),
        &asset_c,
        Some("Gamma"),
        None,
        fixed_now() - Duration::minutes(1),
    )
    .await;

    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["total"], 3);
    assert_eq!(body["items"].as_array().expect("items").len(), 3);
    assert_eq!(body["items"][0]["title"], "Gamma");
    assert_eq!(body["items"][0]["media"]["mime"], "video/mp4");
    assert_eq!(body["items"][0]["media"]["kind"], "video");
    assert_eq!(body["items"][0]["createdByName"], "Alice");
    assert!(body["items"][0]["createdAt"]
        .as_str()
        .expect("createdAt")
        .ends_with('Z'));

    // Chaque item porte une URL de média signée pour le client demandeur.
    let expected_exp = fixed_now_secs() + 3600;
    let media_url = body["items"][0]["mediaUrl"]
        .as_str()
        .expect("mediaUrl signée");
    assert!(
        media_url.starts_with("http://127.0.0.1:8099/overlay/media-board/media/"),
        "{media_url}"
    );
    assert!(
        media_url.contains(&format!("clientId={}", client.id.to_canonical())),
        "{media_url}"
    );
    assert_eq!(
        body["items"][0]["mediaUrlExpiresAt"],
        json!(expected_exp * 1000)
    );
    let path = media_url
        .strip_prefix("http://127.0.0.1:8099")
        .expect("origine API");
    let (status, headers, fetched) = send(&app, request(Method::GET, path, None, None)).await;
    assert_eq!(status, StatusCode::OK, "{fetched:?}");
    assert_eq!(fetched, b"ccc");
    // Board media stay in the client's cache until their URL expires.
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=3600, immutable"
    );
    let mut ranged = request(Method::GET, path, None, None);
    ranged.headers_mut().insert(
        header::RANGE,
        axum::http::HeaderValue::from_static("bytes=1-2"),
    );
    let (status, _, ranged_body) = send(&app, ranged).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(ranged_body, b"cc");

    // Filtre `q` (titre + URL source).
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items?q=beta",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["total"], 1);
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items?q=clip",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["total"], 1);

    // Pagination par curseur : la première page porte le total, la suivante
    // porte `total: null` et s'arrête sur `nextCursor: null`.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items?limit=2",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_page = body_json(&bytes);
    assert_eq!(first_page["total"], 3);
    assert_eq!(first_page["limit"], 2);
    assert_eq!(first_page["items"].as_array().expect("items").len(), 2);
    let cursor = first_page["nextCursor"]
        .as_str()
        .expect("curseur de la page suivante")
        .to_owned();
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            &format!("/overlay/media-board/items?limit=2&cursor={cursor}"),
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second_page = body_json(&bytes);
    assert!(second_page["total"].is_null());
    assert!(second_page["nextCursor"].is_null());
    assert_eq!(second_page["items"].as_array().expect("items").len(), 1);

    // Clamp legacy : limit=0 → 1, limit=999 → 200.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items?limit=0",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["limit"], 1);
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items?limit=999",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["limit"], 200);
}

/// GET one item returns the exact list entry, hides another guild's item and
/// rejects an unreadable list cursor over HTTP.
#[tokio::test]
async fn media_board_get_item_and_invalid_cursor_routes() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");
    let asset = insert_asset(
        &db,
        dir.path(),
        "item.mp4",
        "video/mp4",
        MediaKind::Video,
        b"item",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let item = insert_item(
        &db,
        &guild(),
        &asset,
        Some("Titre"),
        None,
        fixed_now() - Duration::minutes(1),
    )
    .await;

    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = body_json(&bytes);
    let entry = listed["items"][0].clone();

    let item_uri = format!("/overlay/media-board/items/{}", item.id.to_canonical());
    let (status, _, bytes) = send(
        &app,
        request(Method::GET, &item_uri, Some(BEARER_TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["item"], entry, "même objet que l'entrée de liste");

    let unknown = MediaBoardItemId::new_v4().to_canonical();
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            &format!("/overlay/media-board/items/{unknown}"),
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&bytes)["error"], "item_not_found");

    let foreign_asset = insert_asset(
        &db,
        dir.path(),
        "foreign.mp4",
        "video/mp4",
        MediaKind::Video,
        b"foreign",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let foreign = insert_item(
        &db,
        &other_guild(),
        &foreign_asset,
        Some("Autre guilde"),
        None,
        fixed_now(),
    )
    .await;
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            &format!("/overlay/media-board/items/{}", foreign.id.to_canonical()),
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&bytes)["error"], "item_not_found");

    for cursor in ["!!", "abc", "eDox", "NTo"] {
        let (status, _, bytes) = send(
            &app,
            request(
                Method::GET,
                &format!("/overlay/media-board/items?cursor={cursor}"),
                Some(BEARER_TOKEN),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "curseur {cursor}");
        assert_eq!(body_json(&bytes)["error"], "invalid_cursor");
    }
}

/// `processing` only marks a media still being imported. The new media of a
/// replaced card whose import failed keeps its card on the board: it reads
/// `failed`, so the overlay stops waiting for it and says so.
#[tokio::test]
async fn media_board_items_tell_an_import_in_progress_from_a_failed_one() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");
    let mut expected = Vec::new();
    for (index, (status, processing, failed)) in [
        (MediaStatus::Ready, false, false),
        (MediaStatus::Processing, true, false),
        (MediaStatus::Failed, false, true),
    ]
    .into_iter()
    .enumerate()
    {
        let asset = insert_asset(
            &db,
            dir.path(),
            &format!("state-{index}.mp4"),
            "video/mp4",
            MediaKind::Video,
            b"state",
            fixed_now() + Duration::hours(12),
        )
        .await;
        db.media_assets()
            .update_status(asset.id, status, None)
            .await
            .expect("statut du média");
        let item = insert_item(
            &db,
            &guild(),
            &asset,
            Some("État"),
            None,
            fixed_now() - Duration::minutes(1),
        )
        .await;
        expected.push((item.id.to_canonical(), status, processing, failed));
    }

    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = body_json(&bytes);
    let entries = listed["items"].as_array().expect("items");
    assert_eq!(entries.len(), expected.len());
    for (item_id, asset_status, processing, failed) in expected {
        let entry = entries
            .iter()
            .find(|entry| entry["id"] == item_id.as_str())
            .expect("item listé");
        assert_eq!(
            entry["processing"], processing,
            "{asset_status:?} : {entry}"
        );
        assert_eq!(entry["failed"], failed, "{asset_status:?} : {entry}");
    }
}

/// Le board doit voir un membre et son compte Discord lié comme un seul auteur :
/// le filtre « Ajouté par » du client s'appuie sur `createdByAuthorId`, et le nom
/// affiché est le nom courant du membre, pas le pseudo figé à l'ajout.
#[tokio::test]
async fn media_board_merges_a_member_with_the_linked_discord_account() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Quentin"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");

    // The member linked their Discord account and now follows its profile.
    let member = GuildMember {
        id: GuildMemberId::new_v4(),
        guild_id: guild(),
        display_name: "Quentin".to_owned(),
        avatar: None,
        role: GuildRole::Member,
        created_at: fixed_now() - Duration::minutes(10),
        removed_at: None,
        discord_user_id: Some("4242".to_owned()),
        profile_custom: false,
        discord_synced_at: None,
    };
    db.guild_members()
        .create(&member)
        .await
        .expect("membre créé");

    let before = insert_asset(
        &db,
        dir.path(),
        "before.mp4",
        "video/mp4",
        MediaKind::Video,
        b"before",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let after = insert_asset(
        &db,
        dir.path(),
        "after.mp4",
        "video/mp4",
        MediaKind::Video,
        b"after",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let stranger = insert_asset(
        &db,
        dir.path(),
        "stranger.mp4",
        "video/mp4",
        MediaKind::Video,
        b"stranger",
        fixed_now() + Duration::hours(12),
    )
    .await;
    // Added before linking: the member is recorded, the old nickname is frozen.
    insert_item_by(
        &db,
        &guild(),
        &before,
        "Avant",
        None,
        "Ancien pseudo",
        Some(member.id),
    )
    .await;
    // Added from Discord after linking: only the Discord account is recorded.
    insert_item_by(
        &db,
        &guild(),
        &after,
        "Après",
        Some("4242"),
        "quentin_discord",
        None,
    )
    .await;
    // Another Discord account's media stays a separate author.
    insert_item_by(
        &db,
        &guild(),
        &stranger,
        "Autre",
        Some("9999"),
        "Inconnu",
        None,
    )
    .await;

    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 3);
    let item = |title: &str| {
        items
            .iter()
            .find(|item| item["title"] == json!(title))
            .expect("item listé")
    };
    let key = json!(format!("member:{}", member.id.to_canonical()));
    for title in ["Avant", "Après"] {
        assert_eq!(item(title)["createdByAuthorId"], key, "{title}");
        assert_eq!(item(title)["createdByName"], json!("Quentin"), "{title}");
    }
    assert_eq!(item("Autre")["createdByAuthorId"], json!("discord:9999"));
    assert_eq!(item("Autre")["createdByName"], json!("Inconnu"));

    // The merged name is searchable, like the frozen nickname still is.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items?q=quentin",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["total"], 2);
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            "/overlay/media-board/items?q=ancien",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["total"], 1);
}

#[tokio::test]
async fn media_board_patch_and_delete_semantics() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");
    let other = make_client(
        &other_guild(),
        "Autre poste",
        OTHER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Bob"),
    );
    db.overlay_clients()
        .create(&other)
        .await
        .expect("client autre guilde");
    let member = attach_member(&db, "Alice").await;
    link_member(&db, &client, member).await;

    let asset = insert_asset(
        &db,
        dir.path(),
        "alpha.mp4",
        "video/mp4",
        MediaKind::Video,
        b"aaa",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let item = insert_item(
        &db,
        &guild(),
        &asset,
        Some("Ancien titre"),
        Some("Ancien message"),
        fixed_now(),
    )
    .await;
    db.media_board()
        .set_creator_member(item.id, member)
        .await
        .expect("auteur membre");

    let uri = format!("/overlay/media-board/items/{}", item.id.to_canonical());

    // Aucun champ → 400 invalid_payload.
    let (status, _, bytes) = send(
        &app,
        request(Method::PATCH, &uri, Some(BEARER_TOKEN), Some(&json!({}))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes)["error"], "invalid_payload");

    // Titre seul : le message est conservé.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"title": "  Nouveau titre  "})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&bytes);
    assert_eq!(body["updated"], true);
    assert_eq!(body["item"]["title"], "Nouveau titre");
    let stored = db
        .media_board()
        .get(item.id)
        .await
        .expect("lecture item")
        .expect("item");
    assert_eq!(stored.title.as_deref(), Some("Nouveau titre"));
    assert_eq!(stored.message.as_deref(), Some("Ancien message"));

    // `null` efface le champ.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"message": null})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_json(&bytes)["item"]["message"].is_null());

    // Item d'une autre guilde → 404 item_not_found.
    let (status, _, _) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(OTHER_TOKEN),
            Some(&json!({"title": "x"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Item inconnu → 404 item_not_found.
    let (status, _, _) = send(
        &app,
        request(
            Method::PATCH,
            &format!(
                "/overlay/media-board/items/{}",
                MediaBoardItemId::new_v4().to_canonical()
            ),
            Some(BEARER_TOKEN),
            Some(&json!({"title": "x"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // DELETE : première fois true, seconde false.
    let (status, _, bytes) = send(
        &app,
        request(Method::DELETE, &uri, Some(BEARER_TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["deleted"], true);
    let (status, _, bytes) = send(
        &app,
        request(Method::DELETE, &uri, Some(BEARER_TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["deleted"], false);
}

#[tokio::test]
async fn media_board_create_rejects_missing_url_without_network() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");

    let (status, _, bytes) = send(
        &app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            Some(&json!({"title": "sans URL"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = body_json(&bytes);
    assert_eq!(body["error"], "invalid_payload");
    assert_eq!(body["message"], "L’URL du média est requise.");

    // URL uniquement blanche → même erreur, aucun appel réseau.
    let (status, _, _) = send(
        &app,
        request(
            Method::POST,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            Some(&json!({"url": "   "})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn media_board_media_requires_a_valid_signed_url() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");
    let asset = insert_asset(
        &db,
        dir.path(),
        "board.mp4",
        "video/mp4",
        MediaKind::Video,
        b"board-media",
        fixed_now() + Duration::hours(12),
    )
    .await;
    insert_item(&db, &guild(), &asset, Some("Board"), None, fixed_now()).await;
    let asset_key = asset.id.to_canonical();
    let client_key = client.id.to_canonical();
    let path = format!("/overlay/media-board/media/{asset_key}");

    // Sans paramètres signés : refus, même avec un Bearer valide.
    let (status, _, bytes) = send(&app, request(Method::GET, &path, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_invalid");
    let (status, _, bytes) =
        send(&app, request(Method::GET, &path, Some(BEARER_TOKEN), None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_invalid");

    // `?token=` n'est plus accepté sur cette route.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            &format!("{path}?token={BEARER_TOKEN}"),
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_invalid");

    // Signature falsifiée.
    let exp = fixed_now_secs() + 300;
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            &format!(
                "{path}?clientId={client_key}&exp={exp}&sig={}",
                "0".repeat(64)
            ),
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_invalid");

    // Signature de lecture (sans le préfixe `board:`) : refusée sur le board.
    let playback_signature =
        crate::media_url::sign(MEDIA_SECRET.as_bytes(), &asset_key, &client_key, exp)
            .expect("signature lecture");
    let (status, _, bytes) = send(
        &app,
        request(
            Method::GET,
            &format!("{path}?clientId={client_key}&exp={exp}&sig={playback_signature}"),
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_invalid");

    // Expiration dépassée.
    let expired_uri = signed_board_uri(&asset, &client, fixed_now_secs() - 10);
    let (status, _, bytes) = send(&app, request(Method::GET, &expired_uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_expired");

    // Client révoqué : l'URL signée ne sert plus.
    db.overlay_clients()
        .revoke(client.id, fixed_now())
        .await
        .expect("révocation");
    let valid_uri = signed_board_uri(&asset, &client, exp);
    let (status, _, bytes) = send(&app, request(Method::GET, &valid_uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&bytes)["error"], "media_url_invalid");
}

#[tokio::test]
async fn media_board_media_is_bound_to_the_client_guild_and_role() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");
    let other = make_client(
        &other_guild(),
        "Autre poste",
        OTHER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Bob"),
    );
    db.overlay_clients()
        .create(&other)
        .await
        .expect("client autre guilde");

    let bytes = b"board-media";
    let asset = insert_asset(
        &db,
        dir.path(),
        "board.mp4",
        "video/mp4",
        MediaKind::Video,
        bytes,
        fixed_now() + Duration::hours(12),
    )
    .await;
    insert_item(&db, &guild(), &asset, Some("Board"), None, fixed_now()).await;
    let exp = fixed_now_secs() + 300;

    // URL valide : 200 puis HEAD (aucun corps).
    let uri = signed_board_uri(&asset, &client, exp);
    let (status, headers, body) = send(&app, request(Method::GET, &uri, None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, bytes);
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=300, immutable"
    );
    let (status, headers, head_body) = send(&app, request(Method::HEAD, &uri, None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(head_body.is_empty());
    assert_eq!(headers[header::CONTENT_LENGTH], bytes.len().to_string());

    // The board's editor reads the bytes with `fetch` from the Tauri webview
    // (canvas, audio decoding): the signed route must answer cross-origin
    // requests, with or without `Range`, and never a foreign origin.
    for range in [None, Some("bytes=0-3")] {
        let mut builder = Request::builder()
            .method(Method::GET)
            .uri(&uri)
            .header(header::ORIGIN, "http://tauri.localhost");
        if let Some(range) = range {
            builder = builder.header(header::RANGE, range);
        }
        let (status, headers, body) =
            send(&app, builder.body(Body::empty()).expect("requête")).await;
        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "http://tauri.localhost"
        );
        match range {
            None => {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body, bytes);
            }
            Some(_) => {
                assert_eq!(status, StatusCode::PARTIAL_CONTENT);
                assert_eq!(body, &bytes[..4]);
            }
        }
    }
    let foreign = Request::builder()
        .method(Method::GET)
        .uri(&uri)
        .header(header::ORIGIN, "https://evil.example")
        .body(Body::empty())
        .expect("requête");
    let (_, headers, _) = send(&app, foreign).await;
    assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    let preflight = Request::builder()
        .method(Method::OPTIONS)
        .uri(&uri)
        .header(header::ORIGIN, "http://tauri.localhost")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "range")
        .body(Body::empty())
        .expect("requête");
    let (status, headers, _) = send(&app, preflight).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "http://tauri.localhost"
    );
    assert!(headers[header::ACCESS_CONTROL_ALLOW_HEADERS]
        .to_str()
        .expect("en-têtes")
        .contains("range"));

    // Asset du board d'une autre guilde : refus.
    let other_uri = signed_board_uri(&asset, &other, exp);
    let (status, _, body) = send(&app, request(Method::GET, &other_uri, None, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&body)["error"], "media_not_found");

    // Asset inconnu (UUID valide) : refus.
    let unknown = MediaAsset {
        id: MediaAssetId::new_v4(),
        ..asset.clone()
    };
    let unknown_uri = signed_board_uri(&unknown, &client, exp);
    let (status, _, _) = send(&app, request(Method::GET, &unknown_uri, None, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Un invité dont la guilde interdit le board reçoit 403 forbidden.
    let guest = make_client(
        &guild(),
        "Invité",
        "guest-token",
        OverlaySessionMode::InviteReadOnly,
        None,
    );
    db.overlay_clients()
        .create(&guest)
        .await
        .expect("client invité");
    db.guilds()
        .set_guests_can_view_board(&guild(), false)
        .await
        .expect("réglage de guilde");
    let guest_uri = signed_board_uri(&asset, &guest, exp);
    let (status, _, body) = send(&app, request(Method::GET, &guest_uri, None, None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&body)["error"], "forbidden");
}

// --------------------------------------------------------------------------
// Suppression de la route `/overlay/config`
// --------------------------------------------------------------------------

#[tokio::test]
async fn overlay_config_route_is_absent_in_v2() {
    let dir = TempDir::new().expect("tempdir");
    let (app, _db) = harness(dir.path()).await;
    let (status, _, bytes) = send(&app, request(Method::GET, "/overlay/config", None, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&bytes)["error"], "request_error");
}

// --------------------------------------------------------------------------
// Helper de signature réutilisable par le hub (Phase 4b)
// --------------------------------------------------------------------------

#[test]
fn sign_media_url_matches_protocol_v2_format_and_verifies() {
    let asset = MediaAssetId::new_v4();
    let client = OverlayClientId::new_v4();
    let exp = fixed_now_secs() + 300;

    let uri = super::sign_media_url(
        MEDIA_SECRET.as_bytes(),
        "http://127.0.0.1:8099/",
        &asset,
        &client,
        exp,
    )
    .expect("URL signée");
    let expected_prefix = format!(
        "http://127.0.0.1:8099/overlay/media/{}?clientId={}&exp={exp}&sig=",
        asset.to_canonical(),
        client.to_canonical()
    );
    assert!(uri.starts_with(&expected_prefix), "URL inattendue : {uri}");

    let signature = uri.rsplit("sig=").next().expect("signature");
    assert_eq!(signature.len(), 64);
    assert!(signature.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(crate::media_url::verify(
        MEDIA_SECRET.as_bytes(),
        &asset.to_canonical(),
        &client.to_canonical(),
        exp,
        signature,
    ));

    // Un autre secret ne vérifie pas.
    assert!(!crate::media_url::verify(
        b"mauvais-secret",
        &asset.to_canonical(),
        &client.to_canonical(),
        exp,
        signature,
    ));

    // Le TTL du protocole est bien celui attendu pour une vidéo de 30 s.
    assert_eq!(
        lc_protocol::media_url_ttl_sec(lc_protocol::MediaKind::Video, Some(30)),
        300
    );
}

#[tokio::test]
async fn media_board_create_rejects_malformed_json() {
    // AUD-A2-009 : JSON illisible -> 400 invalid_payload (pas request_error),
    // apres le controle de session en ecriture.
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");

    let (status, _, bytes) = send(
        &app,
        raw_request(
            Method::POST,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            "{\"url\":",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes)["error"], "invalid_payload");
}

#[tokio::test]
async fn media_board_patch_rejects_malformed_json() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client board");
    let asset = insert_asset(
        &db,
        dir.path(),
        "malformed.mp4",
        "video/mp4",
        MediaKind::Video,
        b"malformed",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let item = insert_item(&db, &guild(), &asset, Some("Titre"), None, fixed_now()).await;

    let uri = format!("/overlay/media-board/items/{}", item.id.to_canonical());
    let (status, _, bytes) = send(
        &app,
        raw_request(Method::PATCH, &uri, Some(BEARER_TOKEN), "{"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes)["error"], "invalid_payload");
}

async fn display_duration_fixture(
    dir: &std::path::Path,
    kind: MediaKind,
) -> (axum::Router, lc_db::Db, String) {
    let (app, db) = harness(dir).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients().create(&client).await.expect("client");
    let member = attach_member(&db, "Alice").await;
    link_member(&db, &client, member).await;
    let (name, mime) = match kind {
        MediaKind::Image => ("photo.png", "image/png"),
        _ => ("clip.mp4", "video/mp4"),
    };
    let asset = insert_asset(
        &db,
        dir,
        name,
        mime,
        kind,
        b"aaa",
        fixed_now() + Duration::hours(12),
    )
    .await;
    let item = insert_item(&db, &guild(), &asset, Some("Titre"), None, fixed_now()).await;
    db.media_board()
        .set_creator_member(item.id, member)
        .await
        .expect("auteur membre");
    let uri = format!("/overlay/media-board/items/{}", item.id.to_canonical());
    (app, db, uri)
}

async fn listed_display_duration(app: &axum::Router) -> Value {
    let (status, _, bytes) = send(
        app,
        request(
            Method::GET,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_json(&bytes)["items"][0]["displayDurationSec"].clone()
}

#[tokio::test]
async fn media_board_patch_sets_and_clears_display_duration() {
    let dir = TempDir::new().expect("tempdir");
    let (app, _db, uri) = display_duration_fixture(dir.path(), MediaKind::Image).await;
    assert_eq!(listed_display_duration(&app).await, Value::Null);

    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"displayDurationSec": 8})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["item"]["displayDurationSec"], 8);
    assert_eq!(listed_display_duration(&app).await, json!(8));

    let (status, _, _) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"displayDurationSec": null})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_display_duration(&app).await, Value::Null);
}

#[tokio::test]
async fn media_board_patch_rejects_bad_display_duration() {
    let dir = TempDir::new().expect("tempdir");
    let (app, _db, uri) = display_duration_fixture(dir.path(), MediaKind::Image).await;
    for bad in [json!("8"), json!(8.5), json!(0), json!(601)] {
        let (status, _, bytes) = send(
            &app,
            request(
                Method::PATCH,
                &uri,
                Some(BEARER_TOKEN),
                Some(&json!({"displayDurationSec": bad})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(body_json(&bytes)["error"], "invalid_payload");
    }
    assert_eq!(listed_display_duration(&app).await, Value::Null);

    let video_dir = TempDir::new().expect("tempdir");
    let (app, _db, uri) = display_duration_fixture(video_dir.path(), MediaKind::Video).await;
    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"displayDurationSec": 8})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes)["error"], "invalid_payload");
    assert_eq!(listed_display_duration(&app).await, Value::Null);
}

async fn listed_display_scale(app: &axum::Router) -> Value {
    let (status, _, bytes) = send(
        app,
        request(
            Method::GET,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_json(&bytes)["items"][0]["displayScalePercent"].clone()
}

#[tokio::test]
async fn media_board_patch_sets_and_clears_display_scale() {
    let dir = TempDir::new().expect("tempdir");
    let (app, _db, uri) = display_duration_fixture(dir.path(), MediaKind::Image).await;
    assert_eq!(listed_display_scale(&app).await, Value::Null);

    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"displayScalePercent": 250})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["item"]["displayScalePercent"], 250);
    assert_eq!(listed_display_scale(&app).await, json!(250));

    let (status, _, _) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"displayScalePercent": null})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_display_scale(&app).await, Value::Null);
}

#[tokio::test]
async fn media_board_patch_rejects_bad_display_scale() {
    let dir = TempDir::new().expect("tempdir");
    let (app, _db, uri) = display_duration_fixture(dir.path(), MediaKind::Image).await;
    for bad in [json!("200"), json!(200.5), json!(9), json!(1001)] {
        let (status, _, bytes) = send(
            &app,
            request(
                Method::PATCH,
                &uri,
                Some(BEARER_TOKEN),
                Some(&json!({"displayScalePercent": bad})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(body_json(&bytes)["error"], "invalid_payload");
    }
    assert_eq!(listed_display_scale(&app).await, Value::Null);

    // The overlay sizes the picture of a video, and the artwork of a sound,
    // like a picture: every kind takes a scale.
    for kind in [MediaKind::Video, MediaKind::Audio] {
        let kind_dir = TempDir::new().expect("tempdir");
        let (app, _db, uri) = display_duration_fixture(kind_dir.path(), kind).await;
        let (status, _, bytes) = send(
            &app,
            request(
                Method::PATCH,
                &uri,
                Some(BEARER_TOKEN),
                Some(&json!({"displayScalePercent": 200})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{kind:?}");
        assert_eq!(body_json(&bytes)["item"]["displayScalePercent"], 200);
        assert_eq!(listed_display_scale(&app).await, json!(200));
    }
}

async fn listed_start_offset(app: &axum::Router) -> Value {
    let (status, _, bytes) = send(
        app,
        request(
            Method::GET,
            "/overlay/media-board/items",
            Some(BEARER_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_json(&bytes)["items"][0]["startOffsetSec"].clone()
}

#[tokio::test]
async fn media_board_patch_sets_and_clears_start_offset() {
    let dir = TempDir::new().expect("tempdir");
    let (app, _db, uri) = display_duration_fixture(dir.path(), MediaKind::Video).await;
    assert_eq!(listed_start_offset(&app).await, Value::Null);

    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"startOffsetSec": 12})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["item"]["startOffsetSec"], 12);
    assert_eq!(listed_start_offset(&app).await, json!(12));

    // Zero is a stored offset, distinct from no offset at all.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"startOffsetSec": 0})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["item"]["startOffsetSec"], 0);
    assert_eq!(listed_start_offset(&app).await, json!(0));

    let (status, _, _) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"startOffsetSec": null})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_start_offset(&app).await, Value::Null);
}

#[tokio::test]
async fn media_board_patch_rejects_bad_start_offset() {
    let dir = TempDir::new().expect("tempdir");
    let (app, _db, uri) = display_duration_fixture(dir.path(), MediaKind::Video).await;
    // The fixture asset lasts 30 s: 30 and beyond are past its end.
    for bad in [json!("12"), json!(-1), json!(30), json!(31)] {
        let (status, _, bytes) = send(
            &app,
            request(
                Method::PATCH,
                &uri,
                Some(BEARER_TOKEN),
                Some(&json!({"startOffsetSec": bad})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(body_json(&bytes)["error"], "invalid_payload");
    }
    assert_eq!(listed_start_offset(&app).await, Value::Null);

    // Fractions are kept at the centisecond, not floored to the second.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"startOffsetSec": 12.34})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["item"]["startOffsetSec"], json!(12.34));
    assert_eq!(listed_start_offset(&app).await, json!(12.34));

    // A picture starts at its first frame: it has no start offset.
    let image_dir = TempDir::new().expect("tempdir");
    let (app, _db, uri) = display_duration_fixture(image_dir.path(), MediaKind::Image).await;
    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"startOffsetSec": 0})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes)["error"], "invalid_payload");
    assert_eq!(listed_start_offset(&app).await, Value::Null);

    // A sound takes one like a video.
    let audio_dir = TempDir::new().expect("tempdir");
    let (app, _db, uri) = display_duration_fixture(audio_dir.path(), MediaKind::Audio).await;
    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"startOffsetSec": 5})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["item"]["startOffsetSec"], 5);
    assert_eq!(listed_start_offset(&app).await, json!(5));
}

/// Board item whose asset lasts exactly 6,4 s (`duration_cs` 640, legacy
/// seconds still 7): the offset check must use the exact duration.
async fn exact_duration_fixture(dir: &Path) -> (Router, Db, String) {
    let (app, db) = harness(dir).await;
    let client = make_client(
        &guild(),
        "Poste",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        Some("Alice"),
    );
    db.overlay_clients().create(&client).await.expect("client");
    let member = attach_member(&db, "Alice").await;
    link_member(&db, &client, member).await;
    let asset = insert_asset(
        &db,
        dir,
        "court.mp4",
        "video/mp4",
        MediaKind::Video,
        b"aaa",
        fixed_now() + Duration::hours(12),
    )
    .await;
    db.media_assets()
        .set_duration_cs(asset.id, 640)
        .await
        .expect("durée exacte");
    let item = insert_item(&db, &guild(), &asset, Some("Titre"), None, fixed_now()).await;
    db.media_board()
        .set_creator_member(item.id, member)
        .await
        .expect("auteur membre");
    let uri = format!("/overlay/media-board/items/{}", item.id.to_canonical());
    (app, db, uri)
}

#[tokio::test]
async fn media_board_patch_bounds_the_offset_by_the_exact_duration() {
    let dir = TempDir::new().expect("tempdir");
    let (app, _db, uri) = exact_duration_fixture(dir.path()).await;

    // The media lasts 6,4 s but was announced as 7 s: 6,5 s is past its end.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"startOffsetSec": 6.5})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes)["error"], "invalid_payload");
    assert_eq!(listed_start_offset(&app).await, Value::Null);

    // 6,39 s is still inside the exact duration.
    let (status, _, bytes) = send(
        &app,
        request(
            Method::PATCH,
            &uri,
            Some(BEARER_TOKEN),
            Some(&json!({"startOffsetSec": 6.39})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes)["item"]["startOffsetSec"], json!(6.39));
    assert_eq!(listed_start_offset(&app).await, json!(6.39));
}

// --------------------------------------------------------------------------
// GET /overlay/live/{jobId}
// --------------------------------------------------------------------------

/// Live URL signed for one job and one client (`live:` namespace).
fn signed_live_uri(job: &PlaybackJob, client: &OverlayClient, exp: u64) -> String {
    let url = crate::media_url::sign_live_url(
        MEDIA_SECRET.as_bytes(),
        "http://127.0.0.1:8099",
        &job.id.to_canonical(),
        &client.id.to_canonical(),
        exp,
    )
    .expect("signature HMAC direct");
    url.trim_start_matches("http://127.0.0.1:8099").to_owned()
}

async fn get_error(app: &Router, uri: &str) -> (StatusCode, Value) {
    let (status, _, bytes) = send(app, request(Method::GET, uri, None, None)).await;
    (status, body_json(&bytes))
}

#[tokio::test]
async fn live_route_refuses_what_is_not_a_playing_live_of_the_guild() {
    let dir = TempDir::new().expect("tempdir");
    let (app, db) = harness(dir.path()).await;
    let client = make_client(
        &guild(),
        "Salon",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        None,
    );
    db.overlay_clients().create(&client).await.expect("client");
    let stranger = make_client(
        &other_guild(),
        "Ailleurs",
        OTHER_TOKEN,
        OverlaySessionMode::Normal,
        None,
    );
    db.overlay_clients()
        .create(&stranger)
        .await
        .expect("client");
    let far = fixed_now() + Duration::days(1);
    let live = insert_asset(
        &db,
        dir.path(),
        "live",
        "video/mp4",
        MediaKind::Live,
        b"",
        far,
    )
    .await;
    let video = insert_asset(
        &db,
        dir.path(),
        "v.mp4",
        "video/mp4",
        MediaKind::Video,
        b"0",
        far,
    )
    .await;
    let exp = fixed_now_secs() + 600;

    // A live job not playing yet.
    let pending = insert_playback_job(&db, &guild(), live.id).await;
    let (status, body) = get_error(&app, &signed_live_uri(&pending, &client, exp)).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("live_not_playing"))
    );

    // Playing, but not a live.
    let not_live = insert_playback_job(&db, &guild(), video.id).await;
    db.playback_jobs()
        .set_status(not_live.id, JobStatus::Playing)
        .await
        .expect("statut");
    let (status, body) = get_error(&app, &signed_live_uri(&not_live, &client, exp)).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("live_not_playing"))
    );

    // Only one job of a guild plays at a time.
    db.playback_jobs()
        .set_status(not_live.id, JobStatus::Done)
        .await
        .expect("statut");
    let playing = insert_playback_job(&db, &guild(), live.id).await;
    db.playback_jobs()
        .set_status(playing.id, JobStatus::Playing)
        .await
        .expect("statut");
    // A client of another guild, even with a valid signature.
    let (status, body) = get_error(&app, &signed_live_uri(&playing, &stranger, exp)).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("live_not_playing"))
    );
    // Tampered signature.
    let uri = signed_live_uri(&playing, &client, exp);
    let tampered = format!("{}0", &uri[..uri.len() - 1]);
    let tampered = if tampered == uri {
        format!("{}1", &uri[..uri.len() - 1])
    } else {
        tampered
    };
    let (status, body) = get_error(&app, &tampered).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("media_url_invalid"))
    );
    // A signature for the asset is not one for the job.
    let asset_signed = signed_uri(&live, &client, exp).replace(
        &format!("/overlay/media/{}", live.id.to_canonical()),
        &format!("/overlay/live/{}", playing.id.to_canonical()),
    );
    let (status, body) = get_error(&app, &asset_signed).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("media_url_invalid"))
    );
    // Expired.
    let (status, body) = get_error(
        &app,
        &signed_live_uri(&playing, &client, fixed_now_secs() - 1),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("media_url_expired"))
    );
    // Beyond the TTL ceiling.
    let too_far = fixed_now_secs() + crate::media_url::LIVE_URL_TTL_MAX_SEC + 3600;
    let (status, body) = get_error(&app, &signed_live_uri(&playing, &client, too_far)).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("media_url_invalid"))
    );
    // No signature at all.
    let (status, _) = get_error(
        &app,
        &format!("/overlay/live/{}", playing.id.to_canonical()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Router whose yt-dlp and ffmpeg are the relay test doubles.
async fn live_harness(
    media_dir: &Path,
    tools: &crate::media::live::fake_tools::FakeLiveTools,
) -> (Router, Db, AppState) {
    let db = Db::open_in_memory(&DbConfig::default())
        .await
        .expect("base en mémoire");
    let mut pairs: Vec<(String, String)> = vec![
        ("API_URL".to_owned(), "http://127.0.0.1:8099".to_owned()),
        ("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()),
        (
            "MEDIA_STORAGE_DIR".to_owned(),
            media_dir.to_string_lossy().into_owned(),
        ),
    ];
    pairs.extend(tools.config_pairs());
    let config = Config::from_pairs(pairs).expect("configuration de test valide");
    let clock: Arc<dyn lc_domain::Clock> = Arc::new(FixedClock::new(fixed_now()));
    let state =
        AppState::new(Arc::new(config), Some(db.clone()), Shutdown::detached()).with_clock(clock);
    (crate::app::router(state.clone()), db, state)
}

/// A playing live job of the guild, and the client that reads it.
async fn playing_live(db: &Db, media_dir: &Path) -> (PlaybackJob, OverlayClient) {
    let client = make_client(
        &guild(),
        "Salon",
        BEARER_TOKEN,
        OverlaySessionMode::Normal,
        None,
    );
    db.overlay_clients().create(&client).await.expect("client");
    let live = insert_asset(
        db,
        media_dir,
        "live",
        "video/mp4",
        MediaKind::Live,
        b"",
        fixed_now() + Duration::days(1),
    )
    .await;
    let job = insert_playback_job(db, &guild(), live.id).await;
    db.playback_jobs()
        .set_status(job.id, JobStatus::Playing)
        .await
        .expect("statut");
    (job, client)
}

#[tokio::test]
async fn live_route_streams_the_relay_of_a_playing_live() {
    use crate::media::live::fake_tools::{FakeLiveTools, INIT};

    let dir = TempDir::new().expect("tempdir");
    let tools = FakeLiveTools::new();
    let (app, db, state) = live_harness(dir.path(), &tools).await;
    let (job, client) = playing_live(&db, dir.path()).await;
    let uri = signed_live_uri(&job, &client, fixed_now_secs() + 600);

    let response = app
        .clone()
        .oneshot(request(Method::GET, &uri, None, None))
        .await
        .expect("réponse HTTP");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    // ffmpeg ends its stream: the relay starts over and this response ends.
    let body = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        to_bytes(response.into_body(), usize::MAX),
    )
    .await
    .expect("le flux se termine")
    .expect("corps lisible");
    assert!(body.starts_with(INIT), "le flux commence par son init");
    assert!(state.live.is_running(job.id), "relais démarré par la route");

    // A client removed since is refused.
    db.overlay_clients()
        .revoke(client.id, fixed_now())
        .await
        .expect("révocation");
    let (status, body) = get_error(&app, &uri).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("media_url_invalid"))
    );
    state.live.stop(&guild(), None);
}

#[tokio::test]
async fn live_route_says_when_the_relay_has_nothing_to_give() {
    use crate::media::live::fake_tools::FakeLiveTools;

    let dir = TempDir::new().expect("tempdir");
    let tools = FakeLiveTools::new();
    tools.set("broken", true);
    let (app, db, state) = live_harness(dir.path(), &tools).await;
    let (job, client) = playing_live(&db, dir.path()).await;
    let (status, body) = get_error(
        &app,
        &signed_live_uri(&job, &client, fixed_now_secs() + 600),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("live_unavailable"))
    );
    state.live.stop(&guild(), None);
}
