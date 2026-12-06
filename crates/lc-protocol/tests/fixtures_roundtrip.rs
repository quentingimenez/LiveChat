//! Tests golden du protocole v2 : chaque fixture de `tests/fixtures/` doit se
//! désérialiser dans le bon sens (client→serveur ou serveur→client), porter le
//! bon `type`, puis se re-sérialiser à l'identique (égalité de `serde_json::Value`).
//!
//! Référence : `docs/rust/protocol-v2.md` (FROZEN, 2026-11-09), §14 et §16.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::PathBuf;

use serde_json::Value;

use lc_protocol::{
    close_code, close_reason, is_frame_too_large, is_version_below, media_signature_input,
    media_url_ttl_sec, msg_type, outdated_protocol_reason, parse_simple_version, AckOutcome,
    AckPayload, AdminChangeKind, AdminChangedPayload, ClientEnvelope, ClientMessage, Envelope,
    MediaIngestionPayload, MediaKind, SeekRequestPayload, ServerEnvelope, ServerMessage,
    StopRequestSource, DEFAULT_MIN_OVERLAY_VERSION, HEARTBEAT_INTERVAL_MS, HELLO_TIMEOUT_MS,
    HTTP_UPGRADE_REQUIRED, LEGACY_SOCKET_IO_PATH, MAX_CLIENT_MESSAGES_PER_SECOND, MAX_FRAME_BYTES,
    MAX_MEDIA_TEXT_CHARS, MAX_PLAYBACK_REMAINING_MS, MEDIA_URL_EXPIRY_MARGIN_SEC,
    MEDIA_URL_TTL_MAX_SEC, MEDIA_URL_TTL_SEC, PEERS_REQUEST_MIN_INTERVAL_MS, PING_INTERVAL_MS,
    PLAYBACK_STATE_MIN_INTERVAL_MS, PONG_TIMEOUT_MS, PROTOCOL_VERSION, WS_PATH,
};

/// Sens de circulation d'une fixture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    /// `Envelope<ClientMessage>`
    Client,
    /// `Envelope<ServerMessage>`
    Server,
}

/// Table de référence des fixtures golden : (fichier, sens, type attendu).
const FIXTURES: &[(&str, Direction, &str)] = &[
    // ---- C→S ----
    ("v2_hello_normal.json", Direction::Client, msg_type::HELLO),
    (
        "v2_hello_invite_read_only.json",
        Direction::Client,
        msg_type::HELLO,
    ),
    ("v2_hello_minimal.json", Direction::Client, msg_type::HELLO),
    ("v2_heartbeat.json", Direction::Client, msg_type::HEARTBEAT),
    (
        "v2_playback_state.json",
        Direction::Client,
        msg_type::PLAYBACK_STATE,
    ),
    (
        "v2_playback_ended.json",
        Direction::Client,
        msg_type::PLAYBACK_ENDED,
    ),
    (
        "v2_media_trigger.json",
        Direction::Client,
        msg_type::MEDIA_TRIGGER,
    ),
    (
        "v2_media_trigger_message.json",
        Direction::Client,
        msg_type::MEDIA_TRIGGER,
    ),
    (
        "v2_stop_request.json",
        Direction::Client,
        msg_type::STOP_REQUEST,
    ),
    (
        "v2_stop_request_user.json",
        Direction::Client,
        msg_type::STOP_REQUEST,
    ),
    (
        "v2_pause_request.json",
        Direction::Client,
        msg_type::PAUSE_REQUEST,
    ),
    (
        "v2_resume_request.json",
        Direction::Client,
        msg_type::PAUSE_REQUEST,
    ),
    (
        "v2_seek_request_delta.json",
        Direction::Client,
        msg_type::SEEK_REQUEST,
    ),
    (
        "v2_seek_request_ratio.json",
        Direction::Client,
        msg_type::SEEK_REQUEST,
    ),
    (
        "v2_peers_request.json",
        Direction::Client,
        msg_type::PEERS_REQUEST,
    ),
    (
        "v2_error_render_failed.json",
        Direction::Client,
        msg_type::ERROR,
    ),
    (
        "v2_device_settings_state.json",
        Direction::Client,
        msg_type::DEVICE_SETTINGS_STATE,
    ),
    // ---- S→C ----
    (
        "v2_welcome_initial.json",
        Direction::Server,
        msg_type::WELCOME,
    ),
    (
        "v2_welcome_reconnect_current_job.json",
        Direction::Server,
        msg_type::WELCOME,
    ),
    (
        "v2_welcome_paused_current_job.json",
        Direction::Server,
        msg_type::WELCOME,
    ),
    (
        "v2_play_media_resume.json",
        Direction::Server,
        msg_type::PLAY,
    ),
    (
        "v2_play_text_author.json",
        Direction::Server,
        msg_type::PLAY,
    ),
    ("v2_play_tweet_card.json", Direction::Server, msg_type::PLAY),
    (
        "v2_play_tweet_card_rich.json",
        Direction::Server,
        msg_type::PLAY,
    ),
    ("v2_stop_manual.json", Direction::Server, msg_type::STOP),
    ("v2_stop_preempt.json", Direction::Server, msg_type::STOP),
    ("v2_stop_revoked.json", Direction::Server, msg_type::STOP),
    ("v2_stop_purge.json", Direction::Server, msg_type::STOP),
    ("v2_pause.json", Direction::Server, msg_type::PAUSE),
    ("v2_resume.json", Direction::Server, msg_type::PAUSE),
    ("v2_seek.json", Direction::Server, msg_type::SEEK),
    ("v2_peers.json", Direction::Server, msg_type::PEERS),
    ("v2_peers_empty.json", Direction::Server, msg_type::PEERS),
    (
        "v2_settings_normal.json",
        Direction::Server,
        msg_type::SETTINGS,
    ),
    (
        "v2_settings_invite_read_only.json",
        Direction::Server,
        msg_type::SETTINGS,
    ),
    (
        "v2_ack_stop_request_ok.json",
        Direction::Server,
        msg_type::ACK,
    ),
    (
        "v2_ack_media_trigger_ok.json",
        Direction::Server,
        msg_type::ACK,
    ),
    (
        "v2_ack_media_trigger_queued.json",
        Direction::Server,
        msg_type::ACK,
    ),
    ("v2_ack_read_only.json", Direction::Server, msg_type::ACK),
    (
        "v2_error_dispatch_failed.json",
        Direction::Server,
        msg_type::ERROR,
    ),
    (
        "v2_media_ingestion_ready.json",
        Direction::Server,
        msg_type::MEDIA_INGESTION,
    ),
    (
        "v2_media_ingestion_failed.json",
        Direction::Server,
        msg_type::MEDIA_INGESTION,
    ),
    (
        "v2_media_ingestion_play_once.json",
        Direction::Server,
        msg_type::MEDIA_INGESTION,
    ),
    (
        "v2_board_changed.json",
        Direction::Server,
        msg_type::BOARD_CHANGED,
    ),
    (
        "v2_device_settings.json",
        Direction::Server,
        msg_type::DEVICE_SETTINGS,
    ),
    (
        "v2_session_changed.json",
        Direction::Server,
        msg_type::SESSION_CHANGED,
    ),
    (
        "v2_rights_changed.json",
        Direction::Server,
        msg_type::RIGHTS_CHANGED,
    ),
    (
        "v2_soundboard_changed.json",
        Direction::Server,
        msg_type::SOUNDBOARD_CHANGED,
    ),
];

