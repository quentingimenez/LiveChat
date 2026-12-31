//! Tests du hub WebSocket v2.
//!
//! Les tests d'intégration bout-en-bout utilisent un vrai serveur axum sur un
//! port éphémère, une base SQLite temporaire et un client
//! `tokio-tungstenite` : ils vérifient le handshake, les codes de fermeture,
//! les limites, la signature des URLs média et la préemption côté session.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::dbg_macro
)]

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use futures_util::{SinkExt, StreamExt};
use lc_db::{BoardItemEdit, Db};
use lc_domain::{
    datetime_to_ms, Guild, GuildId, GuildMember, GuildMemberId, GuildRole, JobSource, JobStatus,
    MediaAsset, MediaAssetId, MediaBoardItem, MediaBoardItemId, MediaKind as DomainMediaKind,
    MediaStatus, OverlayClient, OverlayClientId, OverlaySessionMode, PlaybackJob, PlaybackJobId,
    RightsAction, RightsRole, RightsTable, Surface,
};
use lc_playback::{
    PlaybackConfig, PlaybackEndedEvent, PlaybackEngine, PlaybackSink, PlaybackStateEvent,
};
use lc_protocol::{
    close_code, close_reason, media_signature_input, MediaKind as ProtocolMediaKind, PlaybackState,
    PlaybackStatePayload, RightsChangedPayload, ServerMessage, StopReason, StopRequestPayload,
    StopRequestSource,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use time::UtcDateTime;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tower::ServiceExt as _;

use crate::app::AppState;
use crate::config::Config;
use crate::shutdown::Shutdown;

use super::hub::{
    self, Hub, MAX_PEERS, MAX_SOCKETS_PER_CLIENT, MAX_SOCKETS_PER_GUILD, OUTBOUND_QUEUE_CAPACITY,
    SLOW_CLIENT_REASON,
};
use super::router_with_hub;

/// Client WebSocket de test.
type WsClient = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// En-tête de la fixture `hello` (identifiants stables des tests).
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const TOKEN_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const APP_VERSION: &str = "3.0.0";
const GUILD_ID: &str = "123456789012345678";
const TS: i64 = 1_700_000_000_000;
const MEDIA_SECRET: &str = "test-secret";

/// Serveur de test : socket d'écoute, base SQLite temporaire et tâche axum.
#[allow(dead_code)]
struct TestServer {
    addr: SocketAddr,
    db: Db,
    config: Arc<Config>,
    state: AppState,
    hub: Arc<Hub>,
    shutdown: Shutdown,
    serve: tokio::task::JoinHandle<()>,
    _dir: TempDir,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.shutdown.trigger();
        self.serve.abort();
    }
}

/// Configuration d'un serveur de test (avec ou sans secret média).
fn test_config(media_secret: bool) -> Arc<Config> {
    let mut pairs = vec![
        ("API_URL".to_owned(), "http://127.0.0.1:3000".to_owned()),
        ("MIN_OVERLAY_VERSION".to_owned(), APP_VERSION.to_owned()),
        ("NODE_ENV".to_owned(), "test".to_owned()),
    ];
    if media_secret {
        pairs.push(("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()));
    }
    Arc::new(Config::from_pairs(pairs).expect("configuration de test"))
}

/// Démarre un serveur de test complet sur un port éphémère.
async fn start_server() -> TestServer {
    start_server_with(test_config(true)).await
}

/// Démarre un serveur sans secret média : les URLs média ne sont pas signables.
async fn start_server_without_media_secret() -> TestServer {
    start_server_with(test_config(false)).await
}

/// Démarre un serveur de test avec la configuration fournie.
async fn start_server_with(config: Arc<Config>) -> TestServer {
    let dir = tempfile::tempdir().expect("répertoire temporaire");
    let path = dir.path().join("livechat-test.sqlite3");
    let db = Db::open(path.as_path(), &lc_db::DbConfig::default())
        .await
        .expect("base de test");
    let shutdown = Shutdown::new().0;
    let hub = Arc::new(Hub::new());
    let state = AppState::new(Arc::clone(&config), Some(db.clone()), shutdown.clone())
        .with_admin_hub(Arc::clone(&hub) as Arc<dyn crate::http::admin::AdminHub>);
    let app = router_with_hub(Arc::clone(&hub)).with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind du serveur de test");
    let addr = listener.local_addr().expect("adresse locale");
    let serve = tokio::spawn(async move {
        drop(axum::serve(listener, app).await);
    });
    TestServer {
        addr,
        db,
        config,
        state,
        hub,
        shutdown,
        serve,
        _dir: dir,
    }
}

/// Ouvre une connexion WebSocket cliente vers le serveur de test.
async fn connect(addr: SocketAddr) -> WsClient {
    let url = format!("ws://{addr}/ws");
    let (socket, _response) = connect_async(url.as_str())
        .await
        .expect("connexion WebSocket");
    socket
}

/// Construit une enveloppe v2 JSON.
fn envelope(kind: &str, id: &str, payload: Value) -> Value {
    json!({ "v": 2, "type": kind, "id": id, "ts": TS, "payload": payload })
}

/// Envoie une trame JSON au serveur.
async fn send_value(socket: &mut WsClient, value: &Value) {
    let text = serde_json::to_string(value).expect("sérialisation JSON");
    socket
        .send(Message::Text(text.into()))
        .await
        .expect("envoi de trame");
}

/// Envoie `hello` avec le token et la version fournis.
async fn send_hello(socket: &mut WsClient, token: &str, app_version: &str) {
    send_value(
        socket,
        &envelope(
            "hello",
            "cli-hello-0001",
            json!({ "token": token, "appVersion": app_version, "platform": "windows" }),
        ),
    )
    .await;
}

/// Lit la prochaine trame JSON sous 5 s.
async fn recv_value(socket: &mut WsClient) -> Value {
    let message = timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("timeout d'attente d'une trame")
        .expect("flux WebSocket terminé")
        .expect("trame WebSocket invalide");
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str()).expect("JSON serveur"),
        other => panic!("trame inattendue: {other:?}"),
    }
}

/// Lit les trames jusqu'à en trouver une du type demandé.
async fn recv_until_type(socket: &mut WsClient, kind: &str) -> Value {
    for _ in 0..20 {
        let value = recv_value(socket).await;
        if value.get("type").and_then(Value::as_str) == Some(kind) {
            return value;
        }
    }
    panic!("aucune trame de type {kind} reçue");
}

/// Waits up to `budget` for a frame of type `kind`, letting pings and other
/// frames go by: a frame that waits for the live tools (ffmpeg, then the
/// probe) can take longer than one frame's 5 s on a loaded machine.
async fn recv_type_within(socket: &mut WsClient, kind: &str, budget: Duration) -> Value {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let message = tokio::time::timeout_at(deadline, socket.next())
            .await
            .unwrap_or_else(|_| panic!("aucune trame de type {kind} en {budget:?}"))
            .expect("flux WebSocket terminé")
            .expect("trame WebSocket invalide");
        if let Message::Text(text) = message {
            let value: Value = serde_json::from_str(text.as_str()).expect("JSON serveur");
            if value.get("type").and_then(Value::as_str) == Some(kind) {
                return value;
            }
        }
    }
}

/// Résultat du handshake de test.
struct Handshake {
    welcome: Value,
    play: Option<Value>,
}

/// Lit `welcome`, `settings` puis `peers` après un `hello` réussi.
///
/// Le moteur de lecture peut diffuser un `play` en parallèle du handshake :
/// la trame est capturée si elle arrive avant le `peers` final.
async fn handshake_full(socket: &mut WsClient, token: &str) -> Handshake {
    handshake_for_guild(socket, token, GUILD_ID).await
}

/// Handshake pour une guilde de test explicite.
async fn handshake_for_guild(socket: &mut WsClient, token: &str, guild_id: &str) -> Handshake {
    send_hello(socket, token, APP_VERSION).await;
    let mut welcome: Option<Value> = None;
    let mut play: Option<Value> = None;
    for _ in 0..50 {
        let value = recv_value(socket).await;
        match value.get("type").and_then(Value::as_str) {
            Some("welcome") => welcome = Some(value),
            Some("play") => play = Some(value),
            Some("peers") => {
                assert_eq!(value["payload"]["guildId"], guild_id);
                assert!(!value["payload"]["peers"]
                    .as_array()
                    .expect("peers array")
                    .is_empty());
                return Handshake {
                    welcome: welcome.expect("welcome avant peers"),
                    play,
                };
            }
            _ => {}
        }
    }
    panic!("handshake incomplet : pas de peers reçus");
}

/// Variante ne retournant que le `welcome`.
async fn handshake(socket: &mut WsClient, token: &str) -> Value {
    handshake_full(socket, token).await.welcome
}

/// Ouvre une connexion WebSocket cliente avec un en-tête `Origin` explicite.
async fn connect_with_origin(addr: SocketAddr, origin: &str) -> WsClient {
    let url = format!("ws://{addr}/ws");
    let mut request = url
        .as_str()
        .into_client_request()
        .expect("requête WebSocket");
    request.headers_mut().insert(
        axum::http::HeaderName::from_static("origin"),
        origin.parse().expect("valeur d'en-tête Origin"),
    );
    let (socket, _response) = connect_async(request)
        .await
        .expect("connexion WebSocket avec Origin");
    socket
}

/// Attend la fermeture et vérifie le code **et** la raison.
async fn expect_close_with_reason(socket: &mut WsClient, expected: u16, expected_reason: &str) {
    loop {
        let message = timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("timeout d'attente de la fermeture")
            .expect("flux terminé sans trame de fermeture")
            .expect("trame WebSocket invalide");
        match message {
            Message::Close(Some(frame)) => {
                let code: u16 = frame.code.into();
                assert_eq!(
                    code, expected,
                    "code de fermeture inattendu (raison: {})",
                    frame.reason
                );
                assert_eq!(frame.reason.to_string(), expected_reason);
                return;
            }
            Message::Close(None) => panic!("fermeture sans code"),
            _ => continue,
        }
    }
}

/// Attend une trame de fermeture et vérifie son code.
async fn expect_close(socket: &mut WsClient, expected: u16) {
    loop {
        let message = timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("timeout d'attente de la fermeture")
            .expect("flux terminé sans trame de fermeture")
            .expect("trame WebSocket invalide");
        match message {
            Message::Close(Some(frame)) => {
                let code: u16 = frame.code.into();
                assert_eq!(
                    code, expected,
                    "code de fermeture inattendu (raison: {})",
                    frame.reason
                );
                return;
            }
            Message::Close(None) => panic!("fermeture sans code"),
            _ => continue,
        }
    }
}

/// Renvoie l'identifiant de guilde canonique des tests.
fn guild_id() -> GuildId {
    GuildId::parse(GUILD_ID).expect("GuildId de test")
}

/// Renvoie la date fixe des tests.
fn now() -> time::UtcDateTime {
    lc_domain::ms_to_datetime(TS).expect("date de test")
}

/// Crée une guilde de test.
async fn seed_guild(db: &Db) -> GuildId {
    seed_guild_with_id(db, guild_id()).await
}

/// Crée une guilde de test avec un identifiant explicite.
async fn seed_guild_with_id(db: &Db, id: GuildId) -> GuildId {
    let guild = Guild {
        id,
        name: Some("Guilde de test".to_owned()),
        busy_until: None,
        default_media_time: None,
        max_media_time: None,
        display_media_full: false,
    };
    db.guilds().upsert(&guild).await.expect("guilde de test");
    guild.id
}

/// Crée un client overlay de test et retourne son identifiant.
async fn seed_overlay_client(
    db: &Db,
    guild_id: &GuildId,
    token: &str,
    mode: OverlaySessionMode,
) -> OverlayClientId {
    let client = OverlayClient {
        id: OverlayClientId::new_v4(),
        guild_id: guild_id.clone(),
        label: "board-de-test".to_owned(),
        token_hash: hub::hash_token(token),
        session_mode: mode,
        default_author_name: Some("Auteur de test".to_owned()),
        default_author_image: None,
        created_by_discord_user_id: None,
        device_hash: None,
        last_seen_at: None,
        created_at: now(),
        revoked_at: None,
    };
    let id = client.id;
    db.overlay_clients()
        .create(&client)
        .await
        .expect("client overlay de test");
    id
}

/// Crée un membre actif de test.
async fn seed_member(
    db: &Db,
    guild_id: &GuildId,
    display_name: &str,
    avatar: Option<&str>,
) -> GuildMemberId {
    let member = GuildMember {
        id: GuildMemberId::new_v4(),
        guild_id: guild_id.clone(),
        display_name: display_name.to_owned(),
        avatar: avatar.map(str::to_owned),
        role: GuildRole::Member,
        created_at: now(),
        removed_at: None,
        discord_user_id: None,
        profile_custom: true,
        discord_synced_at: None,
    };
    let id = member.id;
    db.guild_members()
        .create(&member)
        .await
        .expect("membre de test");
    id
}

/// Crée un média vidéo prêt de test.
async fn seed_media_asset(db: &Db, duration_sec: i64) -> MediaAssetId {
    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: format!("hash-{}", MediaAssetId::new_v4()),
        source_url: "https://example.invalid/video.mp4".to_owned(),
        source_title: None,
        kind: DomainMediaKind::Video,
        mime: "video/mp4".to_owned(),
        duration_sec: Some(duration_sec),
        duration_cs: None,
        width: Some(1920),
        height: Some(1080),
        is_vertical: false,
        crop: None,
        storage_path: "media/test.mp4".to_owned(),
        size_bytes: 1024,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: now(),
        expires_at: now() + time::Duration::hours(24),
        created_at: now(),
    };
    let id = asset.id;
    db.media_assets()
        .insert(&asset)
        .await
        .expect("média de test");
    id
}

/// Crée un job de lecture de test.
#[allow(clippy::too_many_arguments)]
async fn seed_job(
    db: &Db,
    guild_id: &GuildId,
    media_asset_id: MediaAssetId,
    duration_sec: i64,
    status: JobStatus,
    started_at: Option<time::UtcDateTime>,
) -> PlaybackJobId {
    let job = PlaybackJob {
        id: PlaybackJobId::new_v4(),
        guild_id: guild_id.clone(),
        media_asset_id: Some(media_asset_id),
        text: Some("média de test".to_owned()),
        show_text: true,
        author_name: Some("Auteur de test".to_owned()),
        author_image: None,
        duration_sec,
        source: JobSource::Board,
        status,
        resume_offset_sec: 0,
        start_offset_cs: None,
        duration_cs: None,
        last_playback_state_at: None,
        submission_date: now(),
        execution_date: now(),
        scheduled_at: now(),
        started_at,
        finished_at: None,
    };
    let id = job.id;
    db.playback_jobs().create(&job).await.expect("job de test");
    id
}

/// Creates a ready board item whose asset expires in the real future.
async fn seed_ready_board_item(
    db: &Db,
    guild_id: &GuildId,
    media_asset_id: MediaAssetId,
) -> MediaBoardItemId {
    sqlx::query("UPDATE media_assets SET expires_at = ? WHERE id = ?")
        .bind(lc_domain::datetime_to_ms(
            UtcDateTime::now() + time::Duration::hours(24),
        ))
        .bind(media_asset_id.to_canonical())
        .execute(db.pool())
        .await
        .expect("expiration du média de test");
    let item = MediaBoardItem {
        id: MediaBoardItemId::new_v4(),
        guild_id: guild_id.clone(),
        media_asset_id,
        title: Some("Board".to_owned()),
        message: None,
        created_by_discord_user_id: None,
        created_by_name: Some("Auteur".to_owned()),
        created_at: now(),
        artwork_asset_id: None,
        artwork_on_overlay: false,
        display_duration_sec: None,
        display_scale_percent: None,
        start_offset_cs: None,
    };
    let id = item.id;
    db.media_board()
        .create(&item)
        .await
        .expect("item de board de test");
    id
}

/// Board item carrying the old stored message that pre-caption clients used.
async fn seed_board_item_with_message(
    db: &Db,
    guild_id: &GuildId,
    media_asset_id: MediaAssetId,
    message: &str,
) -> MediaBoardItemId {
    let item_id = seed_ready_board_item(db, guild_id, media_asset_id).await;
    db.media_board()
        .update(
            item_id,
            &BoardItemEdit {
                title: Some("Board"),
                message: Some(message),
                ..BoardItemEdit::default()
            },
        )
        .await
        .expect("message de l'item de test");
    item_id
}

// ---------------------------------------------------------------------------
// Handshake et authentification
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hello_returns_welcome_then_settings_then_peers() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client_id =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    server
        .db
        .guilds()
        .set_discord_icon(GUILD_ID, Some("icon_hash"))
        .await
        .expect("icône de guilde");
    let mut socket = connect(server.addr).await;
    let welcome = handshake(&mut socket, TOKEN).await;

    assert_eq!(welcome["v"], 2);
    assert_eq!(welcome["type"], "welcome");
    let payload = &welcome["payload"];
    assert_eq!(payload["protocolVersion"], 2);
    assert_eq!(payload["guildId"], GUILD_ID);
    assert_eq!(payload["guildName"], "Guilde de test");
    assert_eq!(
        payload["guildIconUrl"],
        format!("https://cdn.discordapp.com/icons/{GUILD_ID}/icon_hash.png?size=128")
    );
    assert_eq!(payload["clientId"], client_id.to_canonical());
    assert_eq!(payload["sessionMode"], "normal");
    assert_eq!(payload["serverVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(payload["config"]["showTextDefault"], true);
    assert_eq!(payload["config"]["defaultMediaTime"], 5);
    assert!(payload.get("currentJob").is_none());
}

#[tokio::test]
async fn empty_token_closes_with_4401() {
    let server = start_server().await;
    let mut socket = connect(server.addr).await;
    send_hello(&mut socket, "   ", APP_VERSION).await;
    expect_close(&mut socket, close_code::UNAUTHORIZED).await;
}

#[tokio::test]
async fn unknown_token_closes_with_4401() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    send_hello(&mut socket, &"a".repeat(64), APP_VERSION).await;
    expect_close(&mut socket, close_code::UNAUTHORIZED).await;
}

