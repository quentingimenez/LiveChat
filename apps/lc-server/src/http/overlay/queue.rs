//! File d'attente d'une guilde, vue et modérée depuis l'overlay.
//!
//! | Méthode | Chemin | Droit |
//! |---------|--------|-------|
//! | `GET` | `/overlay/queue` | tout membre (`ViewQueue`) |
//! | `GET` | `/overlay/queue/history` | tout membre (`ViewQueue`) |
//! | `POST` | `/overlay/queue/reorder` | admin (`ModerateQueue`) |
//! | `DELETE` | `/overlay/queue/{jobId}` | admin (`ModerateQueue`) |
//! | `POST` | `/overlay/queue/{jobId}/board` | `AddMedia`, session non invitée |
//! | `DELETE` | `/overlay/queue` | admin (`ModerateQueue`) |
//!
//! La file est lue dans l'ordre explicite `queue_position ASC`, départagé par
//! `submission_date ASC` puis `id ASC`, le job `PLAYING` en tête : un média
//! n'interrompt jamais la lecture en cours, il passe derrière elle. Le
//! réordonnancement ne touche que les jobs `PENDING` et exige la liste
//! complète de la file : un client qui envoie un ordre périmé reçoit
//! `409 stale_queue` et recharge.
//!
//! L'`origin` d'un job dit d'où il vient : `board` (item de board), `once`
//! (média joué une fois ou ingéré par un client, donc sans item de board) ou
//! `direct` (texte seul). Un job sans item de board n'a pas de `title` : le
//! payload porte `sourceTitle` et un objet `media` (format, dimensions,
//! taille, source) pour que l'historique reste lisible.
//!
//! A history row also carries `thumbnail`: the picture of the media it played
//! (`{url, width, height, version}`, or `null`). It is the cover of a video or
//! of an audio, or the image itself. The URL is a board-namespace signed URL
//! (see [`super::media_board::get_media`]): that route serves it to a member
//! who may read the queue, because a job of the guild played the media (see
//! [`history_picture_exists`]) — the media need not be on the board. The queue
//! itself carries no `thumbnail`: its payload is shared with the admin
//! console, which has no overlay client to sign a URL for.
//!
//! Retirer un job en attente le passe `FAILED` : c'est la seule transition
//! `PENDING → terminal` admise par la machine d'état
//! (`JobStatus::can_transition_to`). Le retrait est en plus marqué par
//! `removed_at`/`removed_by` (migration 0024) : sans ce marqueur, la base et
//! l'historique ne savaient pas distinguer un média retiré volontairement d'un
//! média qui n'a pas pu jouer, et l'overlay affichait « Échec » dans les deux
//! cas. Un `FAILED` sans `removed_at` reste un vrai échec de lecture.
//! Le job en cours ne se retire pas ici : il s'arrête par `stop.request` (WS),
//! qui libère proprement la lecture.
//!
//! `POST /overlay/queue/{jobId}/board` adds the media of a job to the board:
//! the history offers it for a media played once (`origin: "once"`). No
//! download happens, the job's asset becomes a board item through
//! [`super::media_board::complete_board_item_with_offset`], so deduplication,
//! quota, pinning and author follow the usual rules. `media.ready` in the job
//! payload tells the board whether the asset can still be added (a purged
//! asset has no `media` at all). Answer `200 {added, itemId}` (`added:false`
//! when the media was already on the board); `404 job_not_found`, `409
//! media_unavailable`, `422 media_ingestion_failed` (+ `message`, board full).

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::Json;
use lc_db::Db;
use lc_domain::{GuildId, MediaAssetId, MediaKind, MediaStatus, Permission, PlaybackJobId};
use lc_protocol::{BoardChange, BoardChangedPayload, ServerMessage};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::sqlite::SqliteRow;
use sqlx::Row as _;

use crate::app::AppState;
use crate::http::error::ApiError;

use super::auth::AuthedOverlayClient;
use super::guild::require;
use super::media_board::{
    complete_board_item_with_offset, ensure_writable, IngestionFailure, ItemTitle,
};
use super::{audit as overlay_audit, db, db_failure, json_response, now};