/// Chemin absolu d'une fixture.
fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// Lit une fixture en `serde_json::Value`.
fn read_fixture(name: &str) -> Value {
    let raw = fs::read_to_string(fixture_path(name))
        .unwrap_or_else(|error| panic!("lecture impossible de {name} : {error}"));
    serde_json::from_str(&raw).unwrap_or_else(|error| panic!("JSON invalide dans {name} : {error}"))
}

#[test]
fn golden_fixtures_roundtrip_exactly() {
    for (name, direction, expected_type) in FIXTURES {
        let expected = read_fixture(name);
        match direction {
            Direction::Client => {
                let envelope: ClientEnvelope = serde_json::from_value(expected.clone())
                    .unwrap_or_else(|error| {
                        panic!("{name} ne se parse pas en ClientEnvelope : {error}")
                    });
                assert_eq!(
                    envelope.v, PROTOCOL_VERSION,
                    "{name} : version d'enveloppe inattendue"
                );
                assert_eq!(
                    envelope.message.type_name(),
                    *expected_type,
                    "{name} : type de message inattendu"
                );
                assert!(!envelope.id.is_empty(), "{name} : id vide");
                assert!(envelope.ts > 0, "{name} : ts non positif");
                let actual =
                    serde_json::to_value(&envelope).expect("re-sérialisation du client envelope");
                assert_eq!(actual, expected, "{name} : round-trip C→S non conforme");
            }
            Direction::Server => {
                let envelope: ServerEnvelope = serde_json::from_value(expected.clone())
                    .unwrap_or_else(|error| {
                        panic!("{name} ne se parse pas en ServerEnvelope : {error}")
                    });
                assert_eq!(
                    envelope.v, PROTOCOL_VERSION,
                    "{name} : version d'enveloppe inattendue"
                );
                assert_eq!(
                    envelope.message.type_name(),
                    *expected_type,
                    "{name} : type de message inattendu"
                );
                assert!(!envelope.id.is_empty(), "{name} : id vide");
                assert!(envelope.ts > 0, "{name} : ts non positif");
                let actual =
                    serde_json::to_value(&envelope).expect("re-sérialisation du server envelope");
                assert_eq!(actual, expected, "{name} : round-trip S→C non conforme");
            }
        }
    }
}

#[test]
fn removed_meme_trigger_name_is_rejected() {
    let value = serde_json::json!({
        "v": 2,
        "type": "meme.trigger",
        "id": "cli-media-trigger-0001",
        "ts": 1_794_182_400_000_u64,
        "payload": { "itemId": "clx7q2x0b0004abcd1234efgh", "trigger": "shortcut" }
    });
    assert!(
        serde_json::from_value::<ClientEnvelope>(value).is_err(),
        "l'ancien nom meme.trigger n'est plus accepté"
    );
}

