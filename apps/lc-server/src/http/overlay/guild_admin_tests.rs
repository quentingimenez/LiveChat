//! Tests des ajouts d'administration de guilde : occupation et quota du board,
//! vidage partagé avec la console, journal borné à la guilde, origine et
//! historique de la file.
//!
//! Ils réutilisent le harnais complet de [`super::guild_tests`].

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use lc_domain::rights::{Action, RightsRole, Surface};
use lc_domain::{
    GuildId, GuildRole, JobStatus, MediaAsset, MediaAssetId, MediaBoardItem, MediaBoardItemId,
    MediaKind, MediaStatus, PlaybackJob, PlaybackJobId,
};
use lc_protocol::{AdminChangeKind, ServerMessage};
use serde_json::{json, Value};
use time::{Duration, UtcDateTime};

use super::guild_tests::{fixed_now, token, Harness, RecordingAdminHub};
use crate::http::admin::hub::AdminHub;

/// Guilde de test (`MEDIA_BOARD_MAX_TOTAL_MB=64` dans le harnais).
const SERVER_LIMIT_MB: i64 = 64;
const MIB: i64 = 1024 * 1024;

fn iso(date: UtcDateTime) -> String {
    lc_domain::time::to_rfc3339_millis(date)
}

/// Un média prêt de `size_bytes` octets, avec son fichier sous la racine média.
pub(super) async fn seed_asset(
    harness: &Harness,
    name: &str,
    size_bytes: i64,
) -> (MediaAsset, std::path::PathBuf) {
    let path = harness.media_path(name);
    std::fs::write(&path, vec![b'x'; usize::try_from(size_bytes).unwrap()]).unwrap();
    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: format!("hash-{name}"),
        source_url: format!("https://example.test/{name}"),
        source_title: None,
        kind: MediaKind::Video,
        mime: "video/mp4".to_owned(),
        duration_sec: Some(10),
        duration_cs: Some(1000),
        width: Some(1280),
        height: Some(720),
        is_vertical: false,
        crop: None,
        storage_path: path.to_string_lossy().into_owned(),
        size_bytes,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: fixed_now(),
        expires_at: fixed_now() + Duration::days(1),
        created_at: fixed_now(),
    };
    harness.db.media_assets().insert(&asset).await.unwrap();
    (asset, path)
}