/// Nombre maximal de jobs renvoyés (garde-fou d'affichage).
const QUEUE_LIMIT: i64 = 200;
/// Taille de page par défaut de l'historique.
const HISTORY_DEFAULT_LIMIT: i64 = 30;
/// Taille de page maximale de l'historique.
const HISTORY_MAX_LIMIT: i64 = 100;

/// Date ISO 8601 à partir de millisecondes epoch, ou `null`.
fn iso_ms(millis: Option<i64>) -> Value {
    millis
        .and_then(lc_domain::ms_to_datetime)
        .map(|date| json!(lc_domain::time::to_rfc3339_millis(date)))
        .unwrap_or(Value::Null)
}

/// Colonnes communes à la file et à l'historique : le job, son média et
/// l'item de board éventuel dont il provient.
///
/// `media_board_items` est unique par `(guild_id, media_asset_id)` : la
/// jointure renvoie au plus une ligne et ne duplique jamais un job. Un média
/// joué une fois (`once`) ou ingéré par un client n'a pas d'item de board :
/// `board_item_id` et `title` sont alors `NULL`, `source_title` portant le
/// titre de la source.
const JOB_SELECT: &str = "SELECT j.id, j.status, j.text, j.author_name, \
        j.author_image, j.duration_sec, j.duration_cs, j.submission_date, j.started_at, \
        j.finished_at, j.removed_at, j.removed_by, j.media_asset_id, \
        b.id AS board_item_id, b.title AS title, \
        a.kind AS media_kind, a.status AS media_status, a.source_title, a.mime, \
        a.duration_sec AS media_duration_sec, a.duration_cs AS media_duration_cs, \
        a.width, a.height, \
        a.is_vertical, a.size_bytes, a.source_url, \
        c.id AS cover_id, c.status AS cover_status, c.width AS cover_width, \
        c.height AS cover_height, c.size_bytes AS cover_size_bytes \
   FROM playback_jobs j \
   LEFT JOIN media_assets a ON a.id = j.media_asset_id \
   LEFT JOIN media_assets c ON c.id = a.cover_asset_id \
   LEFT JOIN media_board_items b ON b.guild_id = j.guild_id \
                               AND b.media_asset_id = j.media_asset_id";

/// Origine d'un job : `board` (item de board), `once` (média joué une fois ou
/// ingéré par un client, sans item de board) ou `direct` (texte seul).
fn job_origin(media_asset_id: Option<&str>, board_item_id: Option<&str>) -> &'static str {
    if board_item_id.is_some() {
        "board"
    } else if media_asset_id.is_some() {
        "once"
    } else {
        "direct"
    }
}

/// Média d'un job, sous la même forme que le média d'un item de board, ou
/// `null` pour un job direct.
fn media_payload(row: &SqliteRow) -> Result<Value, sqlx::Error> {
    let Some(kind) = row.try_get::<Option<String>, _>("media_kind")? else {
        return Ok(Value::Null);
    };
    let is_vertical = row
        .try_get::<Option<i64>, _>("is_vertical")?
        .is_some_and(|value| value != 0);
    // Only a ready asset can be shown on a board (see `add_job_to_board`).
    let ready = row
        .try_get::<Option<String>, _>("media_status")?
        .is_some_and(|status| status == MediaStatus::Ready.as_db_str());
    Ok(json!({
        "id": row.try_get::<Option<String>, _>("media_asset_id")?,
        "kind": kind.to_ascii_lowercase(),
        "mime": row.try_get::<Option<String>, _>("mime")?,
        "durationSec": row.try_get::<Option<i64>, _>("media_duration_sec")?,
        "durationCs": row.try_get::<Option<i64>, _>("media_duration_cs")?,
        "width": row.try_get::<Option<i64>, _>("width")?,
        "height": row.try_get::<Option<i64>, _>("height")?,
        "isVertical": is_vertical,
        "sizeBytes": row.try_get::<Option<i64>, _>("size_bytes")?,
        "sourceUrl": row.try_get::<Option<String>, _>("source_url")?,
        "ready": ready,
    }))
}