#[tokio::test]
async fn revoked_client_closes_with_4402() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client_id =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    server
        .db
        .overlay_clients()
        .revoke(client_id, UtcDateTime::now())
        .await
        .expect("révocation de test");
    let mut socket = connect(server.addr).await;
    send_hello(&mut socket, TOKEN, APP_VERSION).await;
    expect_close(&mut socket, close_code::REVOKED).await;
}

#[tokio::test]
async fn outdated_app_version_closes_with_4403_and_min_version() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    send_hello(&mut socket, TOKEN, "2.9.0").await;

    loop {
        let message = timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("timeout 4403")
            .expect("flux terminé")
            .expect("trame");
        match message {
            Message::Close(Some(frame)) => {
                let code: u16 = frame.code.into();
                assert_eq!(code, close_code::OUTDATED_PROTOCOL);
                let reason = frame.reason.to_string();
                let parsed: Value = serde_json::from_str(reason.as_str()).expect("reason JSON");
                assert_eq!(parsed["minVersion"], APP_VERSION);
                return;
            }
            Message::Close(None) => panic!("fermeture sans code"),
            _ => continue,
        }
    }
}

/// An overlay refused as outdated must still leave its version for the admin
/// console: otherwise the device reads « version inconnue » while it keeps
/// calling the HTTP API (« vu à l'instant »), and nothing tells the admin that
/// an update is the fix.
#[tokio::test]
async fn outdated_hello_still_stores_version_and_platform() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client_id =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    send_hello(&mut socket, TOKEN, "2.9.0").await;
    expect_close(&mut socket, close_code::OUTDATED_PROTOCOL).await;

    let info = server
        .db
        .overlay_clients()
        .client_info(client_id)
        .await
        .expect("lecture des informations client")
        .expect("client présent");
    assert_eq!(
        info,
        (Some("2.9.0".to_owned()), Some("windows".to_owned())),
        "un overlay refusé car obsolète doit quand même laisser sa version"
    );
}

/// `parse_simple_version` ignores a `-suffix` / `+build` tail; only the clean
/// triplet may reach the admin console, never the client's raw text.
#[tokio::test]
async fn suffixed_hello_version_is_stored_canonical() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client_id =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    send_hello(&mut socket, TOKEN, "2.9.0-texte-arbitraire").await;
    expect_close(&mut socket, close_code::OUTDATED_PROTOCOL).await;

    let info = server
        .db
        .overlay_clients()
        .client_info(client_id)
        .await
        .expect("lecture des informations client")
        .expect("client présent");
    assert_eq!(
        info,
        (Some("2.9.0".to_owned()), Some("windows".to_owned())),
        "seul le triplet canonique est stocké, sans le texte du client"
    );
}

/// A version that does not read as a version is refused without being stored:
/// the admin console would otherwise display arbitrary client text.
#[tokio::test]
async fn unreadable_hello_version_is_not_stored() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client_id =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    send_hello(&mut socket, TOKEN, "garbage").await;
    expect_close(&mut socket, close_code::OUTDATED_PROTOCOL).await;

    let info = server
        .db
        .overlay_clients()
        .client_info(client_id)
        .await
        .expect("lecture des informations client")
        .expect("client présent");
    assert_eq!(
        info,
        (None, None),
        "une version illisible n'est pas stockée"
    );
}

#[tokio::test]
async fn non_hello_first_frame_closes_with_1002() {
    let server = start_server().await;
    let mut socket = connect(server.addr).await;
    send_value(
        &mut socket,
        &envelope(
            "heartbeat",
            "cli-heartbeat-0001",
            json!({
                "clientId": "client",
                "guildId": GUILD_ID,
                "appVersion": APP_VERSION
            }),
        ),
    )
    .await;
    expect_close(&mut socket, close_code::PROTOCOL_ERROR).await;
}

// ---------------------------------------------------------------------------
// Limites de trames
// ---------------------------------------------------------------------------

#[tokio::test]
async fn flooding_after_welcome_closes_with_4409() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    for index in 0..21 {
        send_value(
            &mut socket,
            &envelope(
                "heartbeat",
                &format!("cli-heartbeat-{index:04}"),
                json!({
                    "clientId": "client",
                    "guildId": GUILD_ID,
                    "appVersion": APP_VERSION
                }),
            ),
        )
        .await;
    }
    expect_close(&mut socket, close_code::RATE_LIMITED).await;
}

#[tokio::test]
async fn oversized_frame_closes_with_4408() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    let oversized = "x".repeat(lc_protocol::MAX_FRAME_BYTES + 1);
    socket
        .send(Message::Text(oversized.into()))
        .await
        .expect("envoi de la trame géante");
    expect_close(&mut socket, close_code::FRAME_TOO_LARGE).await;
}

// ---------------------------------------------------------------------------
// Playback : welcome.currentJob, play signé, stop.request, lecture seule
// ---------------------------------------------------------------------------

#[tokio::test]
async fn welcome_exposes_current_job_with_signed_url() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 20).await;
    seed_job(
        &server.db,
        &guild,
        asset_id,
        20,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;

    let mut socket = connect(server.addr).await;
    let welcome = handshake(&mut socket, TOKEN).await;
    let current_job = &welcome["payload"]["currentJob"];
    assert!(!current_job.is_null(), "currentJob attendu au welcome");
    assert!(current_job["jobId"].as_str().is_some());
    assert_eq!(current_job["durationSec"], 20);
    // Job legacy sans `duration_cs` : le welcome retombe sur 20 s = 2 000 cs.
    assert_eq!(current_job["durationCs"], 2_000);
    assert!(current_job["startedAt"].as_i64().is_some());
    assert!(current_job["remainingMs"].as_u64().is_some());
    let url = current_job["media"]["url"]
        .as_str()
        .expect("URL média signée");
    assert!(url.contains("clientId="));
    assert!(url.contains("exp="));
    assert!(url.contains("sig="));
    // Aucun offset de reprise : le champ reste null et l'URL n'ajoute pas de
    // paramètre `startOffsetSec` (spécification §6.2/§7.6).
    assert!(current_job["media"]["startOffsetSec"].is_null());
    assert!(!url.contains("startOffsetSec"));
}

#[tokio::test]
async fn dispatched_play_carries_a_verifiable_signature() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client_id =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let mut socket = connect(server.addr).await;
    let handshake = handshake_full(&mut socket, TOKEN).await;
    assert!(
        handshake.play.is_none(),
        "aucun play ne doit précéder le dispatch du job"
    );

    // Le job est enregistré après le handshake pour que le socket soit déjà
    // dans la room au moment du dispatch (sinon le sinks renverrait 0 client et
    // le moteur marquerait le job FAILED, comportement legacy de room vide).
    let now = now();
    let job = PlaybackJob {
        id: PlaybackJobId::new_v4(),
        guild_id: guild.clone(),
        media_asset_id: Some(asset_id),
        text: Some("média de test".to_owned()),
        show_text: true,
        author_name: Some("Auteur".to_owned()),
        author_image: None,
        duration_sec: 12,
        source: JobSource::Board,
        status: JobStatus::Pending,
        resume_offset_sec: 0,
        start_offset_cs: None,
        duration_cs: None,
        last_playback_state_at: None,
        submission_date: now,
        execution_date: now,
        scheduled_at: now,
        started_at: None,
        finished_at: None,
    };
    let engine = server.hub.engine().expect("moteur initialisé au hello");
    engine.enqueue(&job).await.expect("enqueue du job");

    let play = recv_until_type(&mut socket, "play").await;
    let payload = &play["payload"];
    assert_eq!(payload["jobId"], job.id.to_canonical());
    assert_eq!(payload["durationSec"], 12);
    assert_eq!(payload["media"]["assetId"], asset_id.to_canonical());
    let url = payload["media"]["url"].as_str().expect("URL média");
    let query = url
        .split_once('?')
        .map(|(_, query)| query)
        .expect("query string");
    let mut signature: Option<&str> = None;
    let mut expiry: Option<u64> = None;
    let mut client: Option<&str> = None;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        match key {
            "sig" => signature = Some(value),
            "exp" => expiry = Some(value.parse().expect("exp numérique")),
            "clientId" => client = Some(value),
            _ => {}
        }
    }
    let signature = signature.expect("sig");
    let expiry = expiry.expect("exp");
    let client = client.expect("clientId");
    assert_eq!(client, client_id.to_canonical());
    let expected_input = media_signature_input(asset_id.to_canonical().as_str(), client, expiry);
    let expected_signature = crate::media_url::sign(
        MEDIA_SECRET.as_bytes(),
        asset_id.to_canonical().as_str(),
        client,
        expiry,
    )
    .expect("signature HMAC");
    assert_eq!(
        expected_input,
        format!("{}|{}|{}", asset_id.to_canonical(), client, expiry)
    );
    assert!(crate::media_url::verify(
        MEDIA_SECRET.as_bytes(),
        asset_id.to_canonical().as_str(),
        client,
        expiry,
        signature,
    ));
    assert_eq!(signature, expected_signature);
}

#[tokio::test]
async fn play_during_runtime_init_is_signed_and_never_fails_the_job() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let job_id = seed_job(&server.db, &guild, asset_id, 12, JobStatus::Pending, None).await;

    // Une socket est déjà dans la room pendant qu'un autre `hello` initialise
    // le moteur : c'est la fenêtre d'AUD-A1-009.
    let client_id = OverlayClientId::new_v4();
    let (sender, mut frames) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    let (_connection_id, _close_rx) = server
        .hub
        .register(
            guild.clone(),
            client_id,
            client_id.to_canonical(),
            "poste".to_owned(),
            lc_protocol::SessionMode::Normal,
            Some("Auteur".to_owned()),
            None,
            sender,
        )
        .expect("enregistrement de la socket de test");

    // Point d'observation déterministe : le moteur est construit mais ses
    // tâches ne sont pas encore lancées. Tout ce qu'un `play` peut lire ici a
    // donc été publié avant que le moteur puisse s'exécuter.
    let (reached, release) = server.hub.arm_init_hook();
    let hub = Arc::clone(&server.hub);
    let state = server.state.clone();
    let init = tokio::spawn(async move { hub.ensure_runtime(&state).await });
    timeout(Duration::from_secs(5), reached)
        .await
        .expect("initialisation bloquée au point d'observation")
        .expect("point d'observation atteint");

    assert!(
        server.hub.db().is_some(),
        "la base du hub doit être publiée avant le spawn du moteur"
    );
    let play = lc_protocol::PlayPayload {
        job_id: PlaybackJobId::new_v4().to_canonical(),
        media: Some(lc_protocol::MediaPayload {
            asset_id: asset_id.to_canonical(),
            url: "http://127.0.0.1:3000/overlay/media/asset".to_owned(),
            mime: "video/mp4".to_owned(),
            kind: ProtocolMediaKind::Video,
            duration_sec: Some(12),
            is_vertical: false,
            crop: None,
            start_offset_sec: None,
            start_offset_cs: None,
            progressive_start_cs: None,
            artwork_asset_id: None,
            artwork_url: None,
            display_scale_percent: None,
        }),
        duration_sec: 12,
        duration_cs: Some(1_200),
        ..lc_protocol::PlayPayload::default()
    };
    assert_eq!(
        server.hub.unicast_play(&guild, &play),
        1,
        "un play pendant l'init doit voir la config et être signé (sinon job FAILED)"
    );
    let frame = frames.try_recv().expect("trame play envoyée");
    let hub::OutFrame::Text(text) = frame else {
        panic!("trame texte attendue");
    };
    let envelope: lc_protocol::ServerEnvelope =
        serde_json::from_str(&text).expect("trame serveur JSON");
    let lc_protocol::ServerMessage::Play(payload) = envelope.message else {
        panic!("message play attendu");
    };
    let url = payload.media.expect("média du play").url;
    assert!(url.contains("sig="), "URL signée par la config du hub");

    release.send(()).expect("libération de l'initialisation");
    timeout(Duration::from_secs(5), init)
        .await
        .expect("initialisation terminée")
        .expect("tâche d'initialisation")
        .expect("moteur construit");

    // Le moteur dispatche le job en attente : la trame doit arriver à la
    // socket et le job doit être PLAYING, jamais FAILED.
    let dispatched = timeout(Duration::from_secs(5), frames.recv())
        .await
        .expect("dispatch du job par le moteur")
        .expect("socket de test vivante");
    let hub::OutFrame::Text(text) = dispatched else {
        panic!("trame texte attendue");
    };
    let envelope: lc_protocol::ServerEnvelope =
        serde_json::from_str(&text).expect("trame serveur JSON");
    let lc_protocol::ServerMessage::Play(payload) = envelope.message else {
        panic!("message play attendu");
    };
    assert_eq!(payload.job_id, job_id.to_canonical());

    let job = server
        .db
        .playback_jobs()
        .get(job_id)
        .await
        .expect("lecture du job")
        .expect("job de test");
    assert_eq!(
        job.status,
        JobStatus::Playing,
        "job dispatché pendant l'init, jamais FAILED"
    );
}