#[test]
fn every_fixture_file_is_covered_by_the_golden_table() {
    let directory = fixture_path("");
    let mut on_disk: Vec<String> = fs::read_dir(&directory)
        .expect("dossier fixtures lisible")
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let is_json = path.extension().and_then(|ext| ext.to_str()) == Some("json");
            let name = path.file_name()?.to_str().map(ToOwned::to_owned)?;
            is_json.then_some(name)
        })
        .collect();
    on_disk.sort();
    let mut expected: Vec<String> = FIXTURES
        .iter()
        .map(|(name, ..)| (*name).to_owned())
        .collect();
    expected.sort();
    assert_eq!(
        on_disk, expected,
        "la table des fixtures doit référencer exactement les fichiers golden"
    );
}

#[test]
fn protocol_constants_are_frozen() {
    assert_eq!(PROTOCOL_VERSION, 2);
    assert_eq!(WS_PATH, "/ws");
    assert_eq!(LEGACY_SOCKET_IO_PATH, "/socket.io/");
    assert_eq!(HTTP_UPGRADE_REQUIRED, 426);
    assert_eq!(HELLO_TIMEOUT_MS, 5_000);
    assert_eq!(MAX_FRAME_BYTES, 65_536);
    assert_eq!(MAX_CLIENT_MESSAGES_PER_SECOND, 20);
    assert_eq!(PLAYBACK_STATE_MIN_INTERVAL_MS, 1_000);
    assert_eq!(HEARTBEAT_INTERVAL_MS, 15_000);
    assert_eq!(PING_INTERVAL_MS, 15_000);
    assert_eq!(PONG_TIMEOUT_MS, 45_000);
    assert_eq!(MEDIA_URL_TTL_SEC, 300);
    assert_eq!(MEDIA_URL_EXPIRY_MARGIN_SEC, 120);
    assert_eq!(MEDIA_URL_TTL_MAX_SEC, 86_400);
    assert_eq!(DEFAULT_MIN_OVERLAY_VERSION, "3.0.0");
    assert_eq!(PEERS_REQUEST_MIN_INTERVAL_MS, 2_000);
    assert_eq!(MAX_PLAYBACK_REMAINING_MS, 86_400_000);
    assert_eq!(MAX_MEDIA_TEXT_CHARS, 500);
    assert_eq!(msg_type::MEDIA_TRIGGER, "media.trigger");
    assert_eq!(msg_type::MEDIA_INGESTION, "media.ingestion");
    assert_eq!(msg_type::BOARD_CHANGED, "board.changed");
    assert_eq!(msg_type::PAUSE_REQUEST, "pause.request");
    assert_eq!(msg_type::PAUSE, "pause");
    assert_eq!(msg_type::SOUNDBOARD_CHANGED, "soundboard.changed");
}

#[test]
fn close_codes_and_reasons_are_frozen() {
    assert_eq!(close_code::NORMAL, 1000);
    assert_eq!(close_code::GOING_AWAY, 1001);
    assert_eq!(close_code::PROTOCOL_ERROR, 1002);
    assert_eq!(close_code::UNSUPPORTED_FRAME, 1003);
    assert_eq!(close_code::INTERNAL_ERROR, 1011);
    assert_eq!(close_code::UNAUTHORIZED, 4401);
    assert_eq!(close_code::REVOKED, 4402);
    assert_eq!(close_code::OUTDATED_PROTOCOL, 4403);
    assert_eq!(close_code::GUILD_DELETED, 4404);
    assert_eq!(close_code::FRAME_TOO_LARGE, 4408);
    assert_eq!(close_code::RATE_LIMITED, 4409);

    assert_eq!(close_reason::HEARTBEAT_TIMEOUT, "heartbeat_timeout");
    assert_eq!(close_reason::AUTH_TIMEOUT, "auth_timeout");
    assert_eq!(close_reason::HELLO_REQUIRED, "hello_required");
    assert_eq!(close_reason::OUTDATED_PROTOCOL, "outdated_protocol");
    assert_eq!(close_reason::MEMBER_REMOVED, "member_removed");
    assert_eq!(close_reason::MEMBER_BANNED, "member_banned");
    assert_eq!(close_reason::GUILD_DELETED, "guild_deleted");
}

#[test]
fn media_url_signature_input_matches_frozen_format() {
    let input = media_signature_input("asset-1", "client-1", 1_794_182_700);
    assert_eq!(input, "asset-1|client-1|1794182700");
}

#[test]
fn frame_size_limit_is_inclusive() {
    assert!(!is_frame_too_large(MAX_FRAME_BYTES));
    assert!(is_frame_too_large(MAX_FRAME_BYTES + 1));
}