/// Job de la file ou de l'historique : origine, titre résolu et détails du
/// média. Un job sans item de board n'a pas de `title` mais garde
/// `sourceTitle` et `media`.
fn job_payload(row: &SqliteRow) -> Result<Value, sqlx::Error> {
    let status: String = row.try_get("status")?;
    let media_asset_id: Option<String> = row.try_get("media_asset_id")?;
    let board_item_id: Option<String> = row.try_get("board_item_id")?;
    let kind: Option<String> = row.try_get("media_kind")?;
    let origin = job_origin(media_asset_id.as_deref(), board_item_id.as_deref());
    Ok(json!({
        "id": row.try_get::<String, _>("id")?,
        "status": status.to_ascii_lowercase(),
        "title": row.try_get::<Option<String>, _>("title")?,
        "sourceTitle": row.try_get::<Option<String>, _>("source_title")?,
        "text": row.try_get::<Option<String>, _>("text")?,
        "authorName": row.try_get::<Option<String>, _>("author_name")?,
        "authorImage": row.try_get::<Option<String>, _>("author_image")?,
        "durationSec": row.try_get::<i64, _>("duration_sec")?,
        "durationCs": row.try_get::<Option<i64>, _>("duration_cs")?,
        "mediaAssetId": media_asset_id,
        "origin": origin,
        "kind": kind.map(|kind| kind.to_ascii_lowercase()),
        "media": media_payload(row)?,
        "submittedAt": iso_ms(Some(row.try_get::<i64, _>("submission_date")?)),
        "startedAt": iso_ms(row.try_get::<Option<i64>, _>("started_at")?),
        "finishedAt": iso_ms(row.try_get::<Option<i64>, _>("finished_at")?),
        "removedAt": iso_ms(row.try_get::<Option<i64>, _>("removed_at")?),
        "removedBy": row.try_get::<Option<String>, _>("removed_by")?,
    }))
}

/// Lit la file (job en cours puis jobs en attente) en une requête.
async fn load_queue(db: &Db, guild_id: &GuildId) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "{JOB_SELECT} \
          WHERE j.guild_id = ? AND j.status IN ('PLAYING', 'PENDING') \
          ORDER BY CASE j.status WHEN 'PLAYING' THEN 0 ELSE 1 END, \
                   j.queue_position ASC, j.submission_date ASC, j.id ASC \
          LIMIT ?"
    ))
    .bind(guild_id.as_str())
    .bind(QUEUE_LIMIT)
    .fetch_all(db.pool())
    .await?;

    rows.iter().map(job_payload).collect()
}

/// Queue body shared by `GET /overlay/queue` and the admin guild detail.
pub(crate) async fn queue_payload(state: &AppState, guild_id: &GuildId) -> Result<Value, Response> {
    let db = db(state)?;
    let jobs = load_queue(db, guild_id).await.map_err(|sqlx_error| {
        db_failure("overlay_queue.list", &lc_db::DbError::from(sqlx_error))
    })?;
    let (playing, pending): (Vec<Value>, Vec<Value>) =
        jobs.into_iter().partition(|job| job["status"] == "playing");

    Ok(json!({
        "playing": playing.into_iter().next(),
        "pending": pending,
        "serverTime": iso_ms(Some(lc_domain::datetime_to_ms(now(state)))),
    }))
}

/// Failure of a queue mutation, reported as the overlay route does.
fn queue_db_failure(operation: &'static str, sqlx_error: sqlx::Error) -> Response {
    db_failure(operation, &lc_db::DbError::from(sqlx_error))
}

/// Body of `POST /overlay/queue/reorder` : la file complète, dans le nouvel
/// ordre. Un identifiant inconnu ou une liste incomplète est refusé.
#[derive(Debug, Deserialize)]
pub(crate) struct ReorderRequest {
    #[serde(rename = "jobIds")]
    job_ids: Vec<String>,
}