pub(super) async fn seed_item(
    harness: &Harness,
    guild_id: &GuildId,
    asset: &MediaAsset,
    title: &str,
) -> MediaBoardItem {
    let item = MediaBoardItem {
        id: MediaBoardItemId::new_v4(),
        guild_id: guild_id.clone(),
        media_asset_id: asset.id,
        title: Some(title.to_owned()),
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
    harness.db.media_board().create(&item).await.unwrap();
    item
}

pub(super) fn playback_job(
    guild_id: &GuildId,
    status: JobStatus,
    asset_id: Option<MediaAssetId>,
    finished_at: Option<UtcDateTime>,
) -> PlaybackJob {
    PlaybackJob {
        id: PlaybackJobId::new_v4(),
        guild_id: guild_id.clone(),
        media_asset_id: asset_id,
        text: asset_id.is_none().then(|| "gg".to_owned()),
        show_text: false,
        author_name: Some("Léa".to_owned()),
        author_image: None,
        duration_sec: 10,
        duration_cs: Some(1000),
        source: lc_domain::enums::JobSource::Board,
        status,
        resume_offset_sec: 0,
        start_offset_cs: None,
        last_playback_state_at: None,
        submission_date: fixed_now(),
        execution_date: fixed_now(),
        scheduled_at: fixed_now(),
        started_at: None,
        finished_at,
    }
}

pub(super) async fn seed_job(harness: &Harness, job: &PlaybackJob) {
    harness.db.playback_jobs().create(job).await.unwrap();
}

/// Insère une ligne de journal d'administration, comme le middleware le fait.
async fn seed_audit(harness: &Harness, guild_id: &str, action: &str, at_offset_minutes: i64) {
    let at = lc_domain::datetime_to_ms(fixed_now() - Duration::minutes(at_offset_minutes));
    sqlx::query(
        "INSERT INTO admin_audit \
            (at, actor_method, actor_name, action, method, path, status, guild_id, client_ip) \
         VALUES (?, 'secret', 'Owner', ?, 'POST', ?, 200, ?, NULL)",
    )
    .bind(at)
    .bind(action)
    .bind(format!("/admin/api/guilds/{guild_id}/{action}"))
    .bind(guild_id)
    .execute(harness.db.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn guild_payload_exposes_board_defaults_and_playback() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let (asset, _) = seed_asset(&harness, "board.bin", MIB).await;
    seed_item(&harness, &harness.guild_id, &asset, "Chat qui tombe").await;

    seed_job(
        &harness,
        &playback_job(&harness.guild_id, JobStatus::Done, None, Some(fixed_now())),
    )
    .await;
    seed_job(
        &harness,
        &playback_job(
            &harness.guild_id,
            JobStatus::Failed,
            None,
            Some(fixed_now()),
        ),
    )
    .await;
    seed_job(
        &harness,
        &playback_job(&harness.guild_id, JobStatus::Pending, None, None),
    )
    .await;
    harness
        .db
        .guilds()
        .set_busy_until(&harness.guild_id, Some(fixed_now() + Duration::minutes(2)))
        .await
        .unwrap();

    let (status, body) = harness
        .call(Method::GET, "/overlay/guild", Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let board = &body["guild"]["mediaBoard"];
    assert_eq!(board["itemsCount"], 1);
    assert_eq!(board["usedBytes"], MIB);
    assert_eq!(board["maxBytes"], SERVER_LIMIT_MB * MIB);
    assert_eq!(board["remainingBytes"], SERVER_LIMIT_MB * MIB - MIB);
    assert_eq!(board["quotaMb"], Value::Null);
    assert_eq!(board["serverMaxBytes"], SERVER_LIMIT_MB * MIB);

    // Durée effective : défaut du serveur tant que la guilde n'a rien réglé.
    let default_duration = i64::try_from(harness.state.runtime().default_duration()).unwrap();
    assert_eq!(body["guild"]["settings"]["defaultMediaTime"], Value::Null);
    assert_eq!(
        body["guild"]["settings"]["effective"]["defaultMediaTime"],
        default_duration
    );
    assert_eq!(
        body["guild"]["settings"]["effective"]["maxMediaTime"],
        Value::Null
    );

    assert_eq!(body["guild"]["playback"]["done"], 1);
    assert_eq!(body["guild"]["playback"]["failed"], 1);
    assert_eq!(body["guild"]["playback"]["pending"], 1);
    assert_eq!(
        body["guild"]["playback"]["busyUntil"],
        iso(fixed_now() + Duration::minutes(2))
    );

    // Les valeurs propres priment sur le défaut du serveur.
    let (status, body) = harness
        .call(
            Method::PATCH,
            "/overlay/admin/settings",
            Some(&admin_token),
            Some(json!({"defaultMediaTime": 12, "maxMediaTime": 20, "boardQuotaMb": 32})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["guild"]["boardQuotaMb"], 32);

    let (status, body) = harness
        .call(Method::GET, "/overlay/guild", Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["guild"]["settings"]["defaultMediaTime"], 12);
    assert_eq!(
        body["guild"]["settings"]["effective"]["defaultMediaTime"],
        12
    );
    assert_eq!(body["guild"]["settings"]["maxMediaTime"], 20);
    assert_eq!(body["guild"]["settings"]["effective"]["maxMediaTime"], 20);
    assert_eq!(body["guild"]["mediaBoard"]["quotaMb"], 32);
    assert_eq!(body["guild"]["mediaBoard"]["maxBytes"], 32 * MIB);
    // La limite du serveur reste exposée même quand la guilde la réduit.
    assert_eq!(
        body["guild"]["mediaBoard"]["serverMaxBytes"],
        SERVER_LIMIT_MB * MIB
    );
}

#[tokio::test]
async fn stale_settings_version_is_rejected_instead_of_overwriting() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);

    let (status, body) = harness
        .call(Method::GET, "/overlay/guild", Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let version = body["guild"]["settingsVersion"]
        .as_str()
        .expect("settingsVersion is missing")
        .to_string();
    assert!(!version.is_empty());

    let (status, body) = harness
        .call(
            Method::PATCH,
            "/overlay/admin/settings",
            Some(&admin_token),
            Some(json!({
                "name": "GG Squad",
                "expectedSettingsVersion": version,
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(body["guild"]["settingsVersion"], version);

    // A second board still holding the first version must be refused.
    let (status, body) = harness
        .call(
            Method::PATCH,
            "/overlay/admin/settings",
            Some(&admin_token),
            Some(json!({
                "name": "Écrasement",
                "expectedSettingsVersion": version,
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "settings_conflict");

    let (status, body) = harness
        .call(Method::GET, "/overlay/guild", Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["guild"]["name"], "GG Squad");
}

#[tokio::test]
async fn concurrent_settings_writes_cannot_both_pass_the_version_check() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);

    let (status, body) = harness
        .call(Method::GET, "/overlay/guild", Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let version = body["guild"]["settingsVersion"]
        .as_str()
        .expect("settingsVersion is missing")
        .to_string();

    let first = harness.call(
        Method::PATCH,
        "/overlay/admin/settings",
        Some(&admin_token),
        Some(json!({
            "name": "Premier écrivain",
            "expectedSettingsVersion": version,
        })),
    );
    let second = harness.call(
        Method::PATCH,
        "/overlay/admin/settings",
        Some(&admin_token),
        Some(json!({
            "name": "Second écrivain",
            "expectedSettingsVersion": version,
        })),
    );
    let ((first_status, first_body), (second_status, second_body)) = tokio::join!(first, second);

    let mut statuses = [first_status, second_status];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::CONFLICT],
        "{first_body} {second_body}"
    );

    let (status, body) = harness
        .call(Method::GET, "/overlay/guild", Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let saved = body["guild"]["name"].as_str().unwrap_or_default();
    assert!(
        saved == "Premier écrivain" || saved == "Second écrivain",
        "unexpected saved name: {saved}"
    );
}

#[tokio::test]
async fn board_quota_is_manageable_and_bounded_by_the_server_limit() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);

    let (status, body) = harness
        .call(
            Method::PATCH,
            "/overlay/admin/settings",
            Some(&admin_token),
            Some(json!({"boardQuotaMb": 32})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["guild"]["boardQuotaMb"], 32);
    assert_eq!(
        harness
            .db
            .guilds()
            .board_quota_mb(&harness.guild_id)
            .await
            .unwrap(),
        Some(32)
    );

    // `null` revient au quota du serveur.
    let (status, body) = harness
        .call(
            Method::PATCH,
            "/overlay/admin/settings",
            Some(&admin_token),
            Some(json!({"boardQuotaMb": null})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["guild"]["boardQuotaMb"], Value::Null);

    // Bornes : positif, entier, jamais au-dessus de la limite du serveur.
    for payload in [
        json!({"boardQuotaMb": 0}),
        json!({"boardQuotaMb": -3}),
        json!({"boardQuotaMb": "32"}),
        json!({"boardQuotaMb": 1.5}),
    ] {
        let (status, body) = harness
            .call(
                Method::PATCH,
                "/overlay/admin/settings",
                Some(&admin_token),
                Some(payload.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload} → {body}");
        assert_eq!(body["error"], "invalid_payload");
    }
    let (status, body) = harness
        .call(
            Method::PATCH,
            "/overlay/admin/settings",
            Some(&admin_token),
            Some(json!({"boardQuotaMb": SERVER_LIMIT_MB + 1})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_board_quota");

    // La limite du serveur elle-même reste acceptée.
    let (status, body) = harness
        .call(
            Method::PATCH,
            "/overlay/admin/settings",
            Some(&admin_token),
            Some(json!({"boardQuotaMb": SERVER_LIMIT_MB})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["guild"]["boardQuotaMb"], SERVER_LIMIT_MB);
}

#[tokio::test]
async fn clear_board_matches_the_name_and_removes_items_files_and_playback() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let (asset, asset_path) = seed_asset(&harness, "board.bin", 4096).await;
    let item = seed_item(&harness, &harness.guild_id, &asset, "Chat qui tombe").await;

    // Une lecture en cours (job texte : aucun média ne la retient) et un verrou.
    let playing = playback_job(&harness.guild_id, JobStatus::Playing, None, None);
    seed_job(&harness, &playing).await;
    harness
        .db
        .guilds()
        .set_busy_until(&harness.guild_id, Some(fixed_now() + Duration::minutes(1)))
        .await
        .unwrap();

    // Une autre guilde garde son board.
    let elsewhere = harness.second_guild("Autre guilde").await;
    let (other_asset, other_path) = seed_asset(&harness, "other.bin", 2048).await;
    let other_item = seed_item(&harness, &elsewhere, &other_asset, "Ailleurs").await;

    // Confirmation absente ou fausse.
    for payload in [
        json!({}),
        json!({"confirm": "autre"}),
        json!({"confirm": " Les Sardines "}),
    ] {
        let (status, body) = harness
            .call(
                Method::POST,
                "/overlay/admin/media-board/clear",
                Some(&admin_token),
                Some(payload.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload} → {body}");
        assert_eq!(body["error"], "confirmation_mismatch");
    }
    assert_eq!(
        harness
            .db
            .media_board()
            .list_by_guild(&harness.guild_id)
            .await
            .unwrap()
            .len(),
        1
    );

    let (status, body) = harness
        .call(
            Method::POST,
            "/overlay/admin/media-board/clear",
            Some(&admin_token),
            Some(json!({"confirm": "Les Sardines"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"]["mediaBoardItems"], 1);
    assert_eq!(body["deleted"]["orphanMediaAssets"], 1);
    assert_eq!(body["deleted"]["orphanMediaFileDeleteErrors"], 0);
    assert_eq!(body["stop"]["releasedPlayingJobs"], 1);

    // Board vidé, fichier et ligne du média supprimés, lecture arrêtée.
    assert!(harness
        .db
        .media_board()
        .list_by_guild(&harness.guild_id)
        .await
        .unwrap()
        .is_empty());
    assert!(!asset_path.exists(), "fichier du média supprimé");
    assert!(harness
        .db
        .media_assets()
        .get(asset.id)
        .await
        .unwrap()
        .is_none());
    assert!(harness
        .db
        .media_board()
        .get(item.id)
        .await
        .unwrap()
        .is_none());
    let stopped = harness
        .db
        .playback_jobs()
        .get(playing.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.status, JobStatus::Done);
    assert!(stopped.finished_at.is_some());
    assert_eq!(
        harness
            .db
            .guilds()
            .get(&harness.guild_id)
            .await
            .unwrap()
            .unwrap()
            .busy_until,
        None
    );

    // L'autre guilde n'a pas bougé.
    assert!(other_path.exists());
    assert_eq!(
        harness
            .db
            .media_board()
            .get(other_item.id)
            .await
            .unwrap()
            .map(|item| item.guild_id),
        Some(elsewhere)
    );

    // Le board vide est bien celui servi à l'overlay.
    let (status, body) = harness
        .call(
            Method::GET,
            "/overlay/media-board/items",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().map(Vec::len), Some(0));
}

#[tokio::test]
async fn board_admin_routes_are_reserved_to_manage_settings() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let member = harness
        .invite_and_join(&token(&admin), "member", "Léa")
        .await;
    let member_token = token(&member);

    for (method, uri, payload) in [
        (
            Method::PATCH,
            "/overlay/admin/settings",
            Some(json!({"boardQuotaMb": 16})),
        ),
        (
            Method::POST,
            "/overlay/admin/media-board/clear",
            Some(json!({"confirm": "Les Sardines"})),
        ),
        (Method::GET, "/overlay/admin/audit", None),
    ] {
        let (status, body) = harness
            .call(method, uri, Some(&member_token), payload)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri} → {body}");
        assert_eq!(body["error"], "forbidden");
    }
}

#[tokio::test]
async fn audit_lists_only_the_guild_newest_first_and_is_bounded() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let elsewhere = harness.second_guild("Autre guilde").await;

    seed_audit(&harness, harness.guild_id.as_str(), "guild.settings", 30).await;
    seed_audit(&harness, harness.guild_id.as_str(), "guild.board_clear", 20).await;
    seed_audit(&harness, harness.guild_id.as_str(), "guild.purge", 10).await;
    seed_audit(&harness, elsewhere.as_str(), "guild.settings", 5).await;

    let (status, body) = harness
        .call(
            Method::GET,
            "/overlay/admin/audit?limit=2",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 2);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    // Du plus récent au plus ancien.
    assert_eq!(items[0]["action"], "guild.purge");
    assert_eq!(items[1]["action"], "guild.board_clear");
    for item in items {
        assert_eq!(item["guildId"], harness.guild_id.as_str());
    }

    // La limite est bornée : 0 → 1, au-delà du maximum → tout ce qui existe.
    let (status, body) = harness
        .call(
            Method::GET,
            "/overlay/admin/audit?limit=0",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 1);

    let (status, body) = harness
        .call(
            Method::GET,
            "/overlay/admin/audit?limit=10000",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 3);
    for item in body["items"].as_array().unwrap() {
        assert_eq!(item["guildId"], harness.guild_id.as_str());
    }

    let (status, body) = harness
        .call(
            Method::GET,
            "/overlay/admin/audit?limit=abc",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_limit");

    // Par défaut : 50 entrées au plus.
    let (status, body) = harness
        .call(
            Method::GET,
            "/overlay/admin/audit",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 3);
}

#[tokio::test]
async fn queue_origin_and_history_are_guild_bounded() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let (asset, _) = seed_asset(&harness, "queued.bin", 1024).await;
    seed_item(&harness, &harness.guild_id, &asset, "Chat qui tombe").await;
    // Un média joué une fois (ou ingéré par un client) : l'asset existe mais
    // aucun item de board ne lui donne de titre, seul `source_title` en porte un.
    let (once_asset, _) = seed_asset(&harness, "played-once.bin", 2048).await;
    sqlx::query("UPDATE media_assets SET source_title = ? WHERE id = ?")
        .bind("Vidéo vue une fois")
        .bind(once_asset.id.to_string())
        .execute(harness.db.pool())
        .await
        .unwrap();

    // Un média joué une fois, un média du board et un job direct (texte seul) :
    // l'ordre affiché est celui de la file (`queue_position`, attribuée à la
    // création), pas celui des dates de soumission.
    let mut once_job = playback_job(
        &harness.guild_id,
        JobStatus::Pending,
        Some(once_asset.id),
        None,
    );
    once_job.submission_date = fixed_now() - Duration::seconds(2);
    seed_job(&harness, &once_job).await;
    let mut board_job = playback_job(&harness.guild_id, JobStatus::Pending, Some(asset.id), None);
    board_job.submission_date = fixed_now() - Duration::seconds(1);
    seed_job(&harness, &board_job).await;
    let direct_job = playback_job(&harness.guild_id, JobStatus::Pending, None, None);
    seed_job(&harness, &direct_job).await;

    // Historique : un média joué une fois (le plus récent), un terminé du
    // board et un échec direct, plus une autre guilde.
    let once_done = playback_job(
        &harness.guild_id,
        JobStatus::Done,
        Some(once_asset.id),
        Some(fixed_now() - Duration::seconds(30)),
    );
    seed_job(&harness, &once_done).await;
    let done = playback_job(
        &harness.guild_id,
        JobStatus::Done,
        Some(asset.id),
        Some(fixed_now() - Duration::minutes(1)),
    );
    seed_job(&harness, &done).await;
    let failed = playback_job(
        &harness.guild_id,
        JobStatus::Failed,
        None,
        Some(fixed_now() - Duration::minutes(5)),
    );
    seed_job(&harness, &failed).await;
    let elsewhere = harness.second_guild("Autre guilde").await;
    seed_job(
        &harness,
        &playback_job(&elsewhere, JobStatus::Done, None, Some(fixed_now())),
    )
    .await;

    let (status, body) = harness
        .call(Method::GET, "/overlay/queue", Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending = body["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 3);
    let origins: Vec<&str> = pending
        .iter()
        .map(|job| job["origin"].as_str().unwrap())
        .collect();
    assert_eq!(origins, vec!["once", "board", "direct"]);
    // Un média sans item de board garde ses détails, sans titre de board.
    let once = &pending[0];
    assert_eq!(once["mediaAssetId"], once_asset.id.to_string());
    assert!(once["title"].is_null());
    assert_eq!(once["sourceTitle"], "Vidéo vue une fois");
    assert_eq!(once["media"]["kind"], "video");
    assert_eq!(once["durationSec"], 10);
    assert_eq!(once["durationCs"], 1000);
    assert_eq!(once["media"]["durationSec"], 10);
    assert_eq!(once["media"]["durationCs"], 1000);
    assert_eq!(once["media"]["width"], 1280);
    assert_eq!(once["media"]["height"], 720);
    assert_eq!(once["media"]["isVertical"], false);
    assert_eq!(once["media"]["sizeBytes"], 2048);
    assert_eq!(
        once["media"]["sourceUrl"],
        "https://example.test/played-once.bin"
    );
    // Un job direct (texte) n'a ni média ni source.
    assert!(pending[2]["media"].is_null());
    assert!(pending[2]["sourceTitle"].is_null());

    let (status, body) = harness
        .call(
            Method::GET,
            "/overlay/queue/history?limit=30",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 3);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items[0]["status"], "done");
    assert_eq!(items[0]["origin"], "once");
    assert!(items[0]["title"].is_null());
    assert_eq!(items[0]["sourceTitle"], "Vidéo vue une fois");
    assert_eq!(items[0]["media"]["sizeBytes"], 2048);
    assert_eq!(items[0]["media"]["durationCs"], 1000);
    assert_eq!(
        items[0]["finishedAt"],
        iso(fixed_now() - Duration::seconds(30))
    );
    assert_eq!(items[1]["status"], "done");
    assert_eq!(items[1]["title"], "Chat qui tombe");
    assert_eq!(items[1]["authorName"], "Léa");
    assert_eq!(items[1]["origin"], "board");
    assert!(items[1]["sourceTitle"].is_null());
    assert_eq!(items[1]["media"]["kind"], "video");
    assert_eq!(
        items[1]["finishedAt"],
        iso(fixed_now() - Duration::minutes(1))
    );
    assert_eq!(items[2]["status"], "failed");
    assert_eq!(items[2]["origin"], "direct");
    assert!(items[2]["media"].is_null());

    let (status, body) = harness
        .call(
            Method::GET,
            "/overlay/queue/history?limit=1",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 1);
    assert_eq!(body["items"][0]["status"], "done");
    assert_eq!(body["items"][0]["origin"], "once");

    let (status, body) = harness
        .call(
            Method::GET,
            "/overlay/queue/history?limit=nope",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_limit");

    // Sans le droit `viewQueue`, les deux routes refusent (invité sans droit).
    let guest = harness.invite_and_join(&admin_token, "guest", "Max").await;
    let mut rights = harness.state.rights.snapshot();
    rights.set_override(
        Surface::Overlay,
        Action::ViewQueue,
        RightsRole::Guest,
        false,
    );
    harness.state.rights.replace(rights);
    for uri in ["/overlay/queue", "/overlay/queue/history"] {
        let (status, body) = harness
            .call(Method::GET, uri, Some(&token(&guest)), None)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri} → {body}");
        assert_eq!(body["error"], "forbidden");
    }
}

/// La file expose la durée exacte du job en cours et de son média : l'admin
/// cale sa barre et son refresh de fin de file sur `durationCs`, pas sur la
/// seconde arrondie.
#[tokio::test]
async fn queue_payload_exposes_exact_centiseconds() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let (asset, _) = seed_asset(&harness, "exact.bin", 1024).await;
    sqlx::query("UPDATE media_assets SET duration_sec = 7, duration_cs = 640 WHERE id = ?")
        .bind(asset.id.to_string())
        .execute(harness.db.pool())
        .await
        .unwrap();
    let mut job = playback_job(&harness.guild_id, JobStatus::Playing, Some(asset.id), None);
    job.duration_sec = 7;
    job.duration_cs = Some(640);
    seed_job(&harness, &job).await;

    let (status, body) = harness
        .call(Method::GET, "/overlay/queue", Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let playing = &body["playing"];
    assert_eq!(playing["id"], job.id.to_canonical());
    assert_eq!(playing["durationSec"], 7);
    assert_eq!(playing["durationCs"], 640);
    assert_eq!(playing["media"]["durationSec"], 7);
    assert_eq!(playing["media"]["durationCs"], 640);
}

/// Un retrait de file n'est pas un échec de lecture : la route le passe
/// `FAILED` (seule transition admise) mais le marque `removedAt`/`removedBy`,
/// et l'historique le dit — un vrai échec reste sans marqueur.
#[tokio::test]
async fn un_retrait_de_file_est_marque_dans_l_historique() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let (asset, _) = seed_asset(&harness, "retire.bin", 1024).await;

    let removed = playback_job(&harness.guild_id, JobStatus::Pending, Some(asset.id), None);
    seed_job(&harness, &removed).await;
    let kept = playback_job(&harness.guild_id, JobStatus::Pending, None, None);
    seed_job(&harness, &kept).await;
    // Un échec de lecture antérieur, sans retrait : il doit rester un échec.
    let failed = playback_job(
        &harness.guild_id,
        JobStatus::Failed,
        None,
        Some(fixed_now() - Duration::minutes(2)),
    );
    seed_job(&harness, &failed).await;

    let (status, body) = harness
        .call(
            Method::DELETE,
            &format!("/overlay/queue/{}", removed.id.to_canonical()),
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["removed"], true);

    // Seul le job visé quitte la file.
    let (status, body) = harness
        .call(Method::GET, "/overlay/queue", Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending = body["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["id"], kept.id.to_canonical());

    let (status, body) = harness
        .call(
            Method::GET,
            "/overlay/queue/history?limit=30",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);

    // Le retrait, le plus récent, porte le marqueur ; le statut reste `failed`
    // (la base n'a pas d'autre transition vers un état terminal).
    let head = &items[0];
    assert_eq!(head["id"], removed.id.to_canonical());
    assert_eq!(head["status"], "failed");
    assert_eq!(head["removedBy"], "Alice");
    assert_eq!(
        head["removedAt"], head["finishedAt"],
        "le retrait est daté à la fin du job : {head}"
    );
    assert!(head["removedAt"].as_str().is_some(), "{head}");

    // Un échec de lecture n'a pas de marqueur : l'overlay doit encore dire
    // « Échec ».
    let tail = &items[1];
    assert_eq!(tail["id"], failed.id.to_canonical());
    assert!(tail["removedAt"].is_null(), "{tail}");
    assert!(tail["removedBy"].is_null(), "{tail}");
}

#[tokio::test]
async fn guild_reorders_pending_queue() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let first = playback_job(&harness.guild_id, JobStatus::Pending, None, None);
    let mut second = playback_job(&harness.guild_id, JobStatus::Pending, None, None);
    second.submission_date = fixed_now() + Duration::seconds(1);
    seed_job(&harness, &first).await;
    seed_job(&harness, &second).await;

    let queue_ids = |body: &Value| -> Vec<String> {
        body["pending"]
            .as_array()
            .unwrap()
            .iter()
            .map(|job| job["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let (status, body) = harness
        .call(Method::GET, "/overlay/queue", Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        queue_ids(&body),
        vec![first.id.to_canonical(), second.id.to_canonical()]
    );

    // L'ordre envoyé remplace l'ordre d'arrivée.
    let (status, body) = harness
        .call(
            Method::POST,
            "/overlay/queue/reorder",
            Some(&admin_token),
            Some(json!({"jobIds": [second.id.to_canonical(), first.id.to_canonical()]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["reordered"], true);
    assert_eq!(body["count"], 2);

    let (_, body) = harness
        .call(Method::GET, "/overlay/queue", Some(&admin_token), None)
        .await;
    assert_eq!(
        queue_ids(&body),
        vec![second.id.to_canonical(), first.id.to_canonical()]
    );

    // File modifiée depuis la lecture : une liste incomplète est refusée.
    let (status, body) = harness
        .call(
            Method::POST,
            "/overlay/queue/reorder",
            Some(&admin_token),
            Some(json!({"jobIds": [first.id.to_canonical()]})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "stale_queue");

    // Un job retiré entre-temps est refusé de la même façon.
    let (status, body) = harness
        .call(
            Method::POST,
            "/overlay/queue/reorder",
            Some(&admin_token),
            Some(json!({"jobIds": [
                PlaybackJobId::new_v4().to_canonical(),
                first.id.to_canonical(),
            ]})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "stale_queue");

    // Un identifiant syntaxiquement invalide est une erreur de requête.
    let (status, body) = harness
        .call(
            Method::POST,
            "/overlay/queue/reorder",
            Some(&admin_token),
            Some(json!({"jobIds": ["pas-un-uuid"]})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_job_id");

    // Sans `moderateQueue`, la route est fermée.
    let guest = harness.invite_and_join(&admin_token, "guest", "Max").await;
    let mut rights = harness.state.rights.snapshot();
    rights.set_override(
        Surface::Overlay,
        Action::ModerateQueue,
        RightsRole::Guest,
        false,
    );
    harness.state.rights.replace(rights);
    let (status, body) = harness
        .call(
            Method::POST,
            "/overlay/queue/reorder",
            Some(&token(&guest)),
            Some(json!({"jobIds": [first.id.to_canonical(), second.id.to_canonical()]})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");

    // Aucun refus n'a modifié l'ordre.
    let (_, body) = harness
        .call(Method::GET, "/overlay/queue", Some(&admin_token), None)
        .await;
    assert_eq!(
        queue_ids(&body),
        vec![second.id.to_canonical(), first.id.to_canonical()]
    );
}

#[tokio::test]
async fn guild_hides_board_and_playback_without_rights() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let member = harness
        .invite_and_join(&token(&admin), "member", "Léa")
        .await;

    let mut rights = harness.state.rights.snapshot();
    rights.set_override(
        Surface::Overlay,
        Action::ViewBoard,
        RightsRole::Member,
        false,
    );
    rights.set_override(
        Surface::Overlay,
        Action::ViewQueue,
        RightsRole::Member,
        false,
    );
    harness.state.rights.replace(rights);

    let (status, body) = harness
        .call(Method::GET, "/overlay/guild", Some(&token(&member)), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["guild"]["mediaBoard"], Value::Null);
    assert_eq!(body["guild"]["playback"], Value::Null);
    assert_eq!(body["permissions"]["viewBoard"], false);
    assert_eq!(body["permissions"]["viewQueue"], false);

    // L'administrateur garde les deux blocs (les cellules admin sont figées).
    let (status, body) = harness
        .call(Method::GET, "/overlay/guild", Some(&token(&admin)), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["guild"]["mediaBoard"].is_object());
    assert!(body["guild"]["playback"].is_object());
}

#[tokio::test]
async fn clearing_the_board_broadcasts_an_admin_changed_event() {
    let mut harness = Harness::new().await;
    let hub = Arc::new(RecordingAdminHub::default());
    harness.state = harness
        .state
        .clone()
        .with_admin_hub(hub.clone() as Arc<dyn AdminHub>);
    harness.app = crate::app::router(harness.state.clone());

    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let (status, body) = harness
        .call(
            Method::POST,
            "/overlay/admin/media-board/clear",
            Some(&admin_token),
            Some(json!({ "confirm": "Les Sardines" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let broadcasts = hub.broadcasts();
    assert!(
        broadcasts.iter().any(|(guild_id, message)| {
            *guild_id == harness.guild_id
                && matches!(
                    message,
                    ServerMessage::AdminChanged(payload)
                        if payload.kind == AdminChangeKind::Audit
                )
        }),
        "attendu un admin.changed(Audit) pour la guilde, reçu {broadcasts:?}"
    );
}

#[tokio::test]
async fn member_with_manage_members_cannot_change_roles() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let member = harness.invite_and_join(&admin_token, "member", "Bob").await;
    let member_token = token(&member);
    let member_id = member["memberId"].as_str().expect("memberId").to_owned();

    // Un admin a explicitement accordé `manageMembers` au rôle member.
    let mut rights = harness.state.rights.snapshot();
    rights.set_override(
        Surface::Overlay,
        Action::ManageMembers,
        RightsRole::Member,
        true,
    );
    harness.state.rights.replace(rights);

    let (status, guild) = harness
        .call(Method::GET, "/overlay/guild", Some(&member_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{guild}");
    assert_eq!(guild["permissions"]["manageMembers"], true);

    // Malgré ce droit, Bob ne peut pas s'auto-promouvoir admin.
    let (status, body) = harness
        .call(
            Method::PATCH,
            &format!("/overlay/admin/members/{member_id}"),
            Some(&member_token),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");

    let (_, guild) = harness
        .call(Method::GET, "/overlay/guild", Some(&member_token), None)
        .await;
    assert_eq!(guild["member"]["role"], "member");

    // L'admin, lui, garde la main : la promotion contrôlée fonctionne.
    let (status, body) = harness
        .call(
            Method::PATCH,
            &format!("/overlay/admin/members/{member_id}"),
            Some(&admin_token),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["member"]["role"], "admin");
}

#[tokio::test]
async fn member_with_manage_invites_cannot_create_admin_invite() {
    let harness = Harness::new().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let member = harness.invite_and_join(&admin_token, "member", "Bob").await;
    let member_token = token(&member);

    let mut rights = harness.state.rights.snapshot();
    rights.set_override(
        Surface::Overlay,
        Action::ManageInvites,
        RightsRole::Member,
        true,
    );
    harness.state.rights.replace(rights);

    // Une invitation role=admin est une promotion déguisée.
    let (status, body) = harness
        .call(
            Method::POST,
            "/overlay/admin/invites",
            Some(&member_token),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");

    // Les invitations non privilégiées restent permises au membre.
    let (status, body) = harness
        .call(
            Method::POST,
            "/overlay/admin/invites",
            Some(&member_token),
            Some(json!({ "role": "member" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["invite"]["role"], "member");

    // L'admin peut toujours créer une invitation admin.
    let (status, body) = harness
        .call(
            Method::POST,
            "/overlay/admin/invites",
            Some(&admin_token),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["invite"]["role"], "admin");
}

/// Harness whose guild broadcasts are recorded.
async fn harness_with_hub() -> (Harness, Arc<RecordingAdminHub>) {
    let mut harness = Harness::new().await;
    let hub = Arc::new(RecordingAdminHub::default());
    harness.state = harness
        .state
        .clone()
        .with_admin_hub(hub.clone() as Arc<dyn AdminHub>);
    harness.app = crate::app::router(harness.state.clone());
    (harness, hub)
}

fn board_uri(job: &PlaybackJob) -> String {
    format!("/overlay/queue/{}/board", job.id.to_canonical())
}

/// A media played once is not on the board: the history offers to add it. The
/// route pins the job's asset as a new item (source title, the job's start
/// offset, the caller as author), tells the guild, and a second call only
/// reports the existing item.
#[tokio::test]
async fn a_played_once_media_is_added_to_the_board_from_the_history() {
    let (harness, hub) = harness_with_hub().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let (asset, _) = seed_asset(&harness, "once.bin", 2048).await;
    sqlx::query("UPDATE media_assets SET source_title = 'Clip du soir' WHERE id = ?")
        .bind(asset.id.to_string())
        .execute(harness.db.pool())
        .await
        .unwrap();
    let mut job = playback_job(
        &harness.guild_id,
        JobStatus::Done,
        Some(asset.id),
        Some(fixed_now() - Duration::minutes(1)),
    );
    job.start_offset_cs = Some(2_700);
    seed_job(&harness, &job).await;

    // Before: the history says the media is addable.
    let (_, body) = harness
        .call(
            Method::GET,
            "/overlay/queue/history",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(body["items"][0]["origin"], "once");
    assert_eq!(body["items"][0]["media"]["ready"], true);

    let (status, body) = harness
        .call(Method::POST, &board_uri(&job), Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["added"], true);

    let item = harness
        .db
        .media_board()
        .get_by_guild_and_asset(&harness.guild_id, asset.id)
        .await
        .unwrap()
        .expect("board item");
    assert_eq!(body["itemId"], item.id.to_canonical());
    assert_eq!(item.title.as_deref(), Some("Clip du soir"));
    assert_eq!(item.message, None);
    assert_eq!(item.start_offset_cs, Some(2_700));
    assert_eq!(item.created_by_name.as_deref(), Some("Alice"));
    // Pinned: the cache purge must not take the media of a board item.
    let pinned = harness
        .db
        .media_assets()
        .get(asset.id)
        .await
        .unwrap()
        .unwrap();
    assert!(pinned.expires_at > fixed_now() + Duration::days(365));

    let added: Vec<String> = hub
        .broadcasts()
        .into_iter()
        .filter_map(|(guild_id, message)| match message {
            ServerMessage::BoardChanged(payload)
                if guild_id == harness.guild_id
                    && payload.change == lc_protocol::BoardChange::Added =>
            {
                Some(payload.item_id)
            }
            _ => None,
        })
        .collect();
    assert_eq!(added, vec![item.id.to_canonical()]);

    // After: the same history row now comes from the board.
    let (_, body) = harness
        .call(
            Method::GET,
            "/overlay/queue/history",
            Some(&admin_token),
            None,
        )
        .await;
    assert_eq!(body["items"][0]["origin"], "board");

    // A second click adds nothing and announces nothing.
    let (status, body) = harness
        .call(Method::POST, &board_uri(&job), Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["added"], false);
    assert_eq!(body["itemId"], item.id.to_canonical());
    let board_events = hub
        .broadcasts()
        .into_iter()
        .filter(|(_, message)| matches!(message, ServerMessage::BoardChanged(_)))
        .count();
    assert_eq!(board_events, 1);
}

/// What the route refuses: a job of another guild or an unknown one, a job
/// without a usable media, and a caller who may not add media.
#[tokio::test]
async fn adding_a_history_media_to_the_board_is_guarded() {
    let (harness, hub) = harness_with_hub().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    let finished = Some(fixed_now() - Duration::minutes(1));

    // Another guild's job, even with a ready media.
    let elsewhere = harness.second_guild("Autre guilde").await;
    let (foreign_asset, _) = seed_asset(&harness, "foreign.bin", 1024).await;
    let foreign = playback_job(
        &elsewhere,
        JobStatus::Done,
        Some(foreign_asset.id),
        finished,
    );
    seed_job(&harness, &foreign).await;
    let unknown = playback_job(&harness.guild_id, JobStatus::Done, None, finished);
    for uri in [
        board_uri(&foreign),
        board_uri(&unknown),
        "/overlay/queue/not-a-job/board".to_owned(),
    ] {
        let (status, body) = harness
            .call(Method::POST, &uri, Some(&admin_token), None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["error"], "job_not_found", "{uri}: {body}");
    }

    // A text job has no media; a failed media cannot be shown on the board.
    let direct = playback_job(&harness.guild_id, JobStatus::Done, None, finished);
    seed_job(&harness, &direct).await;
    let (broken_asset, _) = seed_asset(&harness, "broken.bin", 1024).await;
    sqlx::query("UPDATE media_assets SET status = 'FAILED' WHERE id = ?")
        .bind(broken_asset.id.to_string())
        .execute(harness.db.pool())
        .await
        .unwrap();
    let broken = playback_job(
        &harness.guild_id,
        JobStatus::Failed,
        Some(broken_asset.id),
        finished,
    );
    seed_job(&harness, &broken).await;
    for job in [&direct, &broken] {
        let (status, body) = harness
            .call(Method::POST, &board_uri(job), Some(&admin_token), None)
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "media_unavailable", "{body}");
    }
    // The history tells the board not to offer the failed media.
    let (_, body) = harness
        .call(
            Method::GET,
            "/overlay/queue/history",
            Some(&admin_token),
            None,
        )
        .await;
    let broken_row = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == broken.id.to_canonical())
        .expect("broken row");
    assert_eq!(broken_row["media"]["ready"], false);

    // Without `addMedia`, a member is refused although the media is fine.
    let (asset, _) = seed_asset(&harness, "fine.bin", 1024).await;
    let job = playback_job(&harness.guild_id, JobStatus::Done, Some(asset.id), finished);
    seed_job(&harness, &job).await;
    let member = harness.invite_and_join(&admin_token, "member", "Bob").await;
    let mut rights = harness.state.rights.snapshot();
    rights.set_override(
        Surface::Overlay,
        Action::AddMedia,
        RightsRole::Member,
        false,
    );
    harness.state.rights.replace(rights);
    let (status, body) = harness
        .call(Method::POST, &board_uri(&job), Some(&token(&member)), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");

    // Nothing reached a board, and nobody was told otherwise.
    for asset_id in [foreign_asset.id, broken_asset.id, asset.id] {
        for guild_id in [&harness.guild_id, &elsewhere] {
            let item = harness
                .db
                .media_board()
                .get_by_guild_and_asset(guild_id, asset_id)
                .await
                .unwrap();
            assert!(item.is_none());
        }
    }
    assert!(hub
        .broadcasts()
        .iter()
        .all(|(_, message)| !matches!(message, ServerMessage::BoardChanged(_))));
}

/// The board quota applies as for any other addition: the refusal carries the
/// sentence shown to the member and nothing is added.
#[tokio::test]
async fn a_history_media_over_the_board_quota_is_refused() {
    let (harness, _hub) = harness_with_hub().await;
    let admin = harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await;
    let admin_token = token(&admin);
    sqlx::query("UPDATE guilds SET board_quota_mb = 1 WHERE id = ?")
        .bind(harness.guild_id.as_str())
        .execute(harness.db.pool())
        .await
        .unwrap();
    let (asset, _) = seed_asset(&harness, "big.bin", 2 * MIB).await;
    let job = playback_job(
        &harness.guild_id,
        JobStatus::Done,
        Some(asset.id),
        Some(fixed_now()),
    );
    seed_job(&harness, &job).await;

    let (status, body) = harness
        .call(Method::POST, &board_uri(&job), Some(&admin_token), None)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "media_ingestion_failed");
    assert_eq!(
        body["message"],
        "la board de la guilde dépasserait la limite de 1 Mo"
    );
    let item = harness
        .db
        .media_board()
        .get_by_guild_and_asset(&harness.guild_id, asset.id)
        .await
        .unwrap();
    assert!(item.is_none());
}