#[tokio::test]
async fn hello_stores_version_and_platform_and_device_state_is_kept() {
    let server = start_server().await;
    let guild_id = seed_guild(&server.db).await;
    let client_id =
        seed_overlay_client(&server.db, &guild_id, TOKEN, OverlaySessionMode::Normal).await;

    let mut socket = connect(server.addr).await;
    let _welcome = handshake(&mut socket, TOKEN).await;

    let info = server
        .db
        .overlay_clients()
        .client_info(client_id)
        .await
        .expect("lecture des informations client")
        .expect("client présent");
    assert_eq!(
        info,
        (Some(APP_VERSION.to_owned()), Some("windows".to_owned())),
        "le hello doit stocker appVersion et platform"
    );

    send_value(
        &mut socket,
        &envelope(
            "device.settings.state",
            "cli-device-settings-0001",
            json!({ "volume": 0.5, "mediaMuted": true, "paused": false }),
        ),
    )
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let state = loop {
        if let Some(state) = server.hub.device_settings(&client_id.as_uuid()) {
            break state;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "device.settings.state non mémorisé par le hub"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!((state.volume - 0.5).abs() < f64::EPSILON);
    assert!(state.media_muted);
    assert!(!state.paused);

    socket
        .send(Message::Close(Some(
            tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
                reason: "bye".into(),
            },
        )))
        .await
        .expect("fermeture cliente");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while server.hub.is_connected(&client_id.as_uuid()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "socket toujours enregistrée après la fermeture"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        server.hub.device_settings(&client_id.as_uuid()).is_none(),
        "l'état doit être oublié à la déconnexion"
    );
}

#[tokio::test]
async fn invalid_device_settings_state_is_ignored() {
    let server = start_server().await;
    let guild_id = seed_guild(&server.db).await;
    let client_id =
        seed_overlay_client(&server.db, &guild_id, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    let _welcome = handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "device.settings.state",
            "cli-device-settings-invalid",
            json!({ "volume": 2.0, "mediaMuted": false, "paused": false }),
        ),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(
        server.hub.device_settings(&client_id.as_uuid()).is_none(),
        "un volume hors de 0..1 est ignoré"
    );
}

#[tokio::test]
async fn stop_request_stops_the_job_and_broadcasts_stop() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        12,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "stop.request",
            "cli-stop-request-0001",
            json!({ "jobId": job_id.to_canonical(), "source": "hotkey" }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ref"], "cli-stop-request-0001");
    assert_eq!(ack["payload"]["ok"], true);

    let stop = recv_until_type(&mut socket, "stop").await;
    assert_eq!(stop["payload"]["reason"], "manual");
    assert_eq!(stop["payload"]["jobId"], job_id.to_canonical());

    let stored = server
        .db
        .playback_jobs()
        .get(job_id)
        .await
        .expect("lecture du job")
        .expect("job présent");
    assert_eq!(stored.status, JobStatus::Done);
}

#[tokio::test]
async fn pause_request_pauses_the_guild_and_a_late_join_sees_the_pause() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    seed_overlay_client(&server.db, &guild, TOKEN_B, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 30).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        30,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "pause.request",
            "cli-pause-request-0001",
            json!({ "paused": true }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ref"], "cli-pause-request-0001");
    assert_eq!(ack["payload"]["ok"], true);
    let pause = recv_until_type(&mut socket, "pause").await;
    assert_eq!(pause["payload"]["paused"], true);
    assert_eq!(pause["payload"]["jobId"], job_id.to_canonical());
    let remaining = pause["payload"]["remainingMs"]
        .as_u64()
        .expect("temps restant de la pause");
    assert!(remaining > 0 && remaining <= 30_000);

    // Le job reste PLAYING : la pause n'est ni un arrêt ni une fin.
    let stored = server
        .db
        .playback_jobs()
        .get(job_id)
        .await
        .expect("lecture du job")
        .expect("job présent");
    assert_eq!(stored.status, JobStatus::Playing);

    // Un appareil qui rejoint pendant la pause ne doit pas repartir en lecture.
    let mut late = connect(server.addr).await;
    let welcome = handshake(&mut late, TOKEN_B).await;
    assert_eq!(welcome["payload"]["paused"], true);
    assert_eq!(
        welcome["payload"]["currentJob"]["jobId"],
        job_id.to_canonical()
    );
    assert_eq!(
        welcome["payload"]["currentJob"]["remainingMs"],
        Value::from(remaining)
    );

    // Le throttle pause.request est d'une seconde : la reprise doit attendre.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    send_value(
        &mut socket,
        &envelope(
            "pause.request",
            "cli-pause-request-0002",
            json!({ "paused": false }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ref"], "cli-pause-request-0002");
    assert_eq!(ack["payload"]["ok"], true);
    let resume = recv_until_type(&mut socket, "pause").await;
    assert_eq!(resume["payload"]["paused"], false);
    assert!(resume["payload"].get("remainingMs").is_none());
}

#[tokio::test]
async fn pause_request_without_a_playing_job_is_rejected() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "pause.request",
            "cli-pause-empty-0001",
            json!({ "paused": true }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], false);
    assert_eq!(ack["payload"]["error"]["code"], "nothing_playing");
}

#[tokio::test]
async fn seek_request_moves_the_job_clock() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 30).await;
    let started = UtcDateTime::now() - time::Duration::seconds(2);
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        30,
        JobStatus::Playing,
        Some(started),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    // The server reads its clock while it handles the request, between these
    // two readings. On a loaded machine any time may pass before and during
    // that handling, so the position is bounded by the time actually played
    // instead of a fixed tolerance around 12 s.
    let sent_at = UtcDateTime::now();
    send_value(
        &mut socket,
        &envelope(
            "seek.request",
            "cli-seek-forward-0001",
            json!({ "deltaSec": 10 }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ref"], "cli-seek-forward-0001");
    assert_eq!(ack["payload"]["ok"], true);
    let seek = recv_until_type(&mut socket, "seek").await;
    let answered_at = UtcDateTime::now();
    assert_eq!(seek["payload"]["jobId"], job_id.to_canonical());
    assert_eq!(seek["payload"]["paused"], false);
    let position = seek["payload"]["positionMs"]
        .as_u64()
        .expect("position du seek");
    let remaining = seek["payload"]["remainingMs"]
        .as_u64()
        .expect("restant du seek");
    // Time played at `at`, in the whole milliseconds the job clock is kept in.
    let played_ms = |at: UtcDateTime| {
        u64::try_from(datetime_to_ms(at) - datetime_to_ms(started)).expect("time played")
    };
    let earliest = played_ms(sent_at) + 10_000;
    let latest = played_ms(answered_at) + 10_000;
    assert!(
        (earliest..=latest).contains(&position),
        "expected the time played plus 10 s, between {earliest} and {latest} ms, got {position}"
    );
    assert_eq!(position + remaining, 30_000);

    // L'ancre du job a reculé du déplacement demandé (10 s), pas de la position.
    let stored = server
        .db
        .playback_jobs()
        .get(job_id)
        .await
        .expect("lecture du job")
        .expect("job présent");
    let shift_ms = (stored.started_at.expect("job démarré") - started).whole_milliseconds();
    assert!(
        (shift_ms + 10_000).abs() < 1_500,
        "started_at doit reculer d'environ 10 s, décalage reçu {shift_ms} ms"
    );
    assert_eq!(stored.status, JobStatus::Playing);
}

#[tokio::test]
async fn seek_request_preserves_the_pause() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    seed_overlay_client(&server.db, &guild, TOKEN_B, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 30).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        30,
        JobStatus::Playing,
        Some(UtcDateTime::now() - time::Duration::seconds(5)),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "pause.request",
            "cli-seek-pause-0001",
            json!({ "paused": true }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true);
    let pause = recv_until_type(&mut socket, "pause").await;
    assert_eq!(pause["payload"]["paused"], true);

    send_value(
        &mut socket,
        &envelope(
            "seek.request",
            "cli-seek-pause-0002",
            json!({ "positionRatio": 0.5 }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true);
    let seek = recv_until_type(&mut socket, "seek").await;
    assert_eq!(seek["payload"]["jobId"], job_id.to_canonical());
    assert_eq!(seek["payload"]["paused"], true);
    assert_eq!(seek["payload"]["positionMs"], 15_000);
    assert_eq!(seek["payload"]["remainingMs"], 15_000);

    // La pause garde son restant déplacé : la reprise ne le recalcule pas.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    send_value(
        &mut socket,
        &envelope(
            "pause.request",
            "cli-seek-pause-0003",
            json!({ "paused": false }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true);
    let resume = recv_until_type(&mut socket, "pause").await;
    assert_eq!(resume["payload"]["paused"], false);

    let mut late = connect(server.addr).await;
    let welcome = handshake(&mut late, TOKEN_B).await;
    let remaining = welcome["payload"]["currentJob"]["remainingMs"]
        .as_u64()
        .expect("restant du job après reprise");
    assert!(
        (14_800..=15_200).contains(&remaining),
        "le restant repris doit rester autour de 15 s, reçu {remaining}"
    );
}

#[tokio::test]
async fn seek_request_rejects_an_invalid_target_and_a_missing_job() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    // Les deux cibles à la fois : refus avant même de chercher un job.
    send_value(
        &mut socket,
        &envelope(
            "seek.request",
            "cli-seek-invalid-0001",
            json!({ "deltaSec": 5, "positionRatio": 0.5 }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], false);
    assert_eq!(ack["payload"]["error"]["code"], "bad_request");

    // Cible valide mais aucun média en cours.
    send_value(
        &mut socket,
        &envelope(
            "seek.request",
            "cli-seek-invalid-0002",
            json!({ "positionRatio": 0.5 }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], false);
    assert_eq!(ack["payload"]["error"]["code"], "nothing_playing");
}

#[tokio::test]
async fn stop_for_everyone_is_journalled_as_an_overlay_action() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    seed_job(
        &server.db,
        &guild,
        asset_id,
        12,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    // No `jobId`: the whole guild's playback stops.
    send_value(
        &mut socket,
        &envelope(
            "stop.request",
            "cli-stop-all-0001",
            json!({ "source": "admin" }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true);
    // The engine may broadcast one stop frame per stopped job; the journal is
    // what this test checks.
    let _stop = recv_until_type(&mut socket, "stop").await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let rows: Vec<(Option<String>, String, String, Option<String>)> = sqlx::query_as(
            "SELECT actor_method, method, path, guild_id FROM admin_audit \
              WHERE action = 'overlay.playback_stop'",
        )
        .fetch_all(server.db.pool())
        .await
        .expect("lecture du journal");
        if let Some((actor_method, method, path, guild_id)) = rows.first() {
            assert_eq!(actor_method.as_deref(), Some("overlay"));
            assert_eq!(method, "WS");
            assert_eq!(path, "/ws");
            assert_eq!(guild_id.as_deref(), Some(guild.as_str()));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "la ligne d'audit de l'arrêt global manque"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Rows of the journal for a stop asked from an overlay.
async fn playback_stop_audit_rows(db: &Db) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM admin_audit WHERE action = 'overlay.playback_stop'")
        .fetch_one(db.pool())
        .await
        .expect("lecture du journal")
}

/// Waits for the session to have handled every frame sent so far (frames of
/// one socket are processed in order; `peers.request` is acked).
async fn wait_for_session(socket: &mut WsClient, id: &str) {
    send_value(socket, &envelope("peers.request", id, json!({}))).await;
    loop {
        let ack = recv_until_type(socket, "ack").await;
        if ack["payload"]["ref"] == id {
            return;
        }
    }
}

#[tokio::test]
async fn a_stop_naming_its_media_is_journalled_like_a_stop_for_everyone() {
    // The overlay names the media it stops: that stop still ends the playback
    // of every overlay of the guild, so it is journalled.
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        12,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "stop.request",
            "cli-stop-named-0001",
            json!({ "jobId": job_id.to_canonical(), "source": "user" }),
        ),
    )
    .await;
    let stop = recv_until_type(&mut socket, "stop").await;
    assert_eq!(stop["payload"]["jobId"], job_id.to_canonical());
    wait_for_session(&mut socket, "cli-peers-sync-0002").await;

    assert_eq!(job_status(&server.db, job_id).await, JobStatus::Done);
    assert_eq!(playback_stop_audit_rows(&server.db).await, 1);
}

#[tokio::test]
async fn a_late_stop_names_a_finished_media_and_leaves_the_next_one_playing() {
    // An overlay still showing a finished media asks to stop it while the
    // guild already plays the next one: nothing changes for the others, and
    // the late overlay is told to remove the media it named.
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let finished = seed_job(
        &server.db,
        &guild,
        asset_id,
        12,
        JobStatus::Done,
        Some(UtcDateTime::now()),
    )
    .await;
    let playing = seed_job(
        &server.db,
        &guild,
        asset_id,
        12,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "stop.request",
            "cli-stop-late-0001",
            json!({ "jobId": finished.to_canonical(), "source": "user" }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ref"], "cli-stop-late-0001");
    assert_eq!(ack["payload"]["ok"], true);
    let stop = recv_until_type(&mut socket, "stop").await;
    assert_eq!(stop["payload"]["reason"], "manual");
    assert_eq!(stop["payload"]["jobId"], finished.to_canonical());
    wait_for_session(&mut socket, "cli-peers-sync-0003").await;

    assert_eq!(job_status(&server.db, playing).await, JobStatus::Playing);
    // Nothing was stopped: nothing to journal.
    assert_eq!(playback_stop_audit_rows(&server.db).await, 0);
}

/// Sends a `playback.ended` then waits for the session to have handled it
/// (frames of one socket are processed in order; `peers.request` is acked).
async fn send_playback_ended(socket: &mut WsClient, job_id: PlaybackJobId, reason: &str) {
    send_value(
        socket,
        &envelope(
            "playback.ended",
            "cli-playback-ended-0001",
            json!({ "jobId": job_id.to_canonical(), "reason": reason }),
        ),
    )
    .await;
    send_value(
        socket,
        &envelope("peers.request", "cli-peers-sync-0001", json!({})),
    )
    .await;
    let ack = recv_until_type(socket, "ack").await;
    assert_eq!(ack["payload"]["ref"], "cli-peers-sync-0001");
}

async fn job_status(db: &Db, job_id: PlaybackJobId) -> JobStatus {
    db.playback_jobs()
        .get(job_id)
        .await
        .expect("lecture du job")
        .expect("job présent")
        .status
}

/// Nombre de jobs de lecture d'une guilde (tous statuts confondus).
async fn job_count(db: &Db, guild_id: &GuildId) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM playback_jobs WHERE guild_id = ?")
        .bind(guild_id.as_str())
        .fetch_one(db.pool())
        .await
        .expect("comptage des jobs")
}

#[tokio::test]
async fn local_stop_of_the_only_overlay_releases_the_job() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        12,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_playback_ended(&mut socket, job_id, "local").await;

    assert_eq!(job_status(&server.db, job_id).await, JobStatus::Done);
}

#[tokio::test]
async fn local_stop_keeps_the_job_playing_for_the_other_overlays() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    seed_overlay_client(&server.db, &guild, TOKEN_B, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        12,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut stopping = connect(server.addr).await;
    handshake(&mut stopping, TOKEN).await;
    let mut watching = connect(server.addr).await;
    handshake(&mut watching, TOKEN_B).await;

    send_playback_ended(&mut stopping, job_id, "local").await;
    assert_eq!(job_status(&server.db, job_id).await, JobStatus::Playing);

    // The overlay still playing reports the real end: the job is released.
    send_playback_ended(&mut watching, job_id, "completed").await;
    assert_eq!(job_status(&server.db, job_id).await, JobStatus::Done);
}

/// The other overlays would keep the paused media frozen on their screen.
#[tokio::test]
async fn the_end_of_a_paused_job_resumes_the_other_overlays() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    seed_overlay_client(&server.db, &guild, TOKEN_B, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 30).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        30,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut ending = connect(server.addr).await;
    handshake(&mut ending, TOKEN).await;
    let mut watching = connect(server.addr).await;
    handshake(&mut watching, TOKEN_B).await;

    send_value(
        &mut ending,
        &envelope(
            "pause.request",
            "cli-pause-request-0001",
            json!({ "paused": true }),
        ),
    )
    .await;
    // The requester gets its ack first, then the shared pause.
    let ack = recv_until_type(&mut ending, "ack").await;
    assert_eq!(ack["payload"]["ref"], "cli-pause-request-0001");
    let pause = recv_until_type(&mut ending, "pause").await;
    assert_eq!(pause["payload"]["paused"], true);
    let pause = recv_until_type(&mut watching, "pause").await;
    assert_eq!(pause["payload"]["paused"], true);

    send_playback_ended(&mut ending, job_id, "completed").await;
    assert_eq!(job_status(&server.db, job_id).await, JobStatus::Done);

    let resume = recv_until_type(&mut watching, "pause").await;
    assert_eq!(
        resume["payload"],
        json!({ "paused": false, "jobId": job_id.to_canonical() })
    );
}

/// Holds the broadcasts of the hub until the engine has been busy for a while,
/// or for 3 s. Returns once they are held; the thread tells if it was busy.
///
/// Off the runtime: a session blocked on a send can stall the timers of Tokio.
fn hold_broadcasts_until_the_engine_waits(
    hub: &Arc<Hub>,
    guild: &GuildId,
) -> std::thread::JoinHandle<bool> {
    let (holding, held) = std::sync::mpsc::channel();
    let hub = Arc::clone(hub);
    let guild = guild.clone();
    let thread = std::thread::spawn(move || {
        let engine = hub.engine().expect("engine started by the hello");
        let _broadcasts = hub.hold_broadcasts();
        holding.send(()).expect("test still running");
        let start = std::time::Instant::now();
        let mut busy_since = None;
        while start.elapsed() < Duration::from_secs(3) {
            let read = std::pin::pin!(engine.paused_state(&guild));
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            if read.poll(&mut context).is_ready() {
                busy_since = None;
            } else {
                // Nothing else keeps the engine this long.
                let since = busy_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() > Duration::from_millis(300) {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    });
    held.recv().expect("broadcasts held");
    thread
}

/// The engine waits for the frame of a pause, a seek or a resume to be queued.
/// Sent once the engine is free, it could follow the resume of a job that ended
/// meanwhile and freeze the other overlays for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_waits_until_a_pause_a_seek_or_a_resume_is_sent() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 30).await;
    let started_at = Some(UtcDateTime::now());
    seed_job(
        &server.db,
        &guild,
        asset_id,
        30,
        JobStatus::Playing,
        started_at,
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;
    // No tick: it could be the one that keeps the engine.
    let engine = server.hub.engine().expect("engine started by the hello");
    engine.request_shutdown();

    for (request, payload, sent) in [
        ("pause.request", json!({ "paused": true }), "pause"),
        ("seek.request", json!({ "positionRatio": 0.5 }), "seek"),
        ("pause.request", json!({ "paused": false }), "pause"),
    ] {
        // One pause request per second at most.
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let engine_waits = hold_broadcasts_until_the_engine_waits(&server.hub, &guild);
        send_value(
            &mut socket,
            &envelope(request, "cli-held-request-0001", payload.clone()),
        )
        .await;
        assert!(
            engine_waits.join().expect("thread ended"),
            "{request} {payload}: sent once the engine was free"
        );
        let ack = recv_until_type(&mut socket, "ack").await;
        assert_eq!(ack["payload"]["ok"], true, "{request} {payload}");
        recv_until_type(&mut socket, sent).await;
    }
}

#[tokio::test]
async fn invite_read_only_cannot_end_playback() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(
        &server.db,
        &guild,
        TOKEN,
        OverlaySessionMode::InviteReadOnly,
    )
    .await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        12,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_playback_ended(&mut socket, job_id, "completed").await;

    assert_eq!(job_status(&server.db, job_id).await, JobStatus::Playing);
}

#[tokio::test]
async fn playback_ended_from_another_guild_is_refused() {
    let server = start_server().await;
    let job_guild = seed_guild(&server.db).await;
    let other_guild = seed_guild_with_id(
        &server.db,
        GuildId::parse("223456789012345678").expect("guilde B"),
    )
    .await;
    seed_overlay_client(
        &server.db,
        &other_guild,
        TOKEN_B,
        OverlaySessionMode::Normal,
    )
    .await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let job_id = seed_job(
        &server.db,
        &job_guild,
        asset_id,
        12,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake_for_guild(&mut socket, TOKEN_B, "223456789012345678").await;

    send_playback_ended(&mut socket, job_id, "completed").await;

    assert_eq!(job_status(&server.db, job_id).await, JobStatus::Playing);
}

#[tokio::test]
async fn leaving_member_does_not_stop_other_overlays() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let member_a = seed_member(&server.db, &guild, "Alice", None).await;
    let member_b = seed_member(&server.db, &guild, "Bob", None).await;
    let client_a = seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let client_b =
        seed_overlay_client(&server.db, &guild, TOKEN_B, OverlaySessionMode::Normal).await;
    server
        .db
        .overlay_clients()
        .set_member(client_a, member_a)
        .await
        .expect("membre A rattaché");
    server
        .db
        .overlay_clients()
        .set_member(client_b, member_b)
        .await
        .expect("membre B rattaché");
    let asset_id = seed_media_asset(&server.db, 12).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        12,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;

    let mut socket_a = connect(server.addr).await;
    handshake(&mut socket_a, TOKEN).await;
    let mut socket_b = connect(server.addr).await;
    handshake(&mut socket_b, TOKEN_B).await;

    let app = crate::app::router_with_hub(server.state.clone(), Arc::clone(&server.hub));
    let request = Request::builder()
        .method("POST")
        .uri("/overlay/leave")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .expect("requête leave");
    let response = app.oneshot(request).await.expect("réponse leave");
    assert_eq!(response.status(), StatusCode::OK);

    // `peers.request` est throttlé à 2 s : attendre la fenêtre pour obtenir
    // une trame de contrôle après le départ.
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    send_value(
        &mut socket_b,
        &envelope("peers.request", "cli-peers-after-leave", json!({})),
    )
    .await;
    for _ in 0..10 {
        let value = recv_value(&mut socket_b).await;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert_ne!(
            kind, "stop",
            "le départ d'un membre ne doit pas stopper la guilde"
        );
        if kind == "peers" {
            break;
        }
    }

    let client_b = server
        .db
        .overlay_clients()
        .get(client_b)
        .await
        .expect("lecture client B")
        .expect("client B");
    assert!(client_b.revoked_at.is_none());
    assert_eq!(job_status(&server.db, job_id).await, JobStatus::Playing);
}

#[tokio::test]
async fn invite_read_only_refuses_media_trigger() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let member_id = seed_member(&server.db, &guild, "Invité", None).await;
    server
        .db
        .guild_members()
        .set_role(member_id, GuildRole::Guest)
        .await
        .expect("rôle invité");
    let client_id = seed_overlay_client(
        &server.db,
        &guild,
        TOKEN,
        OverlaySessionMode::InviteReadOnly,
    )
    .await;
    server
        .db
        .overlay_clients()
        .set_member(client_id, member_id)
        .await
        .expect("membre rattaché");
    let mut socket = connect(server.addr).await;
    let welcome = handshake(&mut socket, TOKEN).await;
    assert_eq!(welcome["payload"]["sessionMode"], "invite_read_only");

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-0001",
            json!({ "itemId": "clx7q2x0b0004abcd1234efgh", "trigger": "shortcut" }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], false);
    // The guest has no `triggerPlayback`: the matrix refuses it, not the
    // read-only session shortcut.
    assert_eq!(ack["payload"]["error"]["code"], "forbidden");
}

/// A read-only session is a guest for the rights matrix: granting a playback
/// right to guests lets the invited session act, up to the normal item checks.
#[tokio::test]
async fn invite_read_only_playback_mutations_follow_the_matrix() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let member_id = seed_member(&server.db, &guild, "Invité", None).await;
    server
        .db
        .guild_members()
        .set_role(member_id, GuildRole::Guest)
        .await
        .expect("rôle invité");
    let client_id = seed_overlay_client(
        &server.db,
        &guild,
        TOKEN,
        OverlaySessionMode::InviteReadOnly,
    )
    .await;
    server
        .db
        .overlay_clients()
        .set_member(client_id, member_id)
        .await
        .expect("membre rattaché");
    grant_overlay_rights(
        &server.state,
        &[
            (RightsAction::TriggerPlayback, RightsRole::Guest, true),
            (RightsAction::StopPlayback, RightsRole::Guest, true),
        ],
    );

    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    // Rights pass, then the unknown item is reported by the normal path.
    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-guest-trigger",
            json!({ "itemId": MediaBoardItemId::new_v4().to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], false, "{ack}");
    assert_eq!(ack["payload"]["error"]["code"], "item_not_found", "{ack}");

    send_value(
        &mut socket,
        &envelope("stop.request", "cli-guest-stop", json!({ "jobId": null })),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true, "{ack}");

    // No job is playing: these refusals come from the engine, not read-only.
    send_value(
        &mut socket,
        &envelope(
            "pause.request",
            "cli-guest-pause",
            json!({ "paused": true }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["error"]["code"], "nothing_playing", "{ack}");

    send_value(
        &mut socket,
        &envelope("seek.request", "cli-guest-seek", json!({ "deltaSec": 5 })),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["error"]["code"], "nothing_playing", "{ack}");
}

/// The invited session must not inherit the attached member's role: an admin
/// whose device is in `invite_read_only` is a guest for the matrix.
#[tokio::test]
async fn invite_read_only_session_maps_to_guest_rights() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let member_id = seed_member(&server.db, &guild, "Alice", None).await;
    let client_id = seed_overlay_client(
        &server.db,
        &guild,
        TOKEN,
        OverlaySessionMode::InviteReadOnly,
    )
    .await;
    server
        .db
        .overlay_clients()
        .set_member(client_id, member_id)
        .await
        .expect("membre rattaché");
    grant_overlay_rights(
        &server.state,
        &[
            (RightsAction::StopPlayback, RightsRole::Member, true),
            (RightsAction::StopPlayback, RightsRole::Guest, false),
        ],
    );

    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;
    send_value(
        &mut socket,
        &envelope("stop.request", "cli-guest-scope", json!({ "jobId": null })),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], false, "{ack}");
    assert_eq!(ack["payload"]["error"]["code"], "forbidden", "{ack}");
}

/// Applique une matrice de droits connue au serveur de test.
fn grant_overlay_rights(state: &AppState, cells: &[(RightsAction, RightsRole, bool)]) {
    let mut table = RightsTable::new();
    for (action, role, allowed) in cells {
        table.set_override(Surface::Overlay, *action, *role, *allowed);
    }
    state.rights.replace(table);
}

/// Les mutations de lecture passent par la matrice des droits : un membre à qui
/// l'action est refusée reçoit un `ack` `forbidden` et aucun état n'est diffusé.
#[tokio::test]
async fn rights_deny_playback_mutations_on_the_socket() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let member_id = seed_member(&server.db, &guild, "Alice", None).await;
    let client_id =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    server
        .db
        .overlay_clients()
        .set_member(client_id, member_id)
        .await
        .expect("membre rattaché");
    let asset_id = seed_media_asset(&server.db, 120).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        120,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;

    // triggerPlayback et stopPlayback refusés au membre.
    grant_overlay_rights(
        &server.state,
        &[
            (RightsAction::TriggerPlayback, RightsRole::Member, false),
            (RightsAction::StopPlayback, RightsRole::Member, false),
        ],
    );

    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    for (kind, id, payload) in [
        (
            "media.trigger",
            "cli-rights-media",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
        (
            "stop.request",
            "cli-rights-stop",
            json!({ "jobId": job_id.to_canonical() }),
        ),
        (
            "pause.request",
            "cli-rights-pause",
            json!({ "paused": true }),
        ),
        ("seek.request", "cli-rights-seek", json!({ "deltaSec": 5 })),
    ] {
        send_value(&mut socket, &envelope(kind, id, payload)).await;
        let ack = recv_until_type(&mut socket, "ack").await;
        assert_eq!(ack["payload"]["ref"], id, "{ack}");
        assert_eq!(ack["payload"]["ok"], false, "{ack}");
        assert_eq!(ack["payload"]["error"]["code"], "forbidden", "{ack}");
    }
    assert_eq!(
        job_status(&server.db, job_id).await,
        JobStatus::Playing,
        "un refus ne doit rien arrêter"
    );

    // Rétablir les droits laisse passer immédiatement : le refus n'a pas
    // consommé le throttle d'une seconde.
    grant_overlay_rights(&server.state, &[]);
    send_value(
        &mut socket,
        &envelope(
            "stop.request",
            "cli-rights-stop-allowed",
            json!({ "jobId": job_id.to_canonical() }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ref"], "cli-rights-stop-allowed");
    assert_eq!(ack["payload"]["ok"], true, "{ack}");
    let stop = recv_until_type(&mut socket, "stop").await;
    assert_eq!(stop["payload"]["jobId"], job_id.to_canonical());
    assert_eq!(job_status(&server.db, job_id).await, JobStatus::Done);
}

/// `stopPlayback` garde `stop.request` indépendamment de `triggerPlayback` :
/// un membre peut lancer une lecture sans pouvoir l'arrêter.
#[tokio::test]
async fn rights_guard_stop_request_with_stop_playback() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let member_id = seed_member(&server.db, &guild, "Alice", None).await;
    let client_id =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    server
        .db
        .overlay_clients()
        .set_member(client_id, member_id)
        .await
        .expect("membre rattaché");
    let asset_id = seed_media_asset(&server.db, 120).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        120,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    grant_overlay_rights(
        &server.state,
        &[(RightsAction::StopPlayback, RightsRole::Member, false)],
    );

    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    // `media.trigger` reste autorisé (triggerPlayback par défaut).
    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-rights-trigger-allowed",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true, "{ack}");

    send_value(
        &mut socket,
        &envelope(
            "stop.request",
            "cli-rights-stop-denied",
            json!({ "jobId": job_id.to_canonical() }),
        ),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["error"]["code"], "forbidden", "{ack}");
    assert_eq!(job_status(&server.db, job_id).await, JobStatus::Playing);
}

#[tokio::test]
async fn media_trigger_acks_playing_with_job_id() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-playing",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;

    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true, "{ack}");
    assert_eq!(ack["payload"]["outcome"], "playing");
    assert!(ack["payload"].get("position").is_none(), "{ack}");
    let job_id = ack["payload"]["jobId"].as_str().expect("jobId de l'ack");
    let stored = server
        .db
        .playback_jobs()
        .get(PlaybackJobId::parse(job_id).expect("jobId valide"))
        .await
        .expect("lecture du job")
        .expect("job créé");
    assert_eq!(stored.status, JobStatus::Playing);
    assert_eq!(stored.source, JobSource::Board);
}

#[tokio::test]
async fn media_trigger_uses_the_payload_caption_over_the_stored_message() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    let item_id =
        seed_board_item_with_message(&server.db, &guild, asset_id, "Ancienne légende").await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-caption",
            json!({
                "itemId": item_id.to_canonical(),
                "trigger": "ui",
                "message": "Légende locale",
            }),
        ),
    )
    .await;

    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true, "{ack}");
    let job_id = ack["payload"]["jobId"].as_str().expect("jobId de l'ack");
    let stored = server
        .db
        .playback_jobs()
        .get(PlaybackJobId::parse(job_id).expect("jobId valide"))
        .await
        .expect("lecture du job")
        .expect("job créé");
    assert_eq!(stored.text.as_deref(), Some("Légende locale"));
    assert!(stored.show_text);
}