/// Applique un nouvel ordre aux jobs `PENDING` de la guilde.
///
/// La liste doit être exactement l'ensemble des jobs en attente : si la file a
/// changé entre la lecture du client et l'envoi (job ajouté, retiré ou lancé),
/// rien n'est écrit et la réponse est `409 stale_queue`.
pub(crate) async fn reorder_queue_payload(
    state: &AppState,
    guild_id: &GuildId,
    raw_ids: &[String],
) -> Result<Value, Response> {
    let mut ordered = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        let Ok(id) = raw.trim().parse::<PlaybackJobId>() else {
            return Err(super::error(StatusCode::BAD_REQUEST, "invalid_job_id"));
        };
        ordered.push(id.to_canonical());
    }
    let unique: std::collections::HashSet<&String> = ordered.iter().collect();
    if unique.len() != ordered.len() {
        return Err(super::error(StatusCode::BAD_REQUEST, "duplicate_job_id"));
    }

    let db = db(state)?;
    let pending: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM playback_jobs WHERE guild_id = ? AND status = 'PENDING' \
         ORDER BY queue_position ASC, submission_date ASC, id ASC",
    )
    .bind(guild_id.as_str())
    .fetch_all(db.pool())
    .await
    .map_err(|sqlx_error| queue_db_failure("overlay_queue.reorder", sqlx_error))?;
    if pending.len() != ordered.len() || !pending.iter().all(|id| ordered.contains(id)) {
        return Err(super::error(StatusCode::CONFLICT, "stale_queue"));
    }

    let mut tx = db
        .pool()
        .begin()
        .await
        .map_err(|sqlx_error| queue_db_failure("overlay_queue.reorder", sqlx_error))?;
    for (index, id) in ordered.iter().enumerate() {
        let updated = sqlx::query(
            "UPDATE playback_jobs SET queue_position = ? \
             WHERE id = ? AND guild_id = ? AND status = 'PENDING'",
        )
        .bind(index as i64 + 1)
        .bind(id)
        .bind(guild_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|sqlx_error| queue_db_failure("overlay_queue.reorder", sqlx_error))?;
        if updated.rows_affected() != 1 {
            drop(tx.rollback().await);
            return Err(super::error(StatusCode::CONFLICT, "stale_queue"));
        }
    }
    tx.commit()
        .await
        .map_err(|sqlx_error| queue_db_failure("overlay_queue.reorder", sqlx_error))?;

    Ok(json!({"reordered": true, "count": ordered.len()}))
}

/// Handler `POST /overlay/queue/reorder` : réordonne les jobs en attente.
pub async fn reorder_queue(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    payload: Result<Json<ReorderRequest>, JsonRejection>,
) -> Response {
    if let Err(response) = require(&state, &auth, Permission::ModerateQueue) {
        return response;
    }
    let Ok(Json(body)) = payload else {
        return super::error(StatusCode::BAD_REQUEST, "invalid_payload");
    };
    match reorder_queue_payload(&state, auth.guild_id(), &body.job_ids).await {
        Ok(payload) => {
            overlay_audit::record_queue_action(
                &state,
                &auth,
                "overlay.queue_reorder",
                "POST",
                "/overlay/queue/reorder",
            )
            .await;
            json_response(StatusCode::OK, payload)
        }
        Err(response) => response,
    }
}

/// Retire un job en attente de la guilde et le marque comme retiré.
///
/// Le job passe `FAILED` (seule transition `PENDING → terminal` admise) mais
/// `removed_at`/`removed_by` disent qu'un opérateur l'a retiré : l'historique
/// l'affiche « Retiré » au lieu d'« Échec ».
pub(crate) async fn remove_job_payload(
    state: &AppState,
    guild_id: &GuildId,
    job_id_raw: &str,
    actor: &str,
) -> Result<Value, Response> {
    let Ok(job_id) = job_id_raw.trim().parse::<PlaybackJobId>() else {
        return Ok(json!({"removed": false}));
    };
    let db = db(state)?;
    let now_ms = lc_domain::datetime_to_ms(now(state));
    let result = sqlx::query(
        "UPDATE playback_jobs \
         SET status = 'FAILED', finished_at = ?, removed_at = ?, removed_by = ? \
         WHERE id = ? AND guild_id = ? AND status = 'PENDING'",
    )
    .bind(now_ms)
    .bind(now_ms)
    .bind(actor)
    .bind(job_id.to_canonical())
    .bind(guild_id.as_str())
    .execute(db.pool())
    .await
    .map_err(|sqlx_error| queue_db_failure("overlay_queue.remove", sqlx_error))?;
    Ok(json!({"removed": result.rows_affected() > 0}))
}