#[test]
fn welcome_reconnect_exposes_current_job_for_resume() {
    let value = read_fixture("v2_welcome_reconnect_current_job.json");
    let envelope: ServerEnvelope = serde_json::from_value(value).expect("welcome reconnexion");
    let ServerMessage::Welcome(welcome) = envelope.message else {
        panic!("la fixture reconnexion doit être un welcome");
    };
    assert_eq!(welcome.protocol_version, PROTOCOL_VERSION);
    assert_eq!(welcome.session_mode, lc_protocol::SessionMode::Normal);
    let job = welcome
        .current_job
        .expect("currentJob attendu sur reconnexion");
    assert_eq!(job.play.job_id, "clx7q2x0b0001abcd1234efgh");
    assert_eq!(job.play.duration_sec, 108);
    assert_eq!(job.started_at, 1_794_182_400_000);
    assert_eq!(job.remaining_ms, 84_000);
    let media = job.play.media.expect("média du job courant");
    assert_eq!(media.start_offset_sec, Some(12));
    assert_eq!(media.kind, lc_protocol::MediaKind::Video);
    assert!(media.is_vertical);
}

#[test]
fn welcome_initial_omits_current_job() {
    let value = read_fixture("v2_welcome_initial.json");
    let envelope: ServerEnvelope = serde_json::from_value(value).expect("welcome initial");
    let ServerMessage::Welcome(welcome) = envelope.message else {
        panic!("la fixture initiale doit être un welcome");
    };
    assert!(welcome.current_job.is_none());
    assert!(welcome.guild_name.is_none());
    assert!(welcome.guild_icon_url.is_none());
    let serialized = serde_json::to_value(Envelope::new(
        "srv-welcome-0001",
        1_794_182_400_000,
        welcome,
    ))
    .expect("re-sérialisation");
    assert!(
        serialized.get("currentJob").is_none(),
        "currentJob ne doit pas être émis quand aucun job n'est en cours"
    );
    assert!(!serialized
        .as_object()
        .expect("enveloppe welcome")
        .contains_key("paused"));
    assert!(!serialized
        .as_object()
        .expect("enveloppe welcome")
        .contains_key("guildName"));
    assert!(!serialized
        .as_object()
        .expect("enveloppe welcome")
        .contains_key("guildIconUrl"));
}

#[test]
fn ack_optional_trigger_fields_are_omitted_by_default() {
    let ack: AckPayload =
        serde_json::from_value(serde_json::json!({"ref": "cli-ack-1", "ok": true}))
            .expect("ack sans champs optionnels");
    assert!(ack.outcome.is_none());
    assert!(ack.position.is_none());
    assert!(ack.job_id.is_none());

    let serialized = serde_json::to_value(&ack).expect("sérialisation ack");
    let payload = serialized
        .as_object()
        .expect("payload ack sous forme d'objet");
    assert!(!payload.contains_key("outcome"));
    assert!(!payload.contains_key("position"));
    assert!(!payload.contains_key("jobId"));
}

#[test]
fn ack_trigger_outcome_roundtrips() {
    let value = serde_json::json!({
        "ref": "cli-ack-2",
        "ok": true,
        "outcome": "queued",
        "position": 2,
        "jobId": "job-x"
    });
    let ack: AckPayload = serde_json::from_value(value.clone()).expect("ack avec résultat");
    assert_eq!(ack.outcome, Some(AckOutcome::Queued));
    assert_eq!(ack.position, Some(2));
    assert_eq!(ack.job_id.as_deref(), Some("job-x"));
    assert_eq!(
        serde_json::to_value(&ack).expect("sérialisation ack"),
        value
    );
}

/// « Jouer une fois » : `media.ingestion` porte le job créé au lieu de l'item,
/// et le champ `jobId` reste absent pour une ingestion de board normale.
#[test]
fn media_ingestion_play_once_carries_a_job_and_omits_it_by_default() {
    let value = read_fixture("v2_media_ingestion_play_once.json");
    let envelope: ServerEnvelope =
        serde_json::from_value(value).expect("media.ingestion play-once");
    let ServerMessage::MediaIngestion(payload) = envelope.message else {
        panic!("la fixture doit être un media.ingestion");
    };
    assert!(payload.ok);
    assert_eq!(payload.created, Some(false));
    assert!(payload.item_id.is_none());
    assert_eq!(payload.job_id.as_deref(), Some("clx7q2x0b0007abcd1234efgh"));

    let board: MediaIngestionPayload = serde_json::from_value(serde_json::json!({
        "ingestionId": "ing-1",
        "ok": true,
        "created": true,
        "itemId": "item-1"
    }))
    .expect("media.ingestion board");
    assert!(board.job_id.is_none());
    let serialized = serde_json::to_value(&board).expect("sérialisation media.ingestion");
    let object = serialized.as_object().expect("payload objet");
    assert!(!object.contains_key("jobId"));
}