#[tokio::test]
async fn media_trigger_empty_caption_suppresses_the_stored_message() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    let item_id =
        seed_board_item_with_message(&server.db, &guild, asset_id, "Ancienne légende").await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-empty-caption",
            json!({
                "itemId": item_id.to_canonical(),
                "trigger": "ui",
                "message": "",
            }),
        ),
    )
    .await;

    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true, "{ack}");
    let job_id = ack["payload"]["jobId"].as_str().expect("jobId de l'ack");
    let stored = server
        .db
        .playback_jobs()
        .get(PlaybackJobId::parse(job_id).expect("jobId valide"))
        .await
        .expect("lecture du job")
        .expect("job créé");
    assert_eq!(stored.text, None);
    assert!(!stored.show_text);
}

#[tokio::test]
async fn media_trigger_without_caption_keeps_the_stored_message_for_old_clients() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    let item_id =
        seed_board_item_with_message(&server.db, &guild, asset_id, "Ancienne légende").await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-legacy-caption",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;

    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true, "{ack}");
    let job_id = ack["payload"]["jobId"].as_str().expect("jobId de l'ack");
    let stored = server
        .db
        .playback_jobs()
        .get(PlaybackJobId::parse(job_id).expect("jobId valide"))
        .await
        .expect("lecture du job")
        .expect("job créé");
    assert_eq!(stored.text.as_deref(), Some("Ancienne légende"));
    assert!(stored.show_text);
}

#[tokio::test]
async fn media_trigger_uses_the_live_member_profile() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client_id =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let member_id = seed_member(
        &server.db,
        &guild,
        "Ancien profil",
        Some("https://cdn.example/old.png"),
    )
    .await;
    server
        .db
        .overlay_clients()
        .set_member(client_id, member_id)
        .await
        .expect("rattachement du membre");
    let asset_id = seed_media_asset(&server.db, 120).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;

    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    // Le profil est modifié APRÈS l'ouverture de la session : le trigger doit
    // lire la valeur courante en base, pas celle copiée à la connexion.
    let app = crate::app::router_with_hub(server.state.clone(), Arc::clone(&server.hub));
    let profile = json!({
        "displayName": "Nouveau profil",
        "avatar": "https://cdn.example/new.png",
    });
    let request = Request::builder()
        .method("PATCH")
        .uri("/overlay/profile")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&profile).expect("profil JSON"),
        ))
        .expect("requête de profil");
    let response = app.oneshot(request).await.expect("réponse PATCH");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("corps du profil");
    let body: Value = serde_json::from_slice(&bytes).expect("JSON du profil");
    assert_eq!(body["updated"], true);

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-profile",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;

    let play = recv_until_type(&mut socket, "play").await;
    assert_eq!(
        play["payload"]["author"]["name"], "Nouveau profil",
        "{play}"
    );
    assert_eq!(
        play["payload"]["author"]["image"], "https://cdn.example/new.png",
        "{play}"
    );
}

#[tokio::test]
async fn second_media_trigger_acks_queued_at_position_one() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    // Un second item : depuis B-02, la répétition du *même* item dans la
    // fenêtre est coalescée (voir
    // `burst_of_identical_media_triggers_creates_a_single_job`) ; un vrai
    // changement de média doit toujours être mis en file.
    let other_asset_id = seed_media_asset(&server.db, 120).await;
    let other_item_id = seed_ready_board_item(&server.db, &guild, other_asset_id).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-first",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let first = recv_until_type(&mut socket, "ack").await;
    assert_eq!(first["payload"]["outcome"], "playing", "{first}");
    let first_job_id = first["payload"]["jobId"]
        .as_str()
        .expect("jobId du premier ack")
        .to_owned();

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-second",
            json!({ "itemId": other_item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let second = recv_until_type(&mut socket, "ack").await;
    assert_eq!(second["payload"]["ok"], true, "{second}");
    assert_eq!(second["payload"]["outcome"], "queued");
    assert_eq!(second["payload"]["position"], 1);
    assert_ne!(
        second["payload"]["jobId"].as_str(),
        Some(first_job_id.as_str())
    );
    assert_eq!(
        job_count(&server.db, &guild).await,
        2,
        "deux médias distincts doivent créer deux jobs"
    );
}

/// B-02 : une rafale de `media.trigger` identiques ne crée qu'un job et
/// n'exécute les lectures qu'une fois. Chaque trame est tout de même acquittée
/// (`ok:true`, même jobId) : un client ou le loadtest ne reste pas en attente.
#[tokio::test]
async fn burst_of_identical_media_triggers_creates_a_single_job() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    for index in 0..5 {
        send_value(
            &mut socket,
            &envelope(
                "media.trigger",
                &format!("cli-media-burst-{index:04}"),
                json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
            ),
        )
        .await;
    }

    let mut job_ids = Vec::new();
    for _ in 0..5 {
        let ack = recv_until_type(&mut socket, "ack").await;
        assert_eq!(ack["payload"]["ok"], true, "{ack}");
        assert_eq!(ack["payload"]["outcome"], "playing", "{ack}");
        job_ids.push(
            ack["payload"]["jobId"]
                .as_str()
                .expect("jobId de l'ack")
                .to_owned(),
        );
    }
    assert!(
        job_ids.iter().all(|job_id| job_id == &job_ids[0]),
        "les trames coalescées doivent ré-acquitter le même job : {job_ids:?}"
    );
    assert_eq!(
        job_count(&server.db, &guild).await,
        1,
        "une rafale identique ne doit créer qu'un seul job"
    );
}

/// B-02 : la fenêtre n'est pas un blocage définitif — le même média peut être
/// redéclenché une fois la fenêtre écoulée.
#[tokio::test]
async fn same_media_can_be_triggered_again_after_the_window() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-window-first",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let first = recv_until_type(&mut socket, "ack").await;
    assert_eq!(first["payload"]["outcome"], "playing", "{first}");
    let first_job_id = first["payload"]["jobId"]
        .as_str()
        .expect("jobId du premier ack")
        .to_owned();

    tokio::time::sleep(Duration::from_millis(1_100)).await;

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-window-second",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let second = recv_until_type(&mut socket, "ack").await;
    assert_eq!(second["payload"]["ok"], true, "{second}");
    assert_eq!(second["payload"]["outcome"], "queued", "{second}");
    assert_ne!(
        second["payload"]["jobId"].as_str(),
        Some(first_job_id.as_str()),
        "passé la fenêtre, le même média crée un nouveau job"
    );
    assert_eq!(job_count(&server.db, &guild).await, 2);
}

/// B-02 : la garde vit dans la session — deux guildes (donc deux sessions)
/// restent indépendantes.
#[tokio::test]
async fn media_trigger_windows_are_independent_across_guilds() {
    let server = start_server().await;
    let guild_a = seed_guild(&server.db).await;
    let guild_b = seed_guild_with_id(
        &server.db,
        GuildId::parse("223456789012345678").expect("guilde B"),
    )
    .await;
    seed_overlay_client(&server.db, &guild_a, TOKEN, OverlaySessionMode::Normal).await;
    seed_overlay_client(&server.db, &guild_b, TOKEN_B, OverlaySessionMode::Normal).await;
    let item_a = seed_ready_board_item(
        &server.db,
        &guild_a,
        seed_media_asset(&server.db, 120).await,
    )
    .await;
    let item_b = seed_ready_board_item(
        &server.db,
        &guild_b,
        seed_media_asset(&server.db, 120).await,
    )
    .await;

    let mut socket_a = connect(server.addr).await;
    handshake(&mut socket_a, TOKEN).await;
    let mut socket_b = connect(server.addr).await;
    handshake_for_guild(&mut socket_b, TOKEN_B, "223456789012345678").await;

    send_value(
        &mut socket_a,
        &envelope(
            "media.trigger",
            "cli-media-guild-a",
            json!({ "itemId": item_a.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let ack_a = recv_until_type(&mut socket_a, "ack").await;
    assert_eq!(ack_a["payload"]["ok"], true, "{ack_a}");

    send_value(
        &mut socket_b,
        &envelope(
            "media.trigger",
            "cli-media-guild-b",
            json!({ "itemId": item_b.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let ack_b = recv_until_type(&mut socket_b, "ack").await;
    assert_eq!(ack_b["payload"]["ok"], true, "{ack_b}");

    assert_ne!(
        ack_a["payload"]["jobId"].as_str(),
        ack_b["payload"]["jobId"].as_str(),
        "chaque guilde crée son propre job"
    );
    assert_eq!(job_count(&server.db, &guild_a).await, 1);
    assert_eq!(job_count(&server.db, &guild_b).await, 1);
}

#[tokio::test]
async fn heartbeat_is_accepted_and_updates_last_seen() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client_id =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "heartbeat",
            "cli-heartbeat-0001",
            json!({
                "clientId": "client",
                "guildId": GUILD_ID,
                "appVersion": APP_VERSION
            }),
        ),
    )
    .await;
    let mut seen = false;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let stored = server
            .db
            .overlay_clients()
            .get(client_id)
            .await
            .expect("lecture client")
            .expect("client présent");
        if stored.last_seen_at.is_some() {
            seen = true;
            break;
        }
    }
    assert!(seen, "last_seen_at doit être mis à jour par le heartbeat");
}

#[tokio::test]
async fn peers_request_returns_ack_then_peers() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope("peers.request", "cli-peers-request-0001", json!({})),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true);
    let peers = recv_until_type(&mut socket, "peers").await;
    assert!(peers["payload"]["peers"]
        .as_array()
        .expect("peers array")
        .iter()
        .any(|peer| peer["label"] == "Auteur de test"));
}

#[tokio::test]
async fn playback_state_is_persisted_for_a_corresponding_job() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        12,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    let event = json!({ "jobId": job_id.to_canonical(), "state": "playing", "remainingMs": 9_500 });
    send_value(
        &mut socket,
        &envelope("playback.state", "cli-state-0001", event),
    )
    .await;
    let mut persisted = false;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let stored = server
            .db
            .playback_jobs()
            .get(job_id)
            .await
            .expect("lecture job")
            .expect("job présent");
        if stored.last_playback_state_at.is_some() {
            persisted = true;
            break;
        }
    }
    assert!(persisted, "playback.state doit mettre à jour le keep-alive");
}

// ---------------------------------------------------------------------------
// Tests unitaires du hub (registre et helpers)
// ---------------------------------------------------------------------------

#[test]
fn max_peers_is_frozen() {
    assert_eq!(MAX_PEERS, 8);
}