/// Retire tous les jobs en attente de la guilde, marqués comme retirés.
pub(crate) async fn clear_queue_payload(
    state: &AppState,
    guild_id: &GuildId,
    actor: &str,
) -> Result<Value, Response> {
    let db = db(state)?;
    let now_ms = lc_domain::datetime_to_ms(now(state));
    let result = sqlx::query(
        "UPDATE playback_jobs \
         SET status = 'FAILED', finished_at = ?, removed_at = ?, removed_by = ? \
         WHERE guild_id = ? AND status = 'PENDING'",
    )
    .bind(now_ms)
    .bind(now_ms)
    .bind(actor)
    .bind(guild_id.as_str())
    .execute(db.pool())
    .await
    .map_err(|sqlx_error| queue_db_failure("overlay_queue.clear", sqlx_error))?;
    Ok(json!({"removedCount": result.rows_affected()}))
}

/// Handler `GET /overlay/queue`.
pub async fn get_queue(State(state): State<AppState>, auth: AuthedOverlayClient) -> Response {
    if let Err(response) = require(&state, &auth, Permission::ViewQueue) {
        return response;
    }
    match queue_payload(&state, auth.guild_id()).await {
        Ok(payload) => json_response(StatusCode::OK, payload),
        Err(response) => response,
    }
}

/// Query parameters of `GET /overlay/queue/history`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct HistoryQuery {
    limit: Option<String>,
}

impl HistoryQuery {
    /// Page size requested, clamped to `[1, HISTORY_MAX_LIMIT]`.
    fn limit(&self) -> Result<i64, ()> {
        let Some(raw) = self
            .limit
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Ok(HISTORY_DEFAULT_LIMIT);
        };
        let value = raw.parse::<i64>().map_err(|_| ())?;
        Ok(value.clamp(1, HISTORY_MAX_LIMIT))
    }
}

/// What signs the picture URLs of one history read: the caller's client and
/// the expiry shared with the board, so the URLs stay the same between two
/// reads and the overlay keeps its cached pictures.
struct PictureSigner<'a> {
    secret: &'a str,
    api_origin: &'a str,
    client_id: &'a str,
    expires_at_sec: u64,
}

/// `true` when the status column of a joined asset says `READY`.
fn is_ready(status: Option<String>) -> bool {
    status.is_some_and(|status| status == MediaStatus::Ready.as_db_str())
}

/// Picture asset shown for a played media.
struct JobPicture {
    asset_id: String,
    width: Option<i64>,
    height: Option<i64>,
    size_bytes: Option<i64>,
}

/// Picture of the media a job played: the ready cover of the media (video,
/// audio), else the media itself when it is a ready image, else nothing.
fn job_picture(row: &SqliteRow) -> Result<Option<JobPicture>, sqlx::Error> {
    if let Some(cover_id) = row.try_get::<Option<String>, _>("cover_id")? {
        if is_ready(row.try_get("cover_status")?) {
            return Ok(Some(JobPicture {
                asset_id: cover_id,
                width: row.try_get("cover_width")?,
                height: row.try_get("cover_height")?,
                size_bytes: row.try_get("cover_size_bytes")?,
            }));
        }
    }
    let is_image = row
        .try_get::<Option<String>, _>("media_kind")?
        .is_some_and(|kind| kind == MediaKind::Image.as_db_str());
    if is_image && is_ready(row.try_get("media_status")?) {
        if let Some(asset_id) = row.try_get::<Option<String>, _>("media_asset_id")? {
            return Ok(Some(JobPicture {
                asset_id,
                width: row.try_get("width")?,
                height: row.try_get("height")?,
                size_bytes: row.try_get("size_bytes")?,
            }));
        }
    }
    Ok(None)
}

/// `thumbnail` of a history row: the signed picture of its media, or `null`.
///
/// The size of the picture is its `version`: a cover keeps its URL when it is
/// rewritten (see [`super::media_board`]).
fn thumbnail_payload(row: &SqliteRow, signer: &PictureSigner<'_>) -> Result<Value, sqlx::Error> {
    let Some(picture) = job_picture(row)? else {
        return Ok(Value::Null);
    };
    match crate::media_url::sign_board_url(
        signer.secret.as_bytes(),
        signer.api_origin,
        &picture.asset_id,
        signer.client_id,
        signer.expires_at_sec,
    ) {
        Ok(url) => Ok(json!({
            "url": url,
            "width": picture.width,
            "height": picture.height,
            "version": picture.size_bytes,
        })),
        Err(error) => {
            tracing::warn!(%error, "signature de la miniature d'une lecture impossible");
            Ok(Value::Null)
        }
    }
}