#[test]
fn hello_minimal_omits_optional_fields() {
    let value = read_fixture("v2_hello_minimal.json");
    let envelope: ClientEnvelope = serde_json::from_value(value).expect("hello minimal");
    let ClientMessage::Hello(hello) = &envelope.message else {
        panic!("la fixture minimale doit être un hello");
    };
    assert!(hello.client_id.is_none());
    assert!(hello.session_mode.is_none());
    let serialized = serde_json::to_value(&envelope).expect("re-sérialisation hello");
    let payload = serialized
        .get("payload")
        .and_then(Value::as_object)
        .expect("payload objet");
    assert!(!payload.contains_key("clientId"));
    assert!(!payload.contains_key("sessionMode"));
}

#[test]
fn envelope_direction_is_enforced() {
    for fixture in [
        "v2_welcome_initial.json",
        "v2_play_media_resume.json",
        "v2_stop_manual.json",
        "v2_settings_normal.json",
        "v2_pause.json",
    ] {
        let value = read_fixture(fixture);
        assert!(
            serde_json::from_value::<ClientEnvelope>(value).is_err(),
            "{fixture} ne doit pas se parser comme un message client"
        );
    }
    for fixture in [
        "v2_hello_normal.json",
        "v2_heartbeat.json",
        "v2_media_trigger.json",
        "v2_stop_request.json",
        "v2_pause_request.json",
    ] {
        let value = read_fixture(fixture);
        assert!(
            serde_json::from_value::<ServerEnvelope>(value).is_err(),
            "{fixture} ne doit pas se parser comme un message serveur"
        );
    }
}

/// Rév. 2, §15.1 : TTL média adaptatif (300 s plancher, durée + 120 s, 86 400 s plafond).
#[test]
fn media_url_ttl_follows_lead_revision_2() {
    assert_eq!(media_url_ttl_sec(MediaKind::Image, None), 300);
    assert_eq!(media_url_ttl_sec(MediaKind::Image, Some(120)), 300);
    assert_eq!(media_url_ttl_sec(MediaKind::Video, None), MEDIA_URL_TTL_SEC);
    assert_eq!(media_url_ttl_sec(MediaKind::Video, Some(60)), 300);
    assert_eq!(media_url_ttl_sec(MediaKind::Audio, Some(120)), 300);
    assert_eq!(media_url_ttl_sec(MediaKind::Video, Some(600)), 720);
    assert_eq!(
        media_url_ttl_sec(MediaKind::Audio, Some(90_000)),
        MEDIA_URL_TTL_MAX_SEC
    );
}

/// Un média de plus d'une heure garde une URL de lecture valide jusqu'à la fin
/// (plafond 24 h aligné sur `MAX_PLAYBACK_REMAINING_MS`), sans changer le TTL
/// du board ni le plancher de 300 s.
#[test]
fn media_url_ttl_covers_long_media_up_to_24_hours() {
    assert_eq!(media_url_ttl_sec(MediaKind::Video, Some(3_600)), 3_720);
    assert_eq!(media_url_ttl_sec(MediaKind::Audio, Some(7_200)), 7_320);
    assert_eq!(media_url_ttl_sec(MediaKind::Video, Some(90_000)), 86_400);
    // Bord exact : durée + marge tombe pile sur le plafond, puis un cran au-dessus.
    assert_eq!(media_url_ttl_sec(MediaKind::Video, Some(86_280)), 86_400);
    assert_eq!(media_url_ttl_sec(MediaKind::Video, Some(86_281)), 86_400);
}

/// Rév. 2, §1.6 / §15.5 : comparaison semver simple et plancher de version.
#[test]
fn version_gate_uses_simple_semver() {
    assert_eq!(parse_simple_version("3.0.0"), Some((3, 0, 0)));
    assert_eq!(parse_simple_version("3.0.0-beta.1"), Some((3, 0, 0)));
    assert_eq!(parse_simple_version("3.0.0+sha.abc"), Some((3, 0, 0)));
    assert_eq!(parse_simple_version("3.0"), None);
    assert_eq!(parse_simple_version("abc"), None);
    assert!(is_version_below("2.9.9", "3.0.0"));
    assert!(is_version_below("3.0.0", "3.0.1"));
    assert!(is_version_below("3.0.0", "3.1.0"));
    assert!(!is_version_below("3.0.0", "3.0.0"));
    assert!(!is_version_below("3.1.0", "3.0.0"));
    assert!(is_version_below("not-a-version", "3.0.0"));
    assert_eq!(DEFAULT_MIN_OVERLAY_VERSION, "3.0.0");
}

/// Rév. 2, §1.6 / §15.5 : la `reason` du close 4403 est un JSON `{"minVersion":…}`.
#[test]
fn outdated_protocol_close_reason_is_json() {
    assert_eq!(
        outdated_protocol_reason("3.0.0"),
        r#"{"minVersion":"3.0.0"}"#
    );
}