#[test]
fn sha256_token_hash_matches_the_reference_vector() {
    assert_eq!(
        hub::hash_token("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn close_reason_mapping_is_stable() {
    assert_eq!(
        hub::close_reason_for_code(close_code::REVOKED),
        lc_protocol::close_reason::REVOKED
    );
    assert_eq!(
        hub::close_reason_for_code(close_code::RATE_LIMITED),
        lc_protocol::close_reason::RATE_LIMITED
    );
    assert_eq!(
        hub::close_reason_for_code(close_code::NORMAL),
        lc_protocol::close_reason::CLIENT_SHUTDOWN
    );
    assert_eq!(
        hub::close_reason_for_code(close_code::GUILD_DELETED),
        lc_protocol::close_reason::GUILD_DELETED
    );
}

#[test]
fn signed_play_uses_the_adaptive_media_ttl() {
    let config = Config::from_pairs(vec![
        ("API_URL".to_owned(), "http://127.0.0.1:3000".to_owned()),
        ("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()),
    ])
    .expect("configuration de test");
    let payload = lc_protocol::PlayPayload {
        job_id: "job-1".to_owned(),
        media: Some(lc_protocol::MediaPayload {
            asset_id: "asset-1".to_owned(),
            url: String::new(),
            mime: "video/mp4".to_owned(),
            kind: ProtocolMediaKind::Video,
            duration_sec: Some(600),
            is_vertical: false,
            crop: None,
            start_offset_sec: Some(12),
            start_offset_cs: None,
            progressive_start_cs: None,
            artwork_asset_id: None,
            artwork_url: None,
            display_scale_percent: None,
        }),
        text: lc_protocol::TextPayload {
            value: "texte".to_owned(),
            enabled: true,
        },
        author: lc_protocol::AuthorPayload {
            name: "Auteur".to_owned(),
            image: None,
            enabled: true,
        },
        tweet_card: None,
        duration_sec: 588,
        duration_cs: Some(58_800),
        ..Default::default()
    };
    let now_sec = 1_700_000_000;
    let signed =
        hub::signed_play_payload(&payload, "client-1", &config, now_sec).expect("payload signé");
    let media = signed.media.expect("média signé");
    assert_eq!(media.start_offset_sec, Some(12));
    let expected_expiry = now_sec + 720;
    assert!(media.url.contains(&format!("exp={expected_expiry}")));
    assert!(media.url.contains("&startOffsetSec=12#t=12"));
    assert!(media.url.contains("sig="));
    assert!(media.url.contains("clientId=client-1"));
}

#[test]
fn signed_play_requests_a_progressive_window_with_start_cs() {
    let config = Config::from_pairs(vec![
        ("API_URL".to_owned(), "http://127.0.0.1:3000".to_owned()),
        ("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()),
    ])
    .expect("configuration de test");
    let payload = lc_protocol::PlayPayload {
        job_id: "job-progressive".to_owned(),
        media: Some(lc_protocol::MediaPayload {
            asset_id: "asset-progressive".to_owned(),
            url: String::new(),
            mime: "video/mp4".to_owned(),
            kind: ProtocolMediaKind::Video,
            duration_sec: Some(20),
            is_vertical: false,
            crop: None,
            start_offset_sec: Some(12),
            start_offset_cs: Some(1_234),
            progressive_start_cs: Some(1_234),
            artwork_asset_id: None,
            artwork_url: None,
            display_scale_percent: None,
        }),
        duration_sec: 8,
        duration_cs: Some(766),
        ..Default::default()
    };
    let now_sec = 1_700_000_000;
    let signed =
        hub::signed_play_payload(&payload, "client-1", &config, now_sec).expect("payload signé");
    let media = signed.media.expect("média signé");
    assert!(media.url.contains("&startCs=1234"), "{}", media.url);
    assert!(!media.url.contains("#t="), "{}", media.url);
    assert!(!media.url.contains("startOffsetSec"), "{}", media.url);

    // The start of the stream is the stream itself, not a window of it.
    let mut whole = payload;
    if let Some(media) = whole.media.as_mut() {
        media.progressive_start_cs = Some(0);
    }
    let signed = hub::signed_play_payload(&whole, "client-1", &config, now_sec).expect("signed");
    let url = signed.media.expect("media").url;
    assert!(!url.contains("startCs"), "{url}");
    assert!(!url.contains("startOffsetSec"), "{url}");
}

#[test]
fn signed_play_signs_the_audio_picture_with_the_media_expiry() {
    let config = Config::from_pairs(vec![
        ("API_URL".to_owned(), "http://127.0.0.1:3000".to_owned()),
        ("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()),
    ])
    .expect("configuration de test");
    let payload = lc_protocol::PlayPayload {
        job_id: "job-2".to_owned(),
        media: Some(lc_protocol::MediaPayload {
            asset_id: "audio-1".to_owned(),
            url: String::new(),
            mime: "audio/mpeg".to_owned(),
            kind: ProtocolMediaKind::Audio,
            duration_sec: Some(30),
            is_vertical: false,
            crop: None,
            start_offset_sec: None,
            start_offset_cs: None,
            progressive_start_cs: None,
            artwork_asset_id: Some("picture-1".to_owned()),
            artwork_url: None,
            display_scale_percent: None,
        }),
        duration_sec: 30,
        duration_cs: Some(3_000),
        ..Default::default()
    };
    let now_sec = 1_700_000_000;
    let signed =
        hub::signed_play_payload(&payload, "client-1", &config, now_sec).expect("payload signé");
    let media = signed.media.expect("média signé");
    let exp = media
        .url
        .split("exp=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .expect("expiration")
        .to_owned();
    let artwork_url = media.artwork_url.expect("image signée");
    let signature = crate::media_url::sign(
        MEDIA_SECRET.as_bytes(),
        "picture-1",
        "client-1",
        exp.parse().unwrap(),
    )
    .unwrap();
    assert_eq!(
        artwork_url,
        format!(
            "http://127.0.0.1:3000/overlay/media/picture-1?clientId=client-1&exp={exp}&sig={signature}"
        )
    );
    // Without a picture the field stays off the wire.
    let json = serde_json::to_value(&payload.media).unwrap();
    assert!(json.get("artworkUrl").is_none());
}

#[test]
fn playback_state_event_and_stop_payload_shapes_match_the_protocol() {
    let event = PlaybackStateEvent::new(guild_id(), None, PlaybackState::Playing, Some(1_000));
    assert_eq!(event.remaining_ms, Some(1_000));
    assert!(matches!(event.state, PlaybackState::Playing));
    let stop = lc_protocol::StopPayload {
        reason: StopReason::Preempt,
        job_id: None,
    };
    let json = serde_json::to_value(&stop).expect("sérialisation");
    assert_eq!(json["reason"], "preempt");
    assert!(json["jobId"].is_null());
    let state_payload = PlaybackStatePayload {
        job_id: "job".to_owned(),
        state: PlaybackState::Paused,
        remaining_ms: None,
    };
    let json = serde_json::to_value(&state_payload).expect("sérialisation");
    assert_eq!(json["state"], "paused");
    assert!(json["remainingMs"].is_null());
    let request = StopRequestPayload {
        job_id: Some("job".to_owned()),
        source: Some(StopRequestSource::Admin),
    };
    let json = serde_json::to_value(&request).expect("sérialisation");
    assert_eq!(json["source"], "admin");
    assert_eq!(json["jobId"], "job");
}

// ---------------------------------------------------------------------------
// COR-06 : Origin allowlist et plafonds de sockets
// ---------------------------------------------------------------------------

#[tokio::test]
async fn origin_tauri_localhost_is_allowed() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect_with_origin(server.addr, "http://tauri.localhost").await;
    let welcome = handshake(&mut socket, TOKEN).await;
    assert_eq!(welcome["payload"]["protocolVersion"], 2);
}

#[tokio::test]
async fn unknown_origin_is_closed_with_1008() {
    let server = start_server().await;
    let mut socket = connect_with_origin(server.addr, "https://evil.example").await;
    expect_close_with_reason(&mut socket, 1008, "origin_not_allowed").await;
}

#[tokio::test]
async fn too_many_sockets_per_client_are_rejected_with_4409() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client = seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut sockets = Vec::new();
    for _ in 0..MAX_SOCKETS_PER_CLIENT {
        let mut socket = connect(server.addr).await;
        let welcome = handshake(&mut socket, TOKEN).await;
        assert_eq!(welcome["payload"]["clientId"], client.to_canonical());
        sockets.push(socket);
    }
    let mut fourth = connect(server.addr).await;
    send_hello(&mut fourth, TOKEN, APP_VERSION).await;
    expect_close_with_reason(
        &mut fourth,
        close_code::RATE_LIMITED,
        "too_many_connections",
    )
    .await;
    drop(sockets.pop());
    tokio::time::sleep(Duration::from_millis(250)).await;
    let mut reconnected = connect(server.addr).await;
    let _welcome = handshake(&mut reconnected, TOKEN).await;
}

#[tokio::test]
async fn socket_caps_are_enforced_unit() {
    let hub = Hub::new();
    let guild = guild_id();
    let client = OverlayClientId::new_v4();
    for _ in 0..MAX_SOCKETS_PER_CLIENT {
        let (sender, _receiver) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        hub.register(
            guild.clone(),
            client,
            client.to_canonical(),
            "board".to_owned(),
            lc_protocol::SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect("sous le plafond client");
    }
    let (sender, _receiver) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    assert_eq!(
        hub.register(
            guild,
            client,
            client.to_canonical(),
            "board".to_owned(),
            lc_protocol::SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect_err("plafond client atteint"),
        hub::RegisterError::ClientLimit
    );

    let other_guild = GuildId::parse("123456789012345679").expect("guilde de test");
    for _ in 0..MAX_SOCKETS_PER_GUILD {
        let (sender, _receiver) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        hub.register(
            other_guild.clone(),
            OverlayClientId::new_v4(),
            "client".to_owned(),
            "board".to_owned(),
            lc_protocol::SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect("sous le plafond guilde");
    }
    let (sender, _receiver) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    assert_eq!(
        hub.register(
            other_guild,
            OverlayClientId::new_v4(),
            "client".to_owned(),
            "board".to_owned(),
            lc_protocol::SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect_err("plafond guilde atteint"),
        hub::RegisterError::GuildLimit
    );
}

/// B-01 : la file est bornée à 256 trames, un producteur synchrone ne bloque
/// jamais, et le dépassement demande la fermeture `4408 slow_client`.
#[test]
fn outbound_queue_is_bounded_and_full_producers_do_not_block() {
    let hub = Hub::new();
    let guild = guild_id();
    let client = OverlayClientId::new_v4();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    let (connection_id, close_rx) = hub
        .register(
            guild,
            client,
            client.to_canonical(),
            "board".to_owned(),
            lc_protocol::SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect("connexion enregistrée");

    assert_eq!(
        OUTBOUND_QUEUE_CAPACITY, 256,
        "budget T-00-02 : borne dure de 256 trames par connexion"
    );
    for _ in 0..OUTBOUND_QUEUE_CAPACITY {
        assert!(
            hub.send(connection_id, hub::OutFrame::Text("trame".to_owned())),
            "la file doit accepter exactement sa capacité"
        );
    }
    assert_eq!(
        hub.outbound_queue_depth(connection_id),
        Some(OUTBOUND_QUEUE_CAPACITY),
        "la profondeur ne dépasse jamais la capacité"
    );

    // Producteur synchrone : de toute façon `hub.send` n'a pas de `.await`,
    // donc ce test ne peut pas rester bloqué sur une file pleine.
    assert!(!hub.send(connection_id, hub::OutFrame::Text("débordement".to_owned())));
    assert_eq!(
        hub.outbound_queue_depth(connection_id),
        Some(OUTBOUND_QUEUE_CAPACITY),
        "la trame refusée n'agrandit pas la file"
    );
    assert_eq!(
        (*close_rx.borrow()).clone(),
        Some(hub::OutboundClose {
            code: close_code::FRAME_TOO_LARGE,
            reason: SLOW_CLIENT_REASON.to_owned(),
            explicit: false,
        }),
        "le client lent doit être fermé 4408 slow_client"
    );

    let mut drained = 0;
    while receiver.try_recv().is_ok() {
        drained += 1;
    }
    assert_eq!(
        drained, OUTBOUND_QUEUE_CAPACITY,
        "aucune trame au-delà de la capacité"
    );
    // Une fois la connexion marquée fermante, les productions suivantes sont
    // ignorées sans nouvelle notification ni log.
    assert!(!hub.send(connection_id, hub::OutFrame::Text("encore".to_owned())));
}

/// B-01 : une fermeture ciblée (révocation, arrêt admin) ne se perd pas
/// derrière une file pleine : elle est publiée hors file avec son propre code.
#[test]
fn close_frame_that_does_not_fit_is_routed_out_of_band() {
    let hub = Hub::new();
    let guild = guild_id();
    let client = OverlayClientId::new_v4();
    let (sender, _receiver) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    let (connection_id, close_rx) = hub
        .register(
            guild,
            client,
            client.to_canonical(),
            "board".to_owned(),
            lc_protocol::SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect("connexion enregistrée");
    for _ in 0..OUTBOUND_QUEUE_CAPACITY {
        assert!(hub.send(connection_id, hub::OutFrame::Text("trame".to_owned())));
    }

    assert!(
        hub.send(
            connection_id,
            hub::OutFrame::Close(close_code::REVOKED, "revoked".to_owned())
        ),
        "la fermeture d'une connexion existante doit être honorée hors file"
    );
    assert_eq!(
        (*close_rx.borrow()).clone(),
        Some(hub::OutboundClose {
            code: close_code::REVOKED,
            reason: "revoked".to_owned(),
            explicit: true,
        })
    );
}

/// B-01 (P2-1) : un close explicite gagne sur le `4408 slow_client` demandé
/// par la diffusion `stop` quand celle-ci sature la file. L'état précédent est
/// `OPEN` (255/256) ou `SLOW` (256/256), dans les deux cas le code explicite
/// doit être celui publié.
fn explicit_close_wins_over_slow_close_at(queue_len: usize) {
    let hub = Hub::new();
    let guild = guild_id();
    let client = OverlayClientId::new_v4();
    let (sender, _receiver) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    let (connection_id, close_rx) = hub
        .register(
            guild,
            client,
            client.to_canonical(),
            "board".to_owned(),
            lc_protocol::SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect("connexion enregistrée");
    for _ in 0..queue_len {
        assert!(hub.send(connection_id, hub::OutFrame::Text("trame".to_owned())));
    }

    // `close_client_with_reason(REVOKED)` diffuse d'abord le stop : à 255/256
    // il remplit la file, à 256/256 il la déborde et déclenche `slow_client`.
    // Le close explicite qui suit doit conserver son code dans les deux cas.
    assert!(hub.close_client_with_reason(&client.as_uuid(), close_code::REVOKED, "revoked"));
    assert_eq!(
        (*close_rx.borrow()).clone(),
        Some(hub::OutboundClose {
            code: close_code::REVOKED,
            reason: "revoked".to_owned(),
            explicit: true,
        }),
        "le close explicite doit remplacer le 4408 slow_client (file {queue_len}/256)"
    );
}

/// B-01 (P2-1) : le `stop` de la révocation remplit la 256e place ; le close
/// explicite part alors hors file, mais garde `4402 revoked`.
#[test]
fn explicit_close_wins_over_slow_close_when_stop_fills_the_queue() {
    explicit_close_wins_over_slow_close_at(OUTBOUND_QUEUE_CAPACITY - 1);
}

/// B-01 (P2-1) : file déjà pleine ; le `stop` déclenche `4408 slow_client`,
/// puis le close explicite remplace ce code par `4402 revoked`.
#[test]
fn explicit_close_wins_over_slow_close_when_the_queue_is_full() {
    explicit_close_wins_over_slow_close_at(OUTBOUND_QUEUE_CAPACITY);
}

/// B-01 (P3-1) : un `4408 slow_client` déjà publié est remplacé par le close
/// explicite, y compris quand la file est saturée (`previous == SLOW`).
#[test]
fn explicit_close_replaces_an_already_published_slow_close() {
    let hub = Hub::new();
    let guild = guild_id();
    let client = OverlayClientId::new_v4();
    let (sender, _receiver) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    let (connection_id, close_rx) = hub
        .register(
            guild,
            client,
            client.to_canonical(),
            "board".to_owned(),
            lc_protocol::SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect("connexion enregistrée");
    for _ in 0..OUTBOUND_QUEUE_CAPACITY {
        assert!(hub.send(connection_id, hub::OutFrame::Text("trame".to_owned())));
    }
    assert_eq!(
        (*close_rx.borrow()).clone(),
        None,
        "la file est pleine mais pas encore débordée"
    );
    assert!(!hub.send(connection_id, hub::OutFrame::Text("débordement".to_owned())));
    assert_eq!(
        (*close_rx.borrow()).clone(),
        Some(hub::OutboundClose {
            code: hub::SLOW_CLIENT_CLOSE_CODE,
            reason: SLOW_CLIENT_REASON.to_owned(),
            explicit: false,
        }),
        "le débordement initial publie bien le close lent"
    );

    assert!(hub.close_client_with_reason(&client.as_uuid(), close_code::REVOKED, "revoked"));
    assert_eq!(
        (*close_rx.borrow()).clone(),
        Some(hub::OutboundClose {
            code: close_code::REVOKED,
            reason: "revoked".to_owned(),
            explicit: true,
        }),
        "l'explicite remplace le 4408 déjà publié"
    );
}

/// B-01 (P3-1) : dès que l'explicite est annoncé, un débordement survenu
/// pendant le `stop` ne publie aucun `4408` ; le close explicite part ensuite.
#[test]
fn explicit_close_announcement_suppresses_slow_close_during_stop() {
    let hub = Hub::new();
    let guild = guild_id();
    let client = OverlayClientId::new_v4();
    let (sender, _receiver) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    let (connection_id, close_rx) = hub
        .register(
            guild,
            client,
            client.to_canonical(),
            "board".to_owned(),
            lc_protocol::SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect("connexion enregistrée");
    for _ in 0..OUTBOUND_QUEUE_CAPACITY {
        assert!(hub.send(connection_id, hub::OutFrame::Text("trame".to_owned())));
    }
    assert!(hub.prepare_explicit_close(connection_id));

    // 257e trame (file 256/256) : c'est le débordement que produirait le
    // `stop` diffusé.
    assert!(!hub.send(connection_id, hub::OutFrame::Text("stop".to_owned())));
    assert_eq!(
        (*close_rx.borrow()).clone(),
        None,
        "aucun 4408 ne doit être publié pendant la fenêtre stop"
    );

    assert!(hub.close_client_with_reason(&client.as_uuid(), close_code::REVOKED, "revoked"));
    assert_eq!(
        (*close_rx.borrow()).clone(),
        Some(hub::OutboundClose {
            code: close_code::REVOKED,
            reason: "revoked".to_owned(),
            explicit: true,
        })
    );
}

/// B-01 (P3-3) : la première fermeture explicite garde son code.
fn first_explicit_close_wins(first: u16, first_reason: &str, second: u16, second_reason: &str) {
    let hub = Hub::new();
    let guild = guild_id();
    let client = OverlayClientId::new_v4();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    let (connection_id, _close_rx) = hub
        .register(
            guild,
            client,
            client.to_canonical(),
            "board".to_owned(),
            lc_protocol::SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect("connexion enregistrée");

    assert!(hub.send(
        connection_id,
        hub::OutFrame::Close(first, first_reason.to_owned())
    ));
    assert!(hub.send(
        connection_id,
        hub::OutFrame::Close(second, second_reason.to_owned())
    ));
    match receiver
        .try_recv()
        .expect("un close explicite dans la file")
    {
        hub::OutFrame::Close(code, reason) => {
            assert_eq!(code, first);
            assert_eq!(reason, first_reason);
        }
        hub::OutFrame::Text(text) => panic!("trame inattendue : {text}"),
    }
    assert!(
        receiver.try_recv().is_err(),
        "le second close explicite ne doit pas être déposé"
    );
}

/// B-01 (P3-3) : `4402 revoked` puis `4409 rate_limited` → `4402` conservé.
#[test]
fn first_explicit_close_wins_over_line_revocation_then_rate_limit() {
    first_explicit_close_wins(
        close_code::REVOKED,
        "revoked",
        close_code::RATE_LIMITED,
        "rate_limited",
    );
}

/// B-01 (P3-3) : ordre inverse → `4409` conservé.
#[test]
fn first_explicit_close_wins_over_rate_limit_then_revocation() {
    first_explicit_close_wins(
        close_code::RATE_LIMITED,
        "rate_limited",
        close_code::REVOKED,
        "revoked",
    );
}

/// B-01 bout-en-bout : une socket qui ne draine plus sa file est fermée
/// `4408 slow_client` ; l'autre client continue de recevoir et la lecture
/// n'est pas arrêtée pour tout le monde.
#[tokio::test]
async fn slow_client_is_closed_with_4408_and_healthy_client_keeps_receiving() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let slow_client =
        seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    seed_overlay_client(&server.db, &guild, TOKEN_B, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset_id,
        120,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;

    let mut slow = connect(server.addr).await;
    handshake(&mut slow, TOKEN).await;
    let mut healthy = connect(server.addr).await;
    handshake(&mut healthy, TOKEN_B).await;

    // 300 > 256 : le runtime de `#[tokio::test]` est mono-thread, donc cette
    // boucle synchrone ne laisse aucune tâche session vider la file. Le client
    // sain n'est pas ciblé : seule la file du client lent doit déborder.
    for _ in 0..300 {
        let _ = server.hub.send_to_client(
            &slow_client.as_uuid(),
            ServerMessage::RightsChanged(RightsChangedPayload {}),
        );
    }

    expect_close_with_reason(&mut slow, close_code::FRAME_TOO_LARGE, SLOW_CLIENT_REASON).await;

    // La session ferme puis se désenregistre ; on attend le nettoyage d'état.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while server.hub.is_connected(&slow_client.as_uuid()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "la connexion lente doit être désenregistrée"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Un broadcast de room continue d'être servi : seule la socket saine reste.
    assert_eq!(
        server.hub.broadcast_message(
            &guild,
            ServerMessage::RightsChanged(RightsChangedPayload {})
        ),
        1,
        "seul le client sain doit encore recevoir"
    );

    let mut saw_rights = false;
    let mut saw_stop = false;
    for _ in 0..20 {
        let value = recv_value(&mut healthy).await;
        match value.get("type").and_then(Value::as_str) {
            Some("rights.changed") => {
                saw_rights = true;
                break;
            }
            Some("stop") => saw_stop = true,
            _ => {}
        }
    }
    assert!(
        saw_rights,
        "le client sain doit continuer à recevoir les broadcasts de la room"
    );
    assert!(
        !saw_stop,
        "fermer un client lent ne doit pas diffuser de stop global"
    );
    assert_eq!(
        job_status(&server.db, job_id).await,
        JobStatus::Playing,
        "le job en cours ne doit pas être libéré par la fermeture d'un client lent"
    );
}

// ---------------------------------------------------------------------------
// COR-07 : jobs texte-seul, révocation et purge
// ---------------------------------------------------------------------------

/// Construit un job sans média (texte/tweet-card uniquement).
fn text_only_job(guild_id: &GuildId, status: JobStatus) -> PlaybackJob {
    PlaybackJob {
        id: PlaybackJobId::new_v4(),
        guild_id: guild_id.clone(),
        media_asset_id: None,
        text: Some("texte sans média".to_owned()),
        show_text: true,
        author_name: Some("Auteur".to_owned()),
        author_image: None,
        duration_sec: 5,
        source: JobSource::Board,
        status,
        resume_offset_sec: 0,
        start_offset_cs: None,
        duration_cs: None,
        last_playback_state_at: None,
        submission_date: now(),
        execution_date: now(),
        scheduled_at: now(),
        started_at: if status == JobStatus::Playing {
            // Horloge réelle : un `started_at` figé dans le passé (TS) serait
            // libéré par le watchdog « stale » du moteur au bootstrap.
            Some(UtcDateTime::now())
        } else {
            None
        },
        finished_at: None,
    }
}

#[tokio::test]
async fn text_only_job_is_played_and_marked_playing() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    let _welcome = handshake(&mut socket, TOKEN).await;

    let job = text_only_job(&guild, JobStatus::Pending);
    let job_id = job.id;
    let engine = server.hub.engine().expect("moteur initialisé au hello");
    engine
        .enqueue(&job)
        .await
        .expect("enqueue du job texte-seul");

    let play = recv_until_type(&mut socket, "play").await;
    assert_eq!(play["payload"]["jobId"], job_id.to_canonical());
    assert!(
        play["payload"]["media"].is_null(),
        "un job texte-seul doit être émis sans média : {play}"
    );
    assert_eq!(play["payload"]["text"]["value"], "texte sans média");

    let mut status = None;
    for _ in 0..40 {
        status = server
            .db
            .playback_jobs()
            .get(job_id)
            .await
            .expect("lecture du job")
            .map(|job| job.status);
        if status == Some(JobStatus::Playing) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(status, Some(JobStatus::Playing));
}

#[tokio::test]
async fn welcome_exposes_text_only_current_job() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let job = text_only_job(&guild, JobStatus::Playing);
    server
        .db
        .playback_jobs()
        .create(&job)
        .await
        .expect("job en cours");

    let mut socket = connect(server.addr).await;
    let welcome = handshake(&mut socket, TOKEN).await;
    let current = &welcome["payload"]["currentJob"];
    assert!(current.is_object(), "currentJob attendu : {welcome}");
    assert_eq!(current["jobId"], job.id.to_canonical());
    assert!(current["media"].is_null());
    assert!(current["remainingMs"].as_u64().is_some());
}

/// Clock frozen at [`now`] that runs a one-shot hook on its next reading.
///
/// `current_job` reads the clock before the database, so the hook lands exactly
/// between the two engine reads of a `welcome`.
#[derive(Default)]
struct HookClock {
    hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl HookClock {
    /// Runs `future` to its end on the next reading of the clock.
    fn arm(&self, future: impl Future<Output = ()> + Send + 'static) {
        let handle = tokio::runtime::Handle::current();
        *self.hook.lock().expect("hook") = Some(Box::new(move || {
            tokio::task::block_in_place(|| handle.block_on(future));
        }));
    }

    fn armed(&self) -> bool {
        self.hook.lock().expect("hook").is_some()
    }
}

impl lc_domain::Clock for HookClock {
    fn now(&self) -> UtcDateTime {
        // The lock is released before the hook runs: it reads the clock too.
        let hook = self.hook.lock().expect("hook").take();
        if let Some(hook) = hook {
            hook();
        }
        now()
    }
}

/// Sink of a room with one overlay.
struct OneOverlay;

impl PlaybackSink for OneOverlay {
    async fn on_play(&self, _: &GuildId, _: lc_protocol::PlayPayload) -> usize {
        1
    }

    async fn on_stop(&self, _: &GuildId, _: lc_protocol::StopPayload) {}

    async fn on_pause(&self, _: &GuildId, _: lc_protocol::PausePayload) {}
}

type HookEngine = PlaybackEngine<OneOverlay, HookClock>;

/// Remaining time of the shared pause in the `welcome` tests.
const PAUSED_REMAINING_MS: u64 = 1_234;

/// Guild playing a 5 s job on an engine whose clock can be hooked.
struct WelcomeScenario {
    engine: Arc<HookEngine>,
    db: Db,
    guild: GuildId,
    job_id: PlaybackJobId,
    _dir: TempDir,
}

impl WelcomeScenario {
    async fn start() -> Self {
        let dir = tempfile::tempdir().expect("répertoire temporaire");
        let path = dir.path().join("livechat-test.sqlite3");
        let db = Db::open(path.as_path(), &lc_db::DbConfig::default())
            .await
            .expect("base de test");
        let guild = seed_guild(&db).await;
        let engine = Arc::new(HookEngine::new(
            db.clone(),
            PlaybackConfig::default(),
            OneOverlay,
            HookClock::default(),
        ));
        let scenario = Self {
            job_id: PlaybackJobId::new_v4(),
            engine,
            db,
            guild,
            _dir: dir,
        };
        let job_id = scenario.enqueue().await;
        Self { job_id, ..scenario }
    }

    async fn enqueue(&self) -> PlaybackJobId {
        let job = text_only_job(&self.guild, JobStatus::Pending);
        self.engine.enqueue(&job).await.expect("enqueue");
        job.id
    }

    async fn pause(&self) {
        self.engine
            .pause(&self.guild, Some(PAUSED_REMAINING_MS), |_| {})
            .await
            .expect("pause")
            .paused()
            .expect("guild paused");
    }

    /// Ends the job on screen between the two reads of the next `welcome`.
    fn end_job_during_welcome(&self) {
        let engine = Arc::clone(&self.engine);
        let event = PlaybackEndedEvent::new(
            self.guild.clone(),
            self.job_id,
            lc_protocol::PlaybackEndedReason::Completed,
        );
        self.engine.clock().arm(async move {
            let outcome = engine.handle_playback_ended(event).await.expect("ended");
            assert!(outcome.released);
        });
    }

    async fn welcome(&self) -> (Option<lc_protocol::CurrentJobPayload>, bool) {
        let welcome = super::session::welcome_playback(&*self.engine, &self.guild).await;
        assert!(!self.engine.clock().armed(), "the hook must have run");
        welcome
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn welcome_does_not_freeze_the_job_started_after_the_paused_one() {
    let scenario = WelcomeScenario::start().await;
    let next_id = scenario.enqueue().await;
    scenario.pause().await;
    scenario.end_job_during_welcome();

    let (current, paused) = scenario.welcome().await;

    // The server has no pause left: no resume will ever be sent.
    assert!(scenario
        .engine
        .paused_state(&scenario.guild)
        .await
        .is_none());
    let current = current.expect("next job on screen");
    assert_eq!(current.play.job_id, next_id.to_canonical());
    assert!(
        !paused,
        "the pause of the ended job leaked into the welcome"
    );
    assert_eq!(current.remaining_ms, 5_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn welcome_is_not_paused_once_the_paused_job_ended() {
    let scenario = WelcomeScenario::start().await;
    scenario.pause().await;
    scenario.end_job_during_welcome();

    let (current, paused) = scenario.welcome().await;

    assert!(current.is_none());
    assert!(!paused, "a guild playing nothing cannot be paused");
}

#[tokio::test(flavor = "multi_thread")]
async fn welcome_freezes_the_paused_job() {
    let scenario = WelcomeScenario::start().await;
    scenario.enqueue().await;
    let (current, paused) = scenario.welcome().await;
    assert!(!paused);
    assert_eq!(current.expect("job").remaining_ms, 5_000);

    scenario.pause().await;
    let (current, paused) = scenario.welcome().await;
    let current = current.expect("paused job on screen");
    assert!(paused);
    assert_eq!(current.play.job_id, scenario.job_id.to_canonical());
    assert_eq!(current.remaining_ms, PAUSED_REMAINING_MS);
}

/// Without the current job, nothing says that the pause is stale: it is kept.
#[tokio::test(flavor = "multi_thread")]
async fn welcome_keeps_the_pause_when_the_current_job_cannot_be_read() {
    for pause in [true, false] {
        let scenario = WelcomeScenario::start().await;
        if pause {
            scenario.pause().await;
        }
        scenario.db.pool().close().await;

        let (current, paused) = scenario.welcome().await;

        assert!(current.is_none());
        assert_eq!(paused, pause);
    }
}

#[tokio::test]
async fn revocation_emits_stop_revoked_before_close_4402() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client_a = seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let _client_b =
        seed_overlay_client(&server.db, &guild, TOKEN_B, OverlaySessionMode::Normal).await;
    let asset = seed_media_asset(&server.db, 20).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset,
        20,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket_a = connect(server.addr).await;
    let _welcome = handshake(&mut socket_a, TOKEN).await;
    let mut socket_b = connect(server.addr).await;
    let _welcome = handshake(&mut socket_b, TOKEN_B).await;

    let closed = server
        .hub
        .close_client(&client_a.as_uuid(), close_code::REVOKED);
    assert!(closed, "le client révoqué doit avoir des sockets ouverts");

    let stop_a = recv_until_type(&mut socket_a, "stop").await;
    assert_eq!(stop_a["payload"]["reason"], "revoked");
    assert!(stop_a["payload"]["jobId"].is_null());
    expect_close(&mut socket_a, close_code::REVOKED).await;

    let stop_b = recv_until_type(&mut socket_b, "stop").await;
    assert_eq!(stop_b["payload"]["reason"], "revoked");
    assert!(stop_b["payload"]["jobId"].is_null());

    let mut status = None;
    for _ in 0..60 {
        status = server
            .db
            .playback_jobs()
            .get(job_id)
            .await
            .expect("lecture du job")
            .map(|job| job.status);
        if status == Some(JobStatus::Done) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(status, Some(JobStatus::Done));
}

#[tokio::test]
async fn close_client_with_reason_transmits_explicit_reasons() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    let client_a = seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let client_b =
        seed_overlay_client(&server.db, &guild, TOKEN_B, OverlaySessionMode::Normal).await;
    let mut socket_a = connect(server.addr).await;
    handshake(&mut socket_a, TOKEN).await;
    let mut socket_b = connect(server.addr).await;
    handshake(&mut socket_b, TOKEN_B).await;

    assert!(
        server.hub.close_client_with_reason(
            &client_a.as_uuid(),
            close_code::REVOKED,
            close_reason::MEMBER_REMOVED,
        ),
        "le client exclu doit avoir une socket ouverte"
    );
    // A revocation still broadcasts the stop before the close, regardless of
    // the explicit close reason.
    let stop = recv_until_type(&mut socket_a, "stop").await;
    assert_eq!(stop["payload"]["reason"], "revoked");
    expect_close_with_reason(
        &mut socket_a,
        close_code::REVOKED,
        close_reason::MEMBER_REMOVED,
    )
    .await;

    assert!(
        server.hub.close_client_with_reason(
            &client_b.as_uuid(),
            close_code::GUILD_DELETED,
            close_reason::GUILD_DELETED,
        ),
        "le client de la guilde supprimée doit avoir une socket ouverte"
    );
    expect_close_with_reason(
        &mut socket_b,
        close_code::GUILD_DELETED,
        close_reason::GUILD_DELETED,
    )
    .await;
}

#[tokio::test]
async fn purge_stop_has_a_dedicated_reason() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset = seed_media_asset(&server.db, 20).await;
    let job_id = seed_job(
        &server.db,
        &guild,
        asset,
        20,
        JobStatus::Playing,
        Some(UtcDateTime::now()),
    )
    .await;
    let mut socket = connect(server.addr).await;
    let _welcome = handshake(&mut socket, TOKEN).await;

    let stopped = server.hub.broadcast_purge(&guild).await;
    assert_eq!(stopped, 1, "un job PLAYING doit être arrêté par la purge");
    let stop = recv_until_type(&mut socket, "stop").await;
    assert_eq!(stop["payload"]["reason"], "purge");
    assert!(stop["payload"]["jobId"].is_null());

    let mut status = None;
    for _ in 0..40 {
        status = server
            .db
            .playback_jobs()
            .get(job_id)
            .await
            .expect("lecture du job")
            .map(|job| job.status);
        if status == Some(JobStatus::Done) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(status, Some(JobStatus::Done));
}

// ---------------------------------------------------------------------------
// P2 — AUD-COR-12 : robustesse des trames et erreurs non fatales
// ---------------------------------------------------------------------------

/// Une trame de 300 Kio (au-delà des 64 Kio applicatifs, sous la borne de
/// transport de 1 Mio) doit recevoir un close `4408`, pas un `1006` transport.
#[tokio::test]
async fn oversized_frame_is_closed_with_4408_instead_of_1006() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    let _welcome = handshake(&mut socket, TOKEN).await;

    socket
        .send(Message::Text("x".repeat(300 * 1024).into()))
        .await
        .expect("envoi d'une trame surdimensionnée");
    expect_close_with_reason(
        &mut socket,
        close_code::FRAME_TOO_LARGE,
        close_reason::FRAME_TOO_LARGE,
    )
    .await;
}

/// Borne de transport de l'upgrade, épinglée : 1 Mio (protocole §4).
const TRANSPORT_LIMIT_BYTES: usize = 1024 * 1024;

/// `peers.request` d'exactement `bytes` octets, son `id` tout à la fin.
///
/// Le remplissage sépare l'enveloppe de son `id` : une trame coupée n'est plus
/// du JSON valide, et l'`ack` ne peut citer l'`id` que si le dernier octet est
/// arrivé.
fn padded_peers_request(bytes: usize, id: &str) -> String {
    let head = format!(r#"{{"v":2,"type":"peers.request","ts":{TS},"payload":{{}},"#);
    let tail = format!(r#""id":"{id}"}}"#);
    let padding = bytes
        .checked_sub(head.len() + tail.len())
        .expect("taille trop petite pour une enveloppe");
    format!("{head}{}{tail}", " ".repeat(padding))
}

/// Le tampon de lecture d'une connexion est petit : une trame qui le dépasse,
/// jusqu'à la borne applicative de 64 Kio incluse, arrive quand même entière.
#[tokio::test]
async fn a_message_larger_than_the_read_buffer_is_received_whole() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;

    for bytes in [16 * 1024 + 1, 40_000, lc_protocol::MAX_FRAME_BYTES] {
        // Une connexion par taille : `peers.request` est limité à 1 par 2 s.
        let mut socket = connect(server.addr).await;
        handshake(&mut socket, TOKEN).await;
        let id = format!("cli-peers-{bytes}");
        let request = padded_peers_request(bytes, &id);
        assert_eq!(request.len(), bytes);
        socket
            .send(Message::Text(request.into()))
            .await
            .expect("envoi de la trame");
        let ack = recv_until_type(&mut socket, "ack").await;
        assert_eq!(ack["payload"]["ref"], id, "trame de {bytes} octets");
        // La connexion lit encore : la suite du flux n'est pas décalée.
        send_value(
            &mut socket,
            &json!({ "v": 2, "type": "heartbeat", "id": "", "ts": TS, "payload": {
                "clientId": "test", "guildId": GUILD_ID, "appVersion": APP_VERSION,
            } }),
        )
        .await;
        expect_close(&mut socket, close_code::PROTOCOL_ERROR).await;
    }
}

/// Juste sous la borne de transport et exactement dessus, la trame est lue
/// entière : c'est la session qui la refuse, avec son code `4408`.
#[tokio::test]
async fn a_message_up_to_the_transport_limit_is_closed_with_4408() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;

    for bytes in [TRANSPORT_LIMIT_BYTES - 1, TRANSPORT_LIMIT_BYTES] {
        let mut socket = connect(server.addr).await;
        handshake(&mut socket, TOKEN).await;
        socket
            .send(Message::Text("x".repeat(bytes).into()))
            .await
            .expect("envoi de la trame géante");
        expect_close_with_reason(
            &mut socket,
            close_code::FRAME_TOO_LARGE,
            close_reason::FRAME_TOO_LARGE,
        )
        .await;
    }
}

/// Un octet au-dessus de la borne, le transport refuse la trame sans la lire :
/// la connexion tombe sans aucun code applicatif.
#[tokio::test]
async fn a_message_over_the_transport_limit_is_refused_by_the_transport() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;
    assert_eq!(server.hub.connected_count(), 1);

    // Le serveur coupe pendant l'envoi : l'écriture peut échouer.
    drop(
        socket
            .send(Message::Text("x".repeat(TRANSPORT_LIMIT_BYTES + 1).into()))
            .await,
    );
    let end = timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("la connexion doit tomber");
    assert!(
        matches!(end, None | Some(Err(_))),
        "fin de connexion inattendue : {end:?}"
    );
    timeout(Duration::from_secs(5), async {
        while server.hub.connected_count() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("la session doit se terminer");
}

/// Un `id` vide est une violation de protocole (`1002`), avant tout traitement.
#[tokio::test]
async fn empty_request_id_is_closed_with_1002() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    let _welcome = handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "heartbeat",
            "",
            json!({
                "clientId": "test",
                "guildId": GUILD_ID,
                "appVersion": APP_VERSION,
            }),
        ),
    )
    .await;
    expect_close_with_reason(
        &mut socket,
        close_code::PROTOCOL_ERROR,
        close_reason::PROTOCOL_ERROR,
    )
    .await;
}

/// Un `id` de plus de 64 caractères est refusé de la même manière.
#[tokio::test]
async fn oversized_request_id_is_closed_with_1002() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let mut socket = connect(server.addr).await;
    let _welcome = handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "heartbeat",
            &"a".repeat(65),
            json!({
                "clientId": "test",
                "guildId": GUILD_ID,
                "appVersion": APP_VERSION,
            }),
        ),
    )
    .await;
    expect_close_with_reason(
        &mut socket,
        close_code::PROTOCOL_ERROR,
        close_reason::PROTOCOL_ERROR,
    )
    .await;
}

/// Un échec de dispatch non fatal (ici : URL média non signable) émet une trame
/// `error` et laisse la connexion ouverte.
#[tokio::test]
async fn dispatch_failure_emits_non_fatal_error_frame() {
    let server = start_server_without_media_secret().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 12).await;
    let mut socket = connect(server.addr).await;
    let _welcome = handshake(&mut socket, TOKEN).await;

    let now = now();
    let job = PlaybackJob {
        id: PlaybackJobId::new_v4(),
        guild_id: guild.clone(),
        media_asset_id: Some(asset_id),
        text: Some("média de test".to_owned()),
        show_text: true,
        author_name: Some("Auteur".to_owned()),
        author_image: None,
        duration_sec: 12,
        source: JobSource::Board,
        status: JobStatus::Pending,
        resume_offset_sec: 0,
        start_offset_cs: None,
        duration_cs: None,
        last_playback_state_at: None,
        submission_date: now,
        execution_date: now,
        scheduled_at: now,
        started_at: None,
        finished_at: None,
    };
    let engine = server.hub.engine().expect("moteur initialisé au hello");
    engine.enqueue(&job).await.expect("enqueue du job");

    let error = recv_until_type(&mut socket, "error").await;
    assert_eq!(error["payload"]["code"], "dispatch_failed");
    assert_eq!(error["payload"]["jobId"], job.id.to_canonical());

    // La connexion survit à l'erreur : une requête suivante est servie.
    send_value(
        &mut socket,
        &envelope("peers.request", "cli-peers-after-error", json!({})),
    )
    .await;
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ref"], "cli-peers-after-error");
    assert_eq!(ack["payload"]["ok"], true);
}

/// Turns a seeded video asset into an image (no media duration).
async fn make_image(db: &Db, asset_id: MediaAssetId) {
    sqlx::query("UPDATE media_assets SET kind = 'IMAGE', mime = 'image/png', duration_sec = NULL WHERE id = ?")
        .bind(asset_id.to_canonical())
        .execute(db.pool())
        .await
        .expect("image de test");
}

/// Turns an image asset into a tweet card carrying `chars` characters of text.
async fn make_tweet_card(db: &Db, asset_id: MediaAssetId, chars: usize) {
    make_image(db, asset_id).await;
    sqlx::query("UPDATE media_assets SET source_url = ?, source_title = ? WHERE id = ?")
        .bind("https://x.com/jeanne/status/1234567890")
        .bind("a".repeat(chars))
        .bind(asset_id.to_canonical())
        .execute(db.pool())
        .await
        .expect("carte tweet de test");
}

/// Triggers a board item and returns the `play` payload sent.
async fn played_payload(server_addr: SocketAddr, item_id: MediaBoardItemId) -> Value {
    let mut socket = connect(server_addr).await;
    handshake(&mut socket, TOKEN).await;
    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-duration",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let play = recv_until_type(&mut socket, "play").await;
    play["payload"].clone()
}

/// Triggers a board item and returns the `durationSec` of the `play` sent.
async fn played_duration(server_addr: SocketAddr, item_id: MediaBoardItemId) -> Value {
    played_payload(server_addr, item_id).await["durationSec"].clone()
}

async fn set_guild_times(db: &Db, default_media_time: Option<i64>, max_media_time: Option<i64>) {
    db.guilds()
        .upsert(&Guild {
            id: guild_id(),
            name: Some("Guilde de test".to_owned()),
            busy_until: None,
            default_media_time,
            max_media_time,
            display_media_full: false,
        })
        .await
        .expect("réglages de guilde");
}

#[tokio::test]
async fn board_video_trigger_carries_the_exact_centisecond_duration() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    // Média probé à 6,4 s : la colonne historique reste l'arrondi supérieur
    // (7 s) et la planification utilise les centièmes exacts.
    let asset_id = seed_media_asset(&server.db, 7).await;
    sqlx::query("UPDATE media_assets SET duration_cs = 640 WHERE id = ?")
        .bind(asset_id.to_canonical())
        .execute(server.db.pool())
        .await
        .expect("durée exacte du média");
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;

    let play = played_payload(server.addr, item_id).await;
    assert_eq!(play["durationCs"], json!(640));
    assert_eq!(play["durationSec"], json!(7));

    let job_id = PlaybackJobId::parse(play["jobId"].as_str().expect("jobId du play"))
        .expect("identifiant du job");
    let stored = server
        .db
        .playback_jobs()
        .get(job_id)
        .await
        .expect("job relu")
        .expect("job persisté");
    assert_eq!(stored.duration_cs, Some(640));
    assert_eq!(stored.duration_sec, 7);
}

#[tokio::test]
async fn board_trigger_without_media_duration_creates_a_pending_job() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    // La guilde est occupée : le second job reste PENDING et conserve la durée
    // calculée à la création (aucun dispatch ne la remplace).
    let busy_asset = seed_media_asset(&server.db, 120).await;
    let busy_item = seed_ready_board_item(&server.db, &guild, busy_asset).await;
    // Média legacy sans aucune durée : `duration_cs = 0` violerait le CHECK de
    // la migration 0027 ; le job doit stocker NULL et laisser le dispatch
    // appliquer le repli (durée par défaut de la guilde).
    let unknown_asset = seed_media_asset(&server.db, 120).await;
    sqlx::query("UPDATE media_assets SET duration_sec = NULL, duration_cs = NULL WHERE id = ?")
        .bind(unknown_asset.to_canonical())
        .execute(server.db.pool())
        .await
        .expect("média sans durée");
    let unknown_item = seed_ready_board_item(&server.db, &guild, unknown_asset).await;

    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;
    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-busy",
            json!({ "itemId": busy_item.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let first = recv_until_type(&mut socket, "ack").await;
    assert_eq!(first["payload"]["outcome"], "playing", "{first}");

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-without-duration",
            json!({ "itemId": unknown_item.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;
    let second = recv_until_type(&mut socket, "ack").await;
    assert_eq!(second["payload"]["ok"], true, "{second}");
    assert_eq!(second["payload"]["outcome"], "queued", "{second}");
    let job_id = PlaybackJobId::parse(
        second["payload"]["jobId"]
            .as_str()
            .expect("jobId du job en file"),
    )
    .expect("identifiant du job");
    let stored = server
        .db
        .playback_jobs()
        .get(job_id)
        .await
        .expect("job relu")
        .expect("job persisté");
    assert_eq!(stored.duration_cs, None, "aucune durée exacte connue");
    assert_eq!(stored.duration_sec, 0, "aucune durée legacy connue");
    assert_eq!(stored.status, JobStatus::Pending);
}

/// Le welcome réannonce la durée exacte du job courant (390 cs, pas l'arrondi
/// 400 cs) et son offset exact en centièmes.
#[tokio::test]
async fn welcome_current_job_carries_the_exact_centisecond_duration() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 7).await;
    sqlx::query("UPDATE media_assets SET duration_cs = 640 WHERE id = ?")
        .bind(asset_id.to_canonical())
        .execute(server.db.pool())
        .await
        .expect("durée exacte du média");
    // Job déjà dispatché : 6,4 s de média moins 2,5 s d'offset = 3,9 s jouées.
    // `started_at` suit l'horloge réelle du moteur : un départ antidaté serait
    // libéré par le watchdog avant le welcome. `clock_start` est pris juste
    // après pour mesurer le temps réel consommé par la connexion et le
    // handshake, au lieu de supposer qu'ils tiennent dans un budget fixe.
    let started_at = time::UtcDateTime::now();
    let clock_start = std::time::Instant::now();
    let job = PlaybackJob {
        id: PlaybackJobId::new_v4(),
        guild_id: guild.clone(),
        media_asset_id: Some(asset_id),
        text: Some("média de test".to_owned()),
        show_text: true,
        author_name: None,
        author_image: None,
        duration_sec: 4,
        source: JobSource::Board,
        status: JobStatus::Playing,
        resume_offset_sec: 2,
        start_offset_cs: Some(250),
        duration_cs: Some(390),
        last_playback_state_at: None,
        submission_date: started_at,
        execution_date: started_at,
        scheduled_at: started_at,
        started_at: Some(started_at),
        finished_at: None,
    };
    let job_id = job.id;
    server
        .db
        .playback_jobs()
        .create(&job)
        .await
        .expect("job joué persisté");

    let mut socket = connect(server.addr).await;
    let welcome = handshake(&mut socket, TOKEN).await;
    // Temps réellement écoulé entre le seed et la réception du welcome : la
    // borne basse du temps restant s'appuie dessus, sans supposer que le
    // handshake tient dans les 400 ms qui séparaient 3 500 de 3 900.
    let elapsed_ms = clock_start.elapsed().as_millis();
    let current = &welcome["payload"]["currentJob"];
    // `CurrentJobPayload` aplatit le payload `play` : les champs `durationCs`
    // et `media` sont directement sous `currentJob`.
    assert_eq!(current["jobId"], json!(job_id.to_canonical()));
    assert_eq!(current["durationCs"], json!(390));
    assert_eq!(current["durationSec"], json!(4));
    assert_eq!(current["media"]["startOffsetCs"], json!(250));
    assert_eq!(current["media"]["startOffsetSec"], json!(2));
    let remaining = current["remainingMs"]
        .as_u64()
        .expect("remainingMs du welcome");
    // Le serveur ne peut annoncer plus que les 390 cs exacts (3 900 ms) : c'est
    // ce qui distingue la durée exacte de l'arrondi 400 cs / 4 s.
    assert!(
        remaining <= 3_900,
        "le welcome annonce plus que les 390 cs exacts : {remaining} ms"
    );
    // Et il n'a pu consommer que le temps réellement écoulé depuis le seed,
    // mesuré ci-dessus, plus 50 ms d'arrondi entre les horloges.
    assert!(
        u128::from(remaining) + elapsed_ms + 50 >= 3_900,
        "le watchdog a consommé plus que le temps mesuré ({elapsed_ms} ms) : {remaining} ms"
    );
}

#[tokio::test]
async fn board_image_trigger_uses_item_duration() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    make_image(&server.db, asset_id).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    server
        .db
        .media_board()
        .set_display_duration(item_id, Some(8))
        .await
        .expect("durée");
    assert_eq!(played_duration(server.addr, item_id).await, json!(8));
}

#[tokio::test]
async fn board_image_trigger_falls_back_to_guild_default() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    set_guild_times(&server.db, Some(12), None).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    make_image(&server.db, asset_id).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    assert_eq!(played_duration(server.addr, item_id).await, json!(12));
}

#[tokio::test]
async fn board_tweet_image_trigger_scales_with_its_text() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    make_tweet_card(&server.db, asset_id, 120).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    assert_eq!(played_duration(server.addr, item_id).await, json!(15));
}

#[tokio::test]
async fn board_image_trigger_without_guild_default_uses_runtime_default() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    make_image(&server.db, asset_id).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    let expected = server.state.runtime().default_duration();
    assert_eq!(played_duration(server.addr, item_id).await, json!(expected));
}

#[tokio::test]
async fn board_image_trigger_is_capped_by_max_media_time() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    set_guild_times(&server.db, None, Some(10)).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    make_image(&server.db, asset_id).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    server
        .db
        .media_board()
        .set_display_duration(item_id, Some(30))
        .await
        .expect("durée");
    assert_eq!(played_duration(server.addr, item_id).await, json!(10));
}

#[tokio::test]
async fn board_video_trigger_ignores_stored_duration() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 20).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    // A stored duration left over from an image the item used to show.
    sqlx::query("UPDATE media_board_items SET display_duration_sec = 8 WHERE id = ?")
        .bind(item_id.to_canonical())
        .execute(server.db.pool())
        .await
        .expect("durée restante");
    assert_eq!(played_duration(server.addr, item_id).await, json!(20));
}

#[tokio::test]
async fn board_video_trigger_starts_at_its_offset() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 20).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    server
        .db
        .media_board()
        .set_start_offset(item_id, Some(550))
        .await
        .expect("offset");
    let play = played_payload(server.addr, item_id).await;
    assert_eq!(play["durationSec"], 15);
    assert_eq!(play["media"]["startOffsetSec"], 5);
    assert_eq!(play["media"]["startOffsetCs"], 550);
    assert!(play["media"]["url"]
        .as_str()
        .expect("url")
        .contains("&startOffsetSec=5.5#t=5.5"));
}

#[tokio::test]
async fn board_image_trigger_ignores_a_stale_offset() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    make_image(&server.db, asset_id).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    // Left over from the video the item used to show: a picture has no offset.
    sqlx::query("UPDATE media_board_items SET start_offset_cs = 500 WHERE id = ?")
        .bind(item_id.to_canonical())
        .execute(server.db.pool())
        .await
        .expect("offset restant");
    let play = played_payload(server.addr, item_id).await;
    assert_eq!(play["media"]["startOffsetSec"], Value::Null);
    assert!(!play["media"]["url"]
        .as_str()
        .expect("url")
        .contains("startOffsetSec"));
}