/// `true` when `asset_id` is the picture of a media a job of the guild played:
/// the cover of that media, or that media itself when it is an image.
///
/// This is what lets the board media route serve a history thumbnail whose
/// media is not on the board, and nothing more: the played video or audio
/// itself is never reachable this way.
pub(super) async fn history_picture_exists(
    db: &Db,
    guild_id: &GuildId,
    asset_id: MediaAssetId,
) -> Result<bool, sqlx::Error> {
    let asset_key = asset_id.to_canonical();
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM playback_jobs j \
                         JOIN media_assets a ON a.id = j.media_asset_id \
                        WHERE j.guild_id = ? \
                          AND (a.cover_asset_id = ? OR (a.id = ? AND a.kind = 'IMAGE')))",
    )
    .bind(guild_id.as_str())
    .bind(&asset_key)
    .bind(&asset_key)
    .fetch_one(db.pool())
    .await
}

/// Dernières lectures terminées ou échouées de la guilde, de la plus récente
/// à la plus ancienne : `{count, items: [job_payload]}`, chaque item portant
/// son `origin`, son `sourceTitle`, son `media` et sa `thumbnail`.
async fn history_payload(
    db: &Db,
    guild_id: &GuildId,
    limit: i64,
    signer: &PictureSigner<'_>,
) -> Result<Value, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "{JOB_SELECT} \
          WHERE j.guild_id = ? AND j.status IN ('DONE', 'FAILED') \
            AND j.finished_at IS NOT NULL \
          ORDER BY j.finished_at DESC, j.id DESC \
          LIMIT ?"
    ))
    .bind(guild_id.as_str())
    .bind(limit)
    .fetch_all(db.pool())
    .await?;

    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut item = job_payload(row)?;
        item["thumbnail"] = thumbnail_payload(row, signer)?;
        items.push(item);
    }

    Ok(json!({"count": items.len(), "items": items}))
}

/// Handler `GET /overlay/queue/history?limit=30`.
pub async fn get_history(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    Query(query): Query<HistoryQuery>,
) -> Response {
    if let Err(response) = require(&state, &auth, Permission::ViewQueue) {
        return response;
    }
    let Ok(limit) = query.limit() else {
        return super::error(StatusCode::BAD_REQUEST, "invalid_limit");
    };
    let db = match db(&state) {
        Ok(db) => db,
        Err(response) => return response,
    };
    let now_sec = u64::try_from(now(&state).unix_timestamp()).unwrap_or(0);
    let signer = PictureSigner {
        secret: state.config.media_url_secret.expose_secret(),
        api_origin: &state.config.api_origin(),
        client_id: &auth.client.id.to_canonical(),
        expires_at_sec: crate::media_url::board_url_expiry(now_sec),
    };
    match history_payload(db, auth.guild_id(), limit, &signer).await {
        Ok(payload) => json_response(StatusCode::OK, payload),
        Err(sqlx_error) => db_failure("overlay_queue.history", &lc_db::DbError::from(sqlx_error)),
    }
}

/// Handler `DELETE /overlay/queue/{jobId}` : retire un job en attente.
pub async fn remove_job(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    Path(job_id_raw): Path<String>,
) -> Response {
    if let Err(response) = require(&state, &auth, Permission::ModerateQueue) {
        return response;
    }
    let actor = overlay_audit::actor_name(&auth).to_owned();
    match remove_job_payload(&state, auth.guild_id(), &job_id_raw, &actor).await {
        Ok(payload) => {
            if payload.get("removed").and_then(Value::as_bool) == Some(true) {
                overlay_audit::record_queue_action(
                    &state,
                    &auth,
                    "overlay.queue_remove",
                    "DELETE",
                    &format!("/overlay/queue/{job_id_raw}"),
                )
                .await;
            }
            json_response(StatusCode::OK, payload)
        }
        Err(response) => response,
    }
}