/// Rév. 2, §5.6 / §15.2 : `stop.request` cible un job et porte une origine informative.
#[test]
fn stop_request_carries_optional_job_and_source() {
    let value = read_fixture("v2_stop_request_user.json");
    let envelope: ClientEnvelope = serde_json::from_value(value).expect("stop.request user");
    let ClientMessage::StopRequest(request) = envelope.message else {
        panic!("la fixture utilisateur doit être un stop.request");
    };
    assert_eq!(request.job_id.as_deref(), Some("clx7q2x0b0001abcd1234efgh"));
    assert_eq!(request.source, Some(StopRequestSource::User));
    let serialized = serde_json::to_value(Envelope::new(
        "cli-stop-request-0002",
        1_794_182_400_000,
        ClientMessage::StopRequest(request),
    ))
    .expect("re-sérialisation stop.request user");
    assert_eq!(
        serialized.get("payload"),
        Some(&serde_json::json!({
            "jobId": "clx7q2x0b0001abcd1234efgh",
            "source": "user"
        }))
    );

    let value = read_fixture("v2_stop_request.json");
    let envelope: ClientEnvelope = serde_json::from_value(value).expect("stop.request vide");
    let ClientMessage::StopRequest(request) = envelope.message else {
        panic!("la fixture vide doit être un stop.request");
    };
    assert!(request.job_id.is_none());
    assert!(request.source.is_none());
    let serialized = serde_json::to_value(Envelope::new(
        "cli-stop-request-0001",
        1_794_182_400_000,
        ClientMessage::StopRequest(request),
    ))
    .expect("re-sérialisation stop.request vide");
    assert_eq!(serialized.get("payload"), Some(&serde_json::json!({})));
}

/// Rév. 6 : `seek.request` accepte un delta ou un ratio, jamais les deux.
#[test]
fn seek_request_carries_one_bounded_target() {
    let value = read_fixture("v2_seek_request_delta.json");
    let envelope: ClientEnvelope = serde_json::from_value(value).expect("seek.request delta");
    let ClientMessage::SeekRequest(request) = envelope.message else {
        panic!("la fixture doit être un seek.request");
    };
    assert_eq!(request.delta_sec, Some(10.0));
    assert!(request.position_ratio.is_none());
    assert!(request.is_valid());

    let value = read_fixture("v2_seek_request_ratio.json");
    let envelope: ClientEnvelope = serde_json::from_value(value).expect("seek.request ratio");
    let ClientMessage::SeekRequest(request) = envelope.message else {
        panic!("la fixture doit être un seek.request");
    };
    assert_eq!(request.position_ratio, Some(0.5));
    assert!(request.delta_sec.is_none());
    assert!(request.is_valid());

    assert!(!SeekRequestPayload::default().is_valid());
    assert!(!SeekRequestPayload {
        delta_sec: Some(1.0),
        position_ratio: Some(0.5),
    }
    .is_valid());
    assert!(!SeekRequestPayload {
        delta_sec: None,
        position_ratio: Some(1.5),
    }
    .is_valid());

    let serialized = serde_json::to_value(Envelope::new(
        "cli-seek-0003",
        1_794_182_400_000,
        ClientMessage::SeekRequest(SeekRequestPayload {
            delta_sec: Some(-5.0),
            position_ratio: None,
        }),
    ))
    .expect("re-sérialisation seek.request");
    assert_eq!(
        serialized.get("payload"),
        Some(&serde_json::json!({"deltaSec": -5.0}))
    );
}

/// Rév. 5 : `pause.request` porte la pause et la reprise dans un seul message.
#[test]
fn pause_request_carries_the_shared_state_and_optional_remaining() {
    let value = read_fixture("v2_pause_request.json");
    let envelope: ClientEnvelope = serde_json::from_value(value).expect("pause.request");
    let ClientMessage::PauseRequest(request) = envelope.message else {
        panic!("la fixture doit être un pause.request");
    };
    assert!(request.paused);
    assert_eq!(request.remaining_ms, Some(84_000));

    let value = read_fixture("v2_resume_request.json");
    let envelope: ClientEnvelope = serde_json::from_value(value).expect("pause.request reprise");
    let ClientMessage::PauseRequest(request) = envelope.message else {
        panic!("la fixture doit être un pause.request");
    };
    assert!(!request.paused);
    assert!(request.remaining_ms.is_none());
    let serialized = serde_json::to_value(Envelope::new(
        "cli-pause-0003",
        1_794_182_400_000,
        ClientMessage::PauseRequest(Default::default()),
    ))
    .expect("re-sérialisation pause.request");
    assert_eq!(
        serialized.get("payload"),
        Some(&serde_json::json!({ "paused": false }))
    );
}

/// Rév. 5 : le serveur diffuse l'état partagé avec le job visé.
#[test]
fn pause_broadcast_carries_the_job_and_optional_remaining() {
    let value = read_fixture("v2_pause.json");
    let envelope: ServerEnvelope = serde_json::from_value(value).expect("pause");
    let ServerMessage::Pause(payload) = envelope.message else {
        panic!("la fixture doit être un pause");
    };
    assert!(payload.paused);
    assert_eq!(payload.job_id.as_deref(), Some("clx7q2x0b0001abcd1234efgh"));
    assert_eq!(payload.remaining_ms, Some(84_000));

    let value = read_fixture("v2_resume.json");
    let envelope: ServerEnvelope = serde_json::from_value(value).expect("pause reprise");
    let ServerMessage::Pause(payload) = envelope.message else {
        panic!("la fixture doit être un pause");
    };
    assert!(!payload.paused);
    assert_eq!(payload.job_id.as_deref(), Some("clx7q2x0b0001abcd1234efgh"));
    assert!(payload.remaining_ms.is_none());
    let serialized = serde_json::to_value(ServerMessage::Pause(payload)).expect("pause");
    assert!(!serialized["payload"]
        .as_object()
        .unwrap()
        .contains_key("remainingMs"));
}