#[tokio::test]
async fn board_image_play_carries_its_display_scale() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    make_image(&server.db, asset_id).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    server
        .db
        .media_board()
        .set_display_scale(item_id, Some(250))
        .await
        .expect("échelle");
    let play = played_payload(server.addr, item_id).await;
    assert_eq!(play["media"]["displayScalePercent"], 250);
}

#[tokio::test]
async fn board_image_without_scale_omits_the_field() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_media_asset(&server.db, 120).await;
    make_image(&server.db, asset_id).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    let play = played_payload(server.addr, item_id).await;
    assert!(play["media"].get("displayScalePercent").is_none());
}

/// Pins the frozen `hello` version gate against `MIN_OVERLAY_VERSION` 3.0.0.
///
/// Frozen rule: pre-release suffixes and build metadata are ignored
/// (`3.0.0-beta.1` reads as `3.0.0`), versions compare as numeric
/// `(major, minor, patch)` triplets (so `10.0.0` is above `3.0.0`, unlike a
/// string comparison), and any `appVersion` that does not read as three
/// numeric dotted parts (`3`, `garbage`) is rejected as outdated.
#[tokio::test]
async fn hello_version_matrix_against_min_3_0_0() {
    let server = start_server().await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;

    for case in ["2.9.9", "3", "garbage", "3.0", "3.0.0.0"] {
        let mut socket = connect(server.addr).await;
        send_hello(&mut socket, TOKEN, case).await;
        expect_close(&mut socket, close_code::OUTDATED_PROTOCOL).await;
    }

    for case in ["3.0.0", "3.0.0-beta.1", "3.0.0+build.1", "3.8.0", "10.0.0"] {
        let mut socket = connect(server.addr).await;
        send_hello(&mut socket, TOKEN, case).await;
        let first = recv_value(&mut socket).await;
        assert_eq!(
            first.get("type").and_then(Value::as_str),
            Some("welcome"),
            "case {case}"
        );
    }
}