/// Handler `DELETE /overlay/queue` : vide les jobs en attente de la guilde.
pub async fn clear_queue(State(state): State<AppState>, auth: AuthedOverlayClient) -> Response {
    if let Err(response) = require(&state, &auth, Permission::ModerateQueue) {
        return response;
    }
    let actor = overlay_audit::actor_name(&auth).to_owned();
    match clear_queue_payload(&state, auth.guild_id(), &actor).await {
        Ok(payload) => {
            if payload
                .get("removedCount")
                .and_then(Value::as_i64)
                .is_some_and(|count| count > 0)
            {
                overlay_audit::record_queue_action(
                    &state,
                    &auth,
                    "overlay.queue_clear",
                    "DELETE",
                    "/overlay/queue",
                )
                .await;
            }
            json_response(StatusCode::OK, payload)
        }
        Err(response) => response,
    }
}

/// `404 job_not_found`: unknown job, or a job of another guild.
fn job_not_found() -> Response {
    super::error(StatusCode::NOT_FOUND, "job_not_found")
}

/// `409 media_unavailable`: the job has no media, or its media is not ready
/// (failed, still processing, or purged from the cache).
fn media_unavailable() -> Response {
    super::error(StatusCode::CONFLICT, "media_unavailable")
}

/// REST error of a refused board addition: a server fault stays a plain `500
/// internal_error`, anything else is `422` with the board's own sentence
/// (quota), which is built by the server and never comes from an input.
fn board_failure_error(failure: IngestionFailure) -> ApiError {
    if failure.code == "internal_error" {
        return ApiError::internal();
    }
    let error = ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, failure.code);
    match failure.message {
        Some(message) => error.with_owned_message(message),
        None => error,
    }
}

/// Handler `POST /overlay/queue/{jobId}/board`: adds the media of a job of the
/// guild to its board (the history's « Ajouter au board »).
pub async fn add_job_to_board(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    Path(job_id_raw): Path<String>,
) -> Response {
    if let Err(response) = ensure_writable(&auth) {
        return response;
    }
    if let Err(response) = require(&state, &auth, Permission::AddMedia) {
        return response;
    }
    let Ok(job_id) = job_id_raw.trim().parse::<PlaybackJobId>() else {
        return job_not_found();
    };
    let db = match db(&state) {
        Ok(db) => db,
        Err(response) => return response,
    };
    let job = match db.playback_jobs().get(job_id).await {
        Ok(Some(job)) if &job.guild_id == auth.guild_id() => job,
        Ok(_) => return job_not_found(),
        Err(db_error) => return db_failure("overlay_queue.board_job", &db_error),
    };
    let Some(asset_id) = job.media_asset_id else {
        return media_unavailable();
    };
    let asset = match db.media_assets().get(asset_id).await {
        Ok(Some(asset)) if asset.is_ready() => asset,
        Ok(_) => return media_unavailable(),
        Err(db_error) => return db_failure("overlay_queue.board_asset", &db_error),
    };
    // The caption of the play is never stored on the board; the item takes the
    // source title and keeps the start offset the media was played with.
    let completed = match complete_board_item_with_offset(
        &state,
        &auth,
        db,
        asset,
        ItemTitle::Requested(None),
        None,
        job.start_offset_cs,
        now(&state),
    )
    .await
    {
        Ok(completed) => completed,
        Err(failure) => return board_failure_error(failure).into_response(),
    };
    let item_id = completed.item.id.to_canonical();
    if completed.created {
        state.admin_hub.broadcast_to_guild(
            auth.guild_id(),
            ServerMessage::BoardChanged(BoardChangedPayload {
                change: BoardChange::Added,
                item_id: item_id.clone(),
            }),
        );
    }
    json_response(
        StatusCode::OK,
        json!({"added": completed.created, "itemId": item_id}),
    )
}

#[cfg(test)]
mod board_failure_tests {
    use super::*;

    /// A database fault while adding to the board is the server's problem
    /// (500), not a media the member could fix (422).
    #[test]
    fn a_server_fault_is_a_500_and_a_refusal_a_422() {
        let fault = board_failure_error(IngestionFailure {
            code: "internal_error",
            message: None,
        });
        assert_eq!(fault.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(fault.code(), "internal_error");

        let full = board_failure_error(IngestionFailure {
            code: "media_ingestion_failed",
            message: Some("la board est pleine".to_owned()),
        });
        assert_eq!(full.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(full.code(), "media_ingestion_failed");
        assert_eq!(full.body()["message"], "la board est pleine");

        let bare = board_failure_error(IngestionFailure {
            code: "media_ingestion_failed",
            message: None,
        });
        assert_eq!(bare.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
}