/// Rév. 5 : un welcome pendant la pause garde le média figé au temps restant.
#[test]
fn welcome_paused_keeps_the_shared_pause() {
    let value = read_fixture("v2_welcome_paused_current_job.json");
    let envelope: ServerEnvelope = serde_json::from_value(value).expect("welcome pausé");
    let ServerMessage::Welcome(welcome) = envelope.message else {
        panic!("la fixture doit être un welcome");
    };
    assert!(welcome.paused);
    let job = welcome.current_job.expect("currentJob attendu");
    assert_eq!(job.remaining_ms, 84_000);
}

/// Rév. 2, §6.1 / §15.5 : `welcome.serverVersion` est toujours émis.
#[test]
fn welcome_carries_server_version() {
    let value = read_fixture("v2_welcome_initial.json");
    let envelope: ServerEnvelope = serde_json::from_value(value).expect("welcome initial");
    let ServerMessage::Welcome(welcome) = &envelope.message else {
        panic!("la fixture initiale doit être un welcome");
    };
    assert_eq!(welcome.server_version, "3.0.0");
    let serialized = serde_json::to_value(&envelope).expect("re-sérialisation welcome");
    assert_eq!(
        serialized
            .get("payload")
            .and_then(|payload| payload.get("serverVersion")),
        Some(&Value::String("3.0.0".to_owned()))
    );
}

/// P2/AUD-COR-12 : les champs inconnus de `play` et `tweetCard` sont conservés
/// tels quels à la désérialisation puis réémis à la sérialisation (tolérance
/// §2 du protocole, sans casser les fixtures golden).
#[test]
fn unknown_play_and_tweet_card_fields_are_preserved() {
    let mut value = read_fixture("v2_play_tweet_card_rich.json");
    {
        let payload = value
            .get_mut("payload")
            .and_then(Value::as_object_mut)
            .expect("payload play");
        payload.insert(
            "extensionFuture".to_owned(),
            serde_json::json!({ "x": 1, "nested": [true, null] }),
        );
        let card = payload
            .get_mut("tweetCard")
            .and_then(Value::as_object_mut)
            .expect("tweetCard");
        card.insert("futureCardKey".to_owned(), Value::Bool(true));
    }

    let envelope: ServerEnvelope =
        serde_json::from_value(value.clone()).expect("play avec champs inconnus");
    let ServerMessage::Play(play) = &envelope.message else {
        panic!("la fixture doit être un play");
    };
    assert_eq!(
        play.extra.get("extensionFuture"),
        Some(&serde_json::json!({ "x": 1, "nested": [true, null] }))
    );
    let card = play.tweet_card.as_ref().expect("carte tweet");
    assert_eq!(card.extra.get("futureCardKey"), Some(&Value::Bool(true)));

    let serialized = serde_json::to_value(&envelope).expect("re-sérialisation play");
    assert_eq!(serialized, value);
}

#[test]
fn hello_carries_the_platform_and_omits_it_when_absent() {
    let value = read_fixture("v2_hello_normal.json");
    let envelope: ClientEnvelope = serde_json::from_value(value).expect("hello avec plateforme");
    let ClientMessage::Hello(hello) = envelope.message else {
        panic!("la fixture doit être un hello");
    };
    assert_eq!(hello.platform, Some(lc_protocol::Platform::Windows));

    let value = read_fixture("v2_hello_minimal.json");
    let envelope: ClientEnvelope = serde_json::from_value(value).expect("hello minimal");
    let ClientMessage::Hello(hello) = envelope.message else {
        panic!("la fixture minimale doit être un hello");
    };
    assert!(hello.platform.is_none());
    let serialized = serde_json::to_value(ClientEnvelope::new(
        "cli-hello-0003",
        1_794_182_400_000,
        ClientMessage::Hello(hello),
    ))
    .expect("re-sérialisation hello minimal");
    assert!(serialized
        .get("payload")
        .and_then(Value::as_object)
        .is_some_and(|payload| !payload.contains_key("platform")));
}

#[test]
fn platform_maps_the_known_operating_systems() {
    use lc_protocol::Platform;
    assert_eq!(Platform::from_os("windows"), Some(Platform::Windows));
    assert_eq!(Platform::from_os("macos"), Some(Platform::Macos));
    assert_eq!(Platform::from_os("linux"), Some(Platform::Linux));
    assert_eq!(Platform::from_os("freebsd"), None);
    assert_eq!(Platform::Windows.as_str(), "windows");
    assert_eq!(Platform::Macos.as_str(), "macos");
    assert_eq!(Platform::Linux.as_str(), "linux");
    assert_eq!(
        serde_json::to_value(Platform::Macos).expect("platform"),
        Value::String("macos".to_owned())
    );
}