/// A live is read from its relay: the URL names the job, is signed in the
/// `live:` namespace and lasts as long as the live may play; no offset.
#[test]
fn signed_play_points_a_live_at_its_relay() {
    let config = Config::from_pairs(vec![
        ("API_URL".to_owned(), "http://127.0.0.1:3000".to_owned()),
        ("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()),
    ])
    .expect("configuration de test");
    let job_id = "0b1c2d3e-4f50-4a61-8b72-c3d4e5f60718";
    let payload = lc_protocol::PlayPayload {
        job_id: job_id.to_owned(),
        media: Some(lc_protocol::MediaPayload {
            asset_id: "live-1".to_owned(),
            url: String::new(),
            mime: "video/mp4".to_owned(),
            kind: ProtocolMediaKind::Live,
            duration_sec: None,
            is_vertical: false,
            crop: None,
            start_offset_sec: Some(12),
            start_offset_cs: Some(1_200),
            progressive_start_cs: None,
            artwork_asset_id: Some("art-1".to_owned()),
            artwork_url: Some("https://stale.example/art".to_owned()),
            display_scale_percent: None,
        }),
        duration_sec: 43_200,
        duration_cs: Some(4_320_000),
        ..Default::default()
    };
    let now_sec = 1_700_000_000;
    let signed =
        hub::signed_play_payload(&payload, "client-1", &config, now_sec).expect("payload signé");
    let media = signed.media.expect("média signé");
    let exp = now_sec + 43_200 + crate::media_url::MEDIA_URL_EXPIRY_MARGIN_SEC;
    let signature = media.url.rsplit("sig=").next().expect("signature");
    assert_eq!(
        media.url,
        format!(
            "http://127.0.0.1:3000/overlay/live/{job_id}?clientId=client-1&exp={exp}&sig={signature}"
        )
    );
    assert_eq!(
        (media.start_offset_sec, media.start_offset_cs),
        (None, None)
    );
    assert_eq!(media.artwork_url, None, "a live has no picture");
    assert!(crate::media_url::verify_live(
        MEDIA_SECRET.as_bytes(),
        job_id,
        "client-1",
        exp,
        signature
    ));
}

/// Test server whose yt-dlp is one of the live test doubles.
async fn start_server_with_ytdlp(fake: &str) -> TestServer {
    let extension = if cfg!(windows) { "cmd" } else { "sh" };
    let ytdlp = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/media/fixtures")
        .join(format!("{fake}.{extension}"));
    let config = Config::from_pairs(vec![
        ("API_URL".to_owned(), "http://127.0.0.1:3000".to_owned()),
        ("MIN_OVERLAY_VERSION".to_owned(), APP_VERSION.to_owned()),
        ("NODE_ENV".to_owned(), "test".to_owned()),
        ("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()),
        ("YTDLP_BINARY".to_owned(), ytdlp.display().to_string()),
    ])
    .expect("configuration de test");
    start_server_with(Arc::new(config)).await
}

/// A live board item, as the ingestion leaves it.
async fn seed_live_asset(db: &Db) -> MediaAssetId {
    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: format!("hash-{}", MediaAssetId::new_v4()),
        source_url: "https://www.twitch.tv/somechannel".to_owned(),
        source_title: Some("lofi radio".to_owned()),
        kind: DomainMediaKind::Live,
        mime: "video/mp4".to_owned(),
        duration_sec: None,
        duration_cs: None,
        width: Some(1280),
        height: Some(720),
        is_vertical: false,
        crop: None,
        storage_path: String::new(),
        size_bytes: 0,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: now(),
        expires_at: now() + time::Duration::hours(24),
        created_at: now(),
    };
    let id = asset.id;
    db.media_assets()
        .insert(&asset)
        .await
        .expect("direct de test");
    id
}

/// A live that is over plays nothing: the board is told why, no job is
/// created and the item shows « hors ligne ».
#[tokio::test]
async fn media_trigger_of_an_offline_live_plays_nothing() {
    let server = start_server_with_ytdlp("fake-ytdlp-probe-offline").await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_live_asset(&server.db).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-live-off",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;

    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], false, "{ack}");
    assert_eq!(ack["payload"]["error"]["code"], "live_offline");
    assert!(server
        .db
        .playback_jobs()
        .list_pending_by_guild(&guild)
        .await
        .unwrap()
        .is_empty());
    let (status, _) = server
        .db
        .media_assets()
        .live_status(asset_id)
        .await
        .unwrap()
        .expect("statut enregistré");
    assert_eq!(status, lc_domain::LiveStatus::Offline);
}