#[test]
fn device_settings_partial_payload_omits_absent_fields() {
    let payload: lc_protocol::DeviceSettingsPayload =
        serde_json::from_value(serde_json::json!({"mediaMuted": true})).expect("partial payload");
    assert!(payload.volume.is_none());
    assert_eq!(payload.media_muted, Some(true));
    assert!(payload.paused.is_none());
    assert_eq!(
        serde_json::to_value(payload).expect("sérialisation"),
        serde_json::json!({"mediaMuted": true})
    );
    assert!(lc_protocol::DeviceSettingsPayload::default().is_empty());
}

#[test]
fn media_trigger_message_is_optional_and_empty_is_explicit() {
    // Old writers omit the field entirely: it must still decode, with no
    // caption of its own (the server then falls back to the stored message).
    let old = read_fixture("v2_media_trigger.json");
    let envelope: ClientEnvelope = serde_json::from_value(old).expect("ancien media.trigger");
    let ClientMessage::MediaTrigger(payload) = envelope.message else {
        panic!("la fixture doit être un media.trigger");
    };
    assert_eq!(payload.message, None);
    assert_eq!(
        serde_json::to_value(&payload).expect("sérialisation sans légende"),
        serde_json::json!({
            "itemId": "clx7q2x0b0004abcd1234efgh",
            "trigger": "shortcut",
        })
    );

    // A fresh board sends its caption, including the explicit empty string
    // that asks for no text at all.
    let with_caption: ClientEnvelope =
        serde_json::from_value(read_fixture("v2_media_trigger_message.json"))
            .expect("media.trigger avec légende");
    let ClientMessage::MediaTrigger(payload) = with_caption.message else {
        panic!("la fixture doit être un media.trigger");
    };
    assert_eq!(payload.message.as_deref(), Some("Légende locale"));

    let empty: ClientEnvelope = serde_json::from_value(serde_json::json!({
        "v": 2,
        "type": "media.trigger",
        "id": "cli-media-trigger-0003",
        "ts": 1_794_182_400_000_i64,
        "payload": {
            "itemId": "clx7q2x0b0004abcd1234efgh",
            "trigger": "ui",
            "message": "",
        },
    }))
    .expect("media.trigger à légende vide");
    let ClientMessage::MediaTrigger(payload) = empty.message else {
        panic!("le message doit être un media.trigger");
    };
    assert_eq!(payload.message.as_deref(), Some(""));
}

#[test]
fn new_server_messages_carry_the_expected_payloads() {
    let value = read_fixture("v2_session_changed.json");
    let envelope: ServerEnvelope = serde_json::from_value(value).expect("session.changed");
    let ServerMessage::SessionChanged(payload) = envelope.message else {
        panic!("la fixture doit être un session.changed");
    };
    assert_eq!(
        payload.session_mode,
        lc_protocol::SessionMode::InviteReadOnly
    );

    let value = read_fixture("v2_rights_changed.json");
    let envelope: ServerEnvelope = serde_json::from_value(value).expect("rights.changed");
    assert!(matches!(
        envelope.message,
        ServerMessage::RightsChanged(lc_protocol::RightsChangedPayload {})
    ));
}

#[test]
fn admin_changed_roundtrips_with_its_wire_names() {
    let message = ServerMessage::AdminChanged(AdminChangedPayload {
        guild_id: "123456789012345678".to_owned(),
        kind: AdminChangeKind::PairingCodes,
    });
    let value = serde_json::to_value(&message).expect("admin.changed");
    assert_eq!(value["type"], "admin.changed");
    assert_eq!(value["payload"]["guildId"], "123456789012345678");
    assert_eq!(value["payload"]["kind"], "pairing_codes");

    let decoded: ServerMessage = serde_json::from_value(value).expect("admin.changed");
    assert_eq!(decoded, message);
}

#[test]
fn soundboard_changed_roundtrips_with_its_wire_names() {
    let value = read_fixture("v2_soundboard_changed.json");
    let envelope: ServerEnvelope = serde_json::from_value(value).expect("soundboard.changed");
    let ServerMessage::SoundboardChanged(payload) = &envelope.message else {
        panic!("la fixture doit être un soundboard.changed");
    };
    assert_eq!(payload.guild_id, "123456789012345678");
    assert_eq!(envelope.message.type_name(), "soundboard.changed");

    let message = ServerMessage::SoundboardChanged(lc_protocol::SoundboardChangedPayload {
        guild_id: "987654321098765432".to_owned(),
    });
    let value = serde_json::to_value(&message).expect("soundboard.changed");
    assert_eq!(value["type"], "soundboard.changed");
    assert_eq!(value["payload"]["guildId"], "987654321098765432");
    let decoded: ServerMessage = serde_json::from_value(value).expect("soundboard.changed");
    assert_eq!(decoded, message);
}