/// A running live plays at once, read from the relay of its job.
#[tokio::test]
async fn media_trigger_of_a_running_live_plays_it_from_its_relay() {
    let server = start_server_with_ytdlp("fake-ytdlp-probe-online").await;
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_live_asset(&server.db).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    let mut socket = connect(server.addr).await;
    handshake(&mut socket, TOKEN).await;

    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-media-trigger-live-on",
            json!({ "itemId": item_id.to_canonical(), "trigger": "shortcut" }),
        ),
    )
    .await;

    let play = recv_until_type(&mut socket, "play").await;
    let job_id = play["payload"]["jobId"].as_str().expect("jobId").to_owned();
    assert_eq!(play["payload"]["media"]["kind"], "live", "{play}");
    let url = play["payload"]["media"]["url"].as_str().expect("url");
    assert!(
        url.starts_with(&format!(
            "http://127.0.0.1:3000/overlay/live/{job_id}?clientId="
        )),
        "{url}"
    );
    let ack = recv_until_type(&mut socket, "ack").await;
    assert_eq!(ack["payload"]["ok"], true, "{ack}");
    assert_eq!(ack["payload"]["outcome"], "playing");
    let (status, _) = server
        .db
        .media_assets()
        .live_status(asset_id)
        .await
        .unwrap()
        .expect("statut enregistré");
    assert_eq!(status, lc_domain::LiveStatus::Online);
}

/// End to end on a real live: board trigger, platform check, relay, stop.
///
/// Needs the network, yt-dlp, ffmpeg and a live running now:
/// `LC_LIVE_E2E_URL=<live link> LC_LIVE_E2E_YTDLP=<yt-dlp> LC_LIVE_E2E_FFMPEG=<ffmpeg>
/// cargo test -p lc-server --lib real_live -- --ignored --nocapture`.
/// `LC_LIVE_E2E_SAVE=<file>` keeps the first bytes the overlay received.
/// `LC_LIVE_E2E_HOLD_SEC=<n>` keeps the live on and prints its URL for a browser.
/// `LC_LIVE_E2E_PORT=<port>` serves on that port (signed URLs included), so a
/// real overlay can join the guild with the test token while the live is held.
#[tokio::test]
#[ignore = "needs the network, yt-dlp, ffmpeg and a live running now"]
async fn real_live_plays_through_the_relay_until_stopped() {
    let url = std::env::var("LC_LIVE_E2E_URL").expect("LC_LIVE_E2E_URL");
    let port: u16 = std::env::var("LC_LIVE_E2E_PORT")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(0);
    let api_url = if port == 0 {
        "http://127.0.0.1:3000".to_owned()
    } else {
        format!("http://127.0.0.1:{port}")
    };
    let mut pairs = vec![
        ("API_URL".to_owned(), api_url.clone()),
        ("MIN_OVERLAY_VERSION".to_owned(), APP_VERSION.to_owned()),
        ("NODE_ENV".to_owned(), "test".to_owned()),
        ("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()),
    ];
    for (env, key) in [
        ("LC_LIVE_E2E_YTDLP", "YTDLP_BINARY"),
        ("LC_LIVE_E2E_FFMPEG", "FFMPEG_BINARY"),
    ] {
        if let Ok(value) = std::env::var(env) {
            pairs.push((key.to_owned(), value));
        }
    }
    let config = Arc::new(Config::from_pairs(pairs).expect("configuration"));
    let dir = tempfile::tempdir().expect("répertoire temporaire");
    let db = Db::open(
        dir.path().join("e2e.sqlite3").as_path(),
        &lc_db::DbConfig::default(),
    )
    .await
    .expect("base");
    let shutdown = Shutdown::new().0;
    let hub = Arc::new(Hub::new());
    let state = AppState::new(Arc::clone(&config), Some(db.clone()), shutdown.clone())
        .with_admin_hub(Arc::clone(&hub) as Arc<dyn crate::http::admin::AdminHub>);
    // The full router: `/ws` and `/overlay/live`, with the relays installed.
    let app = crate::app::router_with_hub(state.clone(), Arc::clone(&hub));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("adresse");
    let serve = tokio::spawn(async move {
        drop(axum::serve(listener, app).await);
    });

    // The board adds the link: the platform says it runs.
    let started = std::time::Instant::now();
    let asset = crate::media::service::MediaService::for_state(&state)
        .expect("service média")
        .ingest(Some(&url), None, false)
        .await
        .expect("le direct est accepté");
    assert_eq!(asset.kind, DomainMediaKind::Live, "{asset:?}");
    eprintln!(
        "ingestion: {:?} ({:?})",
        asset.source_title,
        started.elapsed()
    );

    let guild = seed_guild(&db).await;
    seed_overlay_client(&db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let item_id = seed_ready_board_item(&db, &guild, asset.id).await;
    let mut socket = connect(addr).await;
    handshake(&mut socket, TOKEN).await;
    send_value(
        &mut socket,
        &envelope(
            "media.trigger",
            "cli-e2e-live",
            json!({ "itemId": item_id.to_canonical(), "trigger": "ui" }),
        ),
    )
    .await;
    let play = loop {
        let frame = timeout(Duration::from_secs(30), socket.next())
            .await
            .expect("play dans les 30 s")
            .expect("flux")
            .expect("trame");
        let Message::Text(text) = frame else { continue };
        let value: Value = serde_json::from_str(text.as_str()).expect("JSON");
        if value["type"] == "ack" {
            assert_eq!(value["payload"]["ok"], true, "{value}");
        }
        if value["type"] == "play" {
            break value;
        }
    };
    let live_url = play["payload"]["media"]["url"].as_str().expect("url");
    let path = live_url
        .strip_prefix(api_url.as_str())
        .expect("URL de l'API");

    // The overlay reads the relay: an MP4 that starts with its init segment.
    let mut response = reqwest::get(format!("http://{addr}{path}"))
        .await
        .expect("GET du direct");
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "video/mp4");
    let mut bytes = Vec::new();
    let read = timeout(Duration::from_secs(60), async {
        while bytes.len() < 2_000_000 {
            match response.chunk().await.expect("lecture du flux") {
                Some(chunk) => bytes.extend_from_slice(&chunk),
                None => break,
            }
        }
    })
    .await;
    assert!(read.is_ok(), "2 Mo en 60 s ({} reçus)", bytes.len());
    assert_eq!(&bytes[4..8], b"ftyp");
    assert!(
        bytes.windows(4).any(|window| window == b"moof"),
        "au moins un fragment"
    );
    eprintln!("relais: {} octets ({:?})", bytes.len(), started.elapsed());
    if let Ok(save) = std::env::var("LC_LIVE_E2E_SAVE") {
        std::fs::write(save, &bytes).expect("copie du flux");
    }

    // `LC_LIVE_E2E_HOLD_SEC`: the live stays on for that long, so a browser
    // can play the printed URL as an overlay would.
    if let Some(hold) = std::env::var("LC_LIVE_E2E_HOLD_SEC")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
    {
        eprintln!("LIVE_URL=http://{addr}{path}");
        eprintln!("OVERLAY_GUILD={} OVERLAY_TOKEN={TOKEN}", guild.as_str());
        // The socket keeps being read, so its pings are answered.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(hold);
        while let Ok(frame) = tokio::time::timeout_at(deadline, socket.next()).await {
            frame.expect("flux").expect("trame");
        }
    }

    // Stop: every overlay is told, the relay ends the stream.
    send_value(
        &mut socket,
        &envelope("stop.request", "cli-e2e-stop", json!({})),
    )
    .await;
    let stop = loop {
        let frame = timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("stop dans les 10 s")
            .expect("flux")
            .expect("trame");
        let Message::Text(text) = frame else { continue };
        let value: Value = serde_json::from_str(text.as_str()).expect("JSON");
        if value["type"] == "stop" {
            break value;
        }
    };
    assert_eq!(stop["payload"]["reason"], "manual", "{stop}");
    let ended = timeout(Duration::from_secs(10), async {
        while let Ok(Some(_)) = response.chunk().await {}
    })
    .await;
    assert!(ended.is_ok(), "le flux se ferme après le stop");
    assert_eq!(state.live.running(), 0, "aucun relais ne reste");

    shutdown.trigger();
    serve.abort();
}

/// Full router (`/ws` and `/overlay/live`, relays and their ender installed)
/// whose yt-dlp and ffmpeg are the relay test doubles.
async fn start_live_relay_server(
    tools: &crate::media::live::fake_tools::FakeLiveTools,
) -> TestServer {
    let mut pairs = vec![
        ("API_URL".to_owned(), "http://127.0.0.1:3000".to_owned()),
        ("MIN_OVERLAY_VERSION".to_owned(), APP_VERSION.to_owned()),
        ("NODE_ENV".to_owned(), "test".to_owned()),
        ("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()),
    ];
    pairs.extend(tools.config_pairs());
    let config = Arc::new(Config::from_pairs(pairs).expect("configuration de test"));
    let dir = tempfile::tempdir().expect("répertoire temporaire");
    let db = Db::open(
        dir.path().join("live.sqlite3").as_path(),
        &lc_db::DbConfig::default(),
    )
    .await
    .expect("base de test");
    let shutdown = Shutdown::new().0;
    let hub = Arc::new(Hub::new());
    let state = AppState::new(Arc::clone(&config), Some(db.clone()), shutdown.clone())
        .with_admin_hub(Arc::clone(&hub) as Arc<dyn crate::http::admin::AdminHub>);
    let app = crate::app::router_with_hub(state.clone(), Arc::clone(&hub));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind du serveur de test");
    let addr = listener.local_addr().expect("adresse locale");
    let serve = tokio::spawn(async move {
        drop(axum::serve(listener, app).await);
    });
    TestServer {
        addr,
        db,
        config,
        state,
        hub,
        shutdown,
        serve,
        _dir: dir,
    }
}

/// Launches a live board item and returns its job id.
async fn launch_live(server: &TestServer, socket: &mut WsClient) -> PlaybackJobId {
    let guild = seed_guild(&server.db).await;
    seed_overlay_client(&server.db, &guild, TOKEN, OverlaySessionMode::Normal).await;
    let asset_id = seed_live_asset(&server.db).await;
    let item_id = seed_ready_board_item(&server.db, &guild, asset_id).await;
    handshake(socket, TOKEN).await;
    send_value(
        socket,
        &envelope(
            "media.trigger",
            "cli-live-relay",
            json!({ "itemId": item_id.to_canonical(), "trigger": "ui" }),
        ),
    )
    .await;
    let play = recv_until_type(socket, "play").await;
    PlaybackJobId::parse(play["payload"]["jobId"].as_str().expect("jobId")).expect("jobId")
}

/// The relay of a live starts with its job and stops with it.
#[tokio::test]
async fn a_live_relay_lives_as_long_as_its_job() {
    let tools = crate::media::live::fake_tools::FakeLiveTools::new();
    tools.set("hold", true);
    let server = start_live_relay_server(&tools).await;
    let mut socket = connect(server.addr).await;
    let job_id = launch_live(&server, &mut socket).await;
    assert!(
        server.state.live.is_running(job_id),
        "relais démarré avec le job, avant toute lecture"
    );

    send_value(
        &mut socket,
        &envelope("stop.request", "cli-live-relay-stop", json!({})),
    )
    .await;
    let stop = recv_until_type(&mut socket, "stop").await;
    assert_eq!(stop["payload"]["reason"], "manual", "{stop}");
    assert_eq!(server.state.live.running(), 0, "relais arrêté avec le job");
}

/// A live over on its platform stops its job on every overlay.
#[tokio::test]
async fn a_live_over_on_its_platform_stops_everywhere() {
    let tools = crate::media::live::fake_tools::FakeLiveTools::new();
    let server = start_live_relay_server(&tools).await;
    let mut socket = connect(server.addr).await;
    // The board's check says the live runs; once ffmpeg's stream ends the
    // platform says it is over.
    let job_id = launch_live(&server, &mut socket).await;
    // An overlay reads the live as soon as it plays: the relay does not stop
    // for want of readers before ffmpeg's stream ends, however slow ffmpeg is
    // to start. Its wait may end without a reader (the relay can end first).
    let relay = server
        .state
        .live
        .relay(job_id)
        .expect("relais démarré avec le job");
    let _watching = tokio::spawn(async move { relay.subscribe().await });
    tools.set("offline", true);
    // The stop waits for ffmpeg's run, the pause before a restart and the
    // probe: the relay tests' budget, not one frame's.
    let stop = recv_type_within(&mut socket, "stop", Duration::from_secs(20)).await;
    assert_eq!(stop["payload"]["reason"], "live_ended", "{stop}");
    assert_eq!(stop["payload"]["jobId"], job_id.to_canonical(), "{stop}");
    assert_eq!(server.state.live.running(), 0);
}
