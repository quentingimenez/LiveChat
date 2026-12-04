//! Board uploads of local files, sent in parts.
//!
//! A reverse proxy in front of the server may cap the request body (Cloudflare
//! refuses bodies over 100 MB on its free plan), so a file travels as several
//! requests:
//!
//! 1. `POST /overlay/media-board/uploads` (JSON: `filename`, `size`, optional
//!    `title`, `message`, `contentType`, `replaceItemId`, `playOnce`) opens an
//!    upload session and answers `201 {uploadId}`. The declared size is checked
//!    against `MEDIA_MAX_SIZE_MB` before any byte is sent (`413
//!    {error: payload_too_large, maxBytes}`), and a replaced item and the right
//!    to edit it are checked here. `playOnce` (right `TriggerPlayback`) keeps
//!    the media off the board: it is played once on the guild's overlays.
//! 2. `PUT /overlay/media-board/uploads/{uploadId}/parts?offset=N` appends a
//!    raw body of at most [`MAX_PART_BYTES`] at byte `N`, which must be the
//!    number of bytes already received. It answers `200 {received}`.
//! 3. `POST /overlay/media-board/uploads/{uploadId}/complete` checks that the
//!    declared size was received, registers an ingestion and answers `202
//!    {ingestionId}`; the temporary directory is moved into the detached
//!    [`super::media_ingestion`] task and removed when that task ends.
//! 4. `DELETE /overlay/media-board/uploads/{uploadId}` abandons a session, and
//!    stops the part being received.
//!
//! A video or a sound may start playing before its upload ends: see
//! [`super::media_upload_stream`].
//!
//! An upload opened with `purpose: "montage"` is not added to the board: its
//! completion probes the file, answers `201 {sourceId}` instead of
//! `202 {ingestionId}` and keeps the file in a temporary registry until
//! `POST /overlay/media-board/compose` consumes it (or
//! `DELETE .../montage-sources/{sourceId}` discards it). The registry is
//! guild-scoped, a source is readable once, and unused sources expire after six
//! hours. A guild may keep at most [`MAX_MONTAGE_SOURCES_PER_GUILD`] sources for
//! at most four maximal uploads in total; the creation of a montage upload is
//! refused `429 montage_sources_full` beyond those caps.
//!
//! A session belongs to the overlay client that opened it. Parts are streamed
//! to a temporary file with an incremental SHA-256, so a failed part cannot be
//! sent again: any part error discards the session and the client starts over.
//! Sessions left idle for [`IDLE_TIMEOUT`] are discarded.
//!
//! The part route does not use `Bytes`/`Json`: `axum::body::Body` does not
//! apply the global 1 MiB `DefaultBodyLimit`, which stays active elsewhere. It
//! is exempt from the global timeout because a part can take longer than the
//! ordinary request budget on a slow link.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Body;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::Json;
use futures_util::StreamExt as _;
use lc_domain::rights::{Action, Surface};
use lc_domain::{GuildId, MediaKind, Permission};
use lc_media::error::MediaErrorCode;
use lc_media::growing::{growing_file, GrowingWriter};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::app::AppState;
use crate::http::error::ApiError;
use crate::ingestions::{IngestionSource, StartIngestionError};
use crate::media::assets;
use crate::media::errors::MediaServiceError;
use crate::media::service::MediaService;

use super::auth::AuthedOverlayClient;
use super::guild::require;
use super::media_board::{
    ensure_board_visible_for, ensure_can_edit, ensure_writable, guild_item, media_service_error,
    too_many_ingestions, IngestionFailure,
};
use super::media_ingestion::{spawn_ingestion, BoardTarget, IngestionInput};
use super::media_upload_stream::{spawn_upload_play, UploadPlay, UploadToPlay, UploadedFile};
use super::{db, db_failure, internal_error, json_response, now};

/// Largest body accepted for one part (90 MiB, under Cloudflare's 100 MB).
pub const MAX_PART_BYTES: u64 = 90 * 1024 * 1024;
/// A session without any request for this long is discarded.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Open sessions allowed per overlay client.
pub const MAX_SESSIONS_PER_CLIENT: usize = 8;
/// Montage sources a guild may keep at once: registered sources plus montage
/// upload sessions still open.
pub const MAX_MONTAGE_SOURCES_PER_GUILD: usize = 50;
/// Bytes of montage sources a guild may keep, as a multiple of the largest
/// file one upload may declare. Four maximal files (or any mix) fit.
const MONTAGE_BYTES_PER_UPLOAD: u64 = 4;
/// Message of a guild whose montage sources reached a cap.
const MONTAGE_FULL_MESSAGE: &str =
    "Trop de médias importés pour des montages en cours. Termine ou ferme un montage, puis réessaie.";
/// Message of a montage upload whose extension can never be a montage clip.
const MONTAGE_FORMAT_MESSAGE: &str = "Ce format ne peut pas servir dans un montage.";
/// Message of a completed montage upload without any readable stream.
const MONTAGE_UNREADABLE_MESSAGE: &str = "Ce fichier n’a ni image ni son lisible.";
/// Maximum filename length (Unicode scalar values).
const MAX_FILENAME_CHARS: usize = 255;
/// Prefix of temporary upload directories.
const UPLOAD_TEMP_PREFIX: &str = "lc-media-upload-";
/// Number of attempts to create a unique temporary directory.
const TEMP_CREATE_ATTEMPTS: usize = 8;

/// Byte cap of the montage sources of one guild: four maximal uploads.
///
/// The per-file limit comes from the server configuration, so the cap is
/// computed from it on each request rather than frozen in a constant.
#[must_use]
pub fn max_montage_bytes_per_guild(max_upload_bytes: u64) -> u64 {
    max_upload_bytes.saturating_mul(MONTAGE_BYTES_PER_UPLOAD)
}

/// Montage limits applied to one guild.
#[derive(Clone, Copy, Debug)]
struct MontageQuota {
    max_sources: usize,
    max_bytes: u64,
}

impl MontageQuota {
    /// Limits for a server whose largest upload is `max_upload_bytes`.
    fn for_upload_limit(max_upload_bytes: u64) -> Self {
        Self {
            max_sources: MAX_MONTAGE_SOURCES_PER_GUILD,
            max_bytes: max_montage_bytes_per_guild(max_upload_bytes),
        }
    }

    /// Whether one more source of `declared` bytes still fits.
    fn admits(self, sources: usize, bytes: u64, declared: u64) -> bool {
        sources < self.max_sources && bytes.saturating_add(declared) <= self.max_bytes
    }
}

/// Body of `POST /overlay/media-board/uploads`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateUploadBody {
    /// Original filename (default title = filename without extension).
    #[serde(default)]
    filename: Option<String>,
    /// Total size of the file, in bytes.
    #[serde(default)]
    size: Option<u64>,
    /// Display title (≤ 240 characters, truncated like existing titles).
    #[serde(default)]
    title: Option<String>,
    /// Text shown for a play-once only (≤ 500 characters). It is never stored
    /// on the board: an add-to-board ignores it.
    #[serde(default)]
    message: Option<String>,
    /// Content type hint of the file.
    #[serde(default)]
    content_type: Option<String>,
    /// Board item whose media is replaced by the uploaded file.
    #[serde(default)]
    replace_item_id: Option<String>,
    /// `true` : le fichier est joué une fois sur les overlays de la guilde
    /// sans créer d'item de board (droit `TriggerPlayback` au lieu
    /// d'`AddMedia`).
    #[serde(default)]
    play_once: bool,
    /// Durée d'affichage demandée pour le « Jouer une fois » (1 à 600 s).
    /// Absente ou `null` : durée par défaut de la guilde. Appliquée à une
    /// image seulement, une vidéo ou un son garde sa propre durée.
    #[serde(default)]
    display_duration_sec: Option<serde_json::Value>,
    /// SHA-256 of the file, computed by the client before the upload. When the
    /// guild already imported it, the server starts the ingestion without
    /// receiving the bytes.
    #[serde(default)]
    sha256: Option<String>,
    /// Re-run the pipeline instead of reusing the cached asset.
    #[serde(default)]
    force_refresh: bool,
    /// `"montage"` : le fichier reste un média temporaire du montage, sans
    /// item de board. La réponse de `complete` est alors `201 {sourceId}`.
    #[serde(default)]
    purpose: Option<String>,
}

/// Query of `PUT /overlay/media-board/uploads/{uploadId}/parts`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct PartQuery {
    /// Byte position of the part in the file.
    #[serde(default)]
    offset: Option<u64>,
}

/// An upload being received.
struct UploadSession {
    target: BoardTarget,
    /// Uploaded only for a montage: completed without a board item.
    montage_source: bool,
    /// Re-run the pipeline instead of reusing the cached asset.
    force_refresh: bool,
    filename: String,
    content_type: Option<String>,
    title: Option<String>,
    /// Caption of a play-once; `None` for anything that joins the board.
    play_text: Option<String>,
    /// Declared total size.
    size: u64,
    hasher: Sha256,
    /// Received file, readable while it grows. Dropping the session before its
    /// completion fails the file, so whatever reads it stops too.
    writer: GrowingWriter,
    temp: Arc<UploadTempDir>,
    /// Plays the file before its end, when it can.
    watcher: Option<JoinHandle<UploadPlay>>,
}

/// A registered session. The inner mutex serializes the parts; it holds
/// `None` once the session was completed or failed.
struct SessionSlot {
    guild_id: GuildId,
    client_id: Uuid,
    /// `true` for an upload that only serves a montage: it counts toward the
    /// guild's montage quota.
    montage_source: bool,
    /// Declared total size, also counted by the guild's montage byte cap.
    size: u64,
    touched: StdMutex<Instant>,
    /// Told when the upload is cancelled, to stop the part being received.
    cancelled: Notify,
    #[cfg(test)]
    file: lc_media::growing::GrowingFile,
    session: tokio::sync::Mutex<Option<UploadSession>>,
}

impl SessionSlot {
    fn touch(&self) {
        *self
            .touched
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Instant::now();
    }

    fn idle_since(&self, now: Instant) -> Duration {
        let touched = *self
            .touched
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        now.saturating_duration_since(touched)
    }
}

/// Open upload sessions, shared by the handlers through [`AppState`].
#[derive(Default)]
pub struct UploadSessions {
    slots: StdMutex<HashMap<Uuid, Arc<SessionSlot>>>,
}

impl std::fmt::Debug for UploadSessions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UploadSessions")
            .field("open", &self.len())
            .finish()
    }
}

impl UploadSessions {
    fn lock(&self) -> MutexGuard<'_, HashMap<Uuid, Arc<SessionSlot>>> {
        self.slots
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Number of open sessions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether no session is open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Discards sessions idle for at least [`IDLE_TIMEOUT`] at `now`. A session
    /// receiving a part is never idle.
    pub fn purge_idle(&self, now: Instant) {
        self.lock().retain(|_, slot| {
            slot.session.try_lock().is_err() || slot.idle_since(now) < IDLE_TIMEOUT
        });
    }

    /// Registers a session, or reports why it cannot be opened.
    ///
    /// A montage session is checked against `montage_quota` under the same
    /// locks that insert it: two uploads cannot both take the last slot.
    fn insert(
        &self,
        upload_id: Uuid,
        guild_id: GuildId,
        client_id: Uuid,
        session: UploadSession,
        montage_quota: Option<MontageQuota>,
    ) -> Result<(), SessionInsertError> {
        self.purge_idle(Instant::now());
        // Expire before the usage snapshot: a source past its TTL must not keep
        // the slot of the upload being opened. Its directory is deleted once
        // the registry lock is released.
        if montage_quota.is_some() {
            expire_registered_montage_sources();
        }
        // Lock order: the montage registry, then the in-use set, then the
        // session map. The sweep and a source take use the same order, so
        // checking and inserting cannot interleave with a completed upload.
        let registry = montage_quota.map(|_| {
            montage_sources()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        // A source taken by a running render keeps counting in its guild's
        // quota: the snapshot is taken under the registry lock, like the sweep.
        let rendered_usage = registry
            .as_ref()
            .map(|sources| registered_and_rendered_usage(sources, &guild_id));
        let mut slots = self.lock();
        let open = slots
            .values()
            .filter(|slot| slot.client_id == client_id)
            .count();
        if open >= MAX_SESSIONS_PER_CLIENT {
            return Err(SessionInsertError::TooManySessions);
        }
        if let (Some(quota), Some((count, bytes))) = (montage_quota, rendered_usage) {
            let (open_count, open_bytes) = open_montage_usage(&slots, &guild_id);
            let count = count.saturating_add(open_count);
            let bytes = bytes.saturating_add(open_bytes);
            if !quota.admits(count, bytes, session.size) {
                return Err(SessionInsertError::MontageFull);
            }
        }
        slots.insert(
            upload_id,
            Arc::new(SessionSlot {
                guild_id,
                client_id,
                montage_source: session.montage_source,
                size: session.size,
                touched: StdMutex::new(Instant::now()),
                cancelled: Notify::new(),
                #[cfg(test)]
                file: session.writer.file(),
                session: tokio::sync::Mutex::new(Some(session)),
            }),
        );
        Ok(())
    }

    /// Count and declared bytes of this guild's open montage sessions.
    fn montage_usage(&self, guild_id: &GuildId) -> (usize, u64) {
        open_montage_usage(&self.lock(), guild_id)
    }

    /// The session if it belongs to this client.
    fn get(&self, upload_id: Uuid, auth: &AuthedOverlayClient) -> Option<Arc<SessionSlot>> {
        self.purge_idle(Instant::now());
        self.lock()
            .get(&upload_id)
            .filter(|slot| {
                slot.client_id == auth.client.id.as_uuid() && &slot.guild_id == auth.guild_id()
            })
            .cloned()
    }

    fn remove(&self, upload_id: Uuid) {
        self.lock().remove(&upload_id);
    }

    /// Discards a session and stops the part it is receiving, if any.
    pub(super) fn cancel(&self, upload_id: Uuid) {
        let slot = self.lock().remove(&upload_id);
        if let Some(slot) = slot {
            slot.cancelled.notify_one();
        }
    }

    /// Received file of an open session.
    #[cfg(test)]
    pub(super) fn file(&self, upload_id: &str) -> Option<lc_media::growing::GrowingFile> {
        let upload_id = Uuid::parse_str(upload_id).ok()?;
        Some(self.lock().get(&upload_id)?.file.clone())
    }
}

/// Removes an upload session from the map on drop, unless the handler defused
/// it after removing the slot itself.
///
/// `complete_upload` awaits the probe of a montage file: when the client
/// disconnects, that future is dropped and its ordinary `remove` calls never
/// run. The guard removes the slot on every exit, including that one, so the
/// slot stops counting instead of waiting for [`IDLE_TIMEOUT`].
struct UploadSessionCleanup<'a> {
    uploads: &'a UploadSessions,
    upload_id: Option<Uuid>,
}

impl<'a> UploadSessionCleanup<'a> {
    fn new(uploads: &'a UploadSessions, upload_id: Uuid) -> Self {
        Self {
            uploads,
            upload_id: Some(upload_id),
        }
    }

    /// The handler removed the slot itself: a later drop must not touch it.
    fn defuse(&mut self) {
        self.upload_id = None;
    }
}

impl Drop for UploadSessionCleanup<'_> {
    fn drop(&mut self) {
        if let Some(upload_id) = self.upload_id.take() {
            self.uploads.remove(upload_id);
        }
    }
}

/// Why a new upload session could not be opened.
enum SessionInsertError {
    /// The client already holds [`MAX_SESSIONS_PER_CLIENT`] open sessions.
    TooManySessions,
    /// The guild reached a cap on its montage sources.
    MontageFull,
}

/// Count and declared bytes of the open montage sessions of `guild_id`.
fn open_montage_usage(slots: &HashMap<Uuid, Arc<SessionSlot>>, guild_id: &GuildId) -> (usize, u64) {
    slots
        .values()
        .filter(|slot| slot.montage_source && &slot.guild_id == guild_id)
        .fold((0, 0), |(count, bytes), slot| {
            (count + 1, bytes.saturating_add(slot.size))
        })
}

/// Whether a montage upload of `declared` bytes still fits this guild.
///
/// The authoritative check happens in [`UploadSessions::insert`]; this early
/// one refuses before a temporary directory is created. Both expire the stale
/// sources first and count the sources a running render took out of the
/// registry, so an expired or rendering source cannot free a slot early.
fn montage_has_room(
    state: &AppState,
    guild_id: &GuildId,
    declared: u64,
    quota: MontageQuota,
) -> bool {
    expire_registered_montage_sources();
    let (count, bytes) = {
        let sources = montage_sources()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registered_and_rendered_usage(&sources, guild_id)
    };
    let (open_count, open_bytes) = state.uploads.montage_usage(guild_id);
    quota.admits(
        count.saturating_add(open_count),
        bytes.saturating_add(open_bytes),
        declared,
    )
}

/// Whether this guild may import `source_hash` without sending the bytes.
///
/// The global content cache is not a permission: the guild must have imported
/// the file itself (ownership table) or already show it on its board. A hash
/// owned by another guild and absent from this board stays invisible.
struct UploadCacheAccess {
    /// The bytes are present in the server cache and reusable.
    cached: bool,
    /// The guild board already shows a card for this media.
    on_board: bool,
    /// Source URL of the cached asset, shown by the admin console.
    source_url: Option<String>,
}

/// Validates a client SHA-256 and returns the upload cache key
/// (`upload:sha256:<hex>`), or `None` when the client sent nothing.
fn upload_source_hash(value: Option<&str>) -> Result<Option<String>, Response> {
    match value.map(str::trim) {
        None | Some("") => Ok(None),
        Some(raw) if raw.len() == 64 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()) => {
            Ok(Some(format!("upload:sha256:{}", raw.to_ascii_lowercase())))
        }
        Some(_) => Err(invalid_payload(
            "Le sha256 doit contenir 64 caractères hexadécimaux.",
        )),
    }
}

async fn upload_cache_accessible(
    state: &AppState,
    db: &lc_db::Db,
    guild_id: &GuildId,
    source_hash: &str,
) -> Result<UploadCacheAccess, Response> {
    let owned = db
        .guild_upload_cache()
        .contains(guild_id, source_hash)
        .await
        .map_err(|error| db_failure("overlay_media_upload.cache_owner", &error))?;
    let asset = db
        .media_assets()
        .get_by_source_hash(source_hash)
        .await
        .map_err(|error| db_failure("overlay_media_upload.cache_asset", &error))?;
    let on_board = match asset.as_ref() {
        Some(asset) => db
            .media_board()
            .get_by_guild_and_asset(guild_id, asset.id)
            .await
            .map_err(|error| db_failure("overlay_media_upload.cache_board", &error))?
            .is_some(),
        None => false,
    };
    let source_url = asset.as_ref().map(|asset| asset.source_url.clone());
    let cached = (owned || on_board)
        && assets::is_cached(db, source_hash, now(state))
            .await
            .map_err(|error| media_service_error(&error))?;
    Ok(UploadCacheAccess {
        cached,
        on_board,
        source_url,
    })
}

/// Handler for `POST /overlay/media-board/uploads`.
pub async fn create_upload(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    body: Result<Json<CreateUploadBody>, JsonRejection>,
) -> Response {
    if let Err(response) = ensure_writable(&auth) {
        return response;
    }
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => {
            tracing::debug!(
                error = %rejection.body_text(),
                "corps invalide sur POST /overlay/media-board/uploads"
            );
            return invalid_payload("La description de l’upload est invalide.");
        }
    };
    let montage_source = match body.purpose.as_deref().map(str::trim) {
        None | Some("") => false,
        Some("montage") => true,
        Some(_) => return invalid_payload("Le paramètre purpose doit valoir « montage »."),
    };
    // Un média de montage n'est pas un ajout au board : il reste temporaire et
    // disparaît avec le rendu. Le droit d'export est vérifié par `compose`.
    if montage_source && (body.play_once || body.replace_item_id.is_some()) {
        return invalid_payload("Un média de montage ne peut ni remplacer ni jouer une fois.");
    }
    // A montage source stays on disk until the composition reads it: opening
    // one is already an AddMedia operation, even before `compose` runs.
    if montage_source {
        if let Err(response) = require(&state, &auth, Permission::AddMedia) {
            return response;
        }
    }
    // « Jouer une fois » déclenche une lecture au lieu d'ajouter au board :
    // c'est le droit d'un déclenchement manuel (`TriggerPlayback`), pas
    // `AddMedia` (403 comme les autres refus).
    if body.play_once {
        if let Err(response) = require(&state, &auth, Permission::TriggerPlayback) {
            return response;
        }
    }
    // Adding a file to the board is an `AddMedia` operation, whether its bytes
    // are uploaded, imported or served from the cache. A replacement stays an
    // edit (`editOwnMedia`/`editAnyMedia`, checked with the target item) and a
    // play once stays a `TriggerPlayback`.
    let replaces_item = body
        .replace_item_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    if !montage_source && !body.play_once && !replaces_item {
        if let Err(response) = require(&state, &auth, Permission::AddMedia) {
            return response;
        }
    }
    // The display time only belongs to a play once. The file kind is decided
    // by the ingestion, so only the bounds are checked here.
    if !body.play_once && body.display_duration_sec.is_some() {
        return invalid_payload(
            "La durée d’affichage n’est autorisée que pour une lecture unique.",
        );
    }
    let display_duration_sec =
        match super::media_board::play_once_display_duration(body.display_duration_sec.as_ref()) {
            Ok(seconds) => seconds,
            Err(response) => return response,
        };
    let filename = match validate_filename(body.filename.as_deref()) {
        Ok(filename) => filename,
        Err(response) => return response,
    };
    // A montage source is rendered on a video or audio track: an extension
    // `kind_from_extension` does not know could never be used and must be refused
    // before its bytes are received.
    if montage_source && kind_from_extension(&filename).is_none() {
        return unsupported_montage_format();
    }
    let size = match body.size {
        Some(0) => return invalid_payload("Le fichier est vide."),
        Some(size) => size,
        None => return invalid_payload("La taille du fichier est requise."),
    };
    let sha256 = match upload_source_hash(body.sha256.as_deref()) {
        Ok(sha256) => sha256,
        Err(response) => return response,
    };

    // A missing database is reported at once (503): the ingestion cannot
    // persist the media without it.
    let db = match db(&state) {
        Ok(db) => db,
        Err(response) => return response,
    };
    let service = match MediaService::for_state(&state) {
        Ok(service) => service,
        Err(service_error) => return media_service_error(&service_error),
    };
    let max_size_bytes = service.config().download.max_size_bytes;
    if size > max_size_bytes {
        return payload_too_large(max_size_bytes);
    }
    let montage_quota = montage_source.then(|| MontageQuota::for_upload_limit(max_size_bytes));
    if let Some(quota) = montage_quota {
        if !montage_has_room(&state, auth.guild_id(), size, quota) {
            return montage_sources_full();
        }
    }
    // A play-once never touches the board, so it has nothing to replace.
    let replace_item_id = body
        .replace_item_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if body.play_once && replace_item_id.is_some() {
        return invalid_payload("Une lecture unique ne peut pas remplacer un item du board.");
    }
    // A replacement is checked before any byte is sent: the item must belong
    // to the guild (404) and the caller must be allowed to edit it (403).
    let target = match replace_item_id {
        Some(item_id_raw) => {
            let item = match guild_item(
                db,
                &auth,
                item_id_raw,
                "overlay_media_upload.replace_lookup",
            )
            .await
            {
                Ok(item) => item,
                Err(response) => return response,
            };
            if let Err(response) = ensure_can_edit(&state, &auth, item.id).await {
                return response;
            }
            BoardTarget::Replace(item.id)
        }
        None => BoardTarget::NewItem,
    };
    // A play-once never touches the board: its target is fixed here, before a
    // cached import and before an upload session are built.
    let target = if body.play_once {
        BoardTarget::PlayOnce {
            display_duration_sec,
        }
    } else {
        target
    };
    let title = non_blank(body.title.as_deref()).or_else(|| Some(default_title(&filename)));
    // The text only belongs to a play-once; a board add keeps none.
    let play_text = if body.play_once {
        non_blank(body.message.as_deref())
    } else {
        None
    };
    let content_type = non_blank(body.content_type.as_deref());

    // A file already imported by this guild does not need its bytes again.
    // The ownership table and the board both prove access; a bare global hash
    // must never be enough (it would leak another guild's private media). A
    // montage source never takes that shortcut: it would add the cached media
    // to the board instead of keeping a temporary source.
    if !body.force_refresh && !montage_source {
        if let Some(source_hash) = sha256.as_deref() {
            match upload_cache_accessible(&state, db, auth.guild_id(), source_hash).await {
                Ok(access) if access.cached => {
                    let ingestion_id = match state.ingestions.start(
                        auth.guild_id().clone(),
                        auth.client.id.as_uuid(),
                        IngestionSource::cached(access.source_url.as_deref(), source_hash),
                        now(&state),
                    ) {
                        Ok(ingestion_id) => ingestion_id,
                        Err(StartIngestionError::TooManyProcessing) => {
                            return too_many_ingestions();
                        }
                    };
                    spawn_ingestion(
                        state,
                        auth,
                        ingestion_id.clone(),
                        IngestionInput::Cached {
                            source_hash: source_hash.to_owned(),
                        },
                        target,
                        title,
                        play_text,
                    );
                    return json_response(
                        StatusCode::ACCEPTED,
                        serde_json::json!({ "ingestionId": ingestion_id }),
                    );
                }
                Ok(_) => {}
                Err(response) => return response,
            }
        }
    }

    let temp = match UploadTempDir::create().await {
        Ok(temp) => temp,
        Err(error) => {
            tracing::error!(error = %error, "création du dossier temporaire d'upload impossible");
            return internal_error();
        }
    };
    let (writer, file) = match growing_file(temp.file_path()) {
        Ok(growing) => growing,
        Err(error) => {
            tracing::error!(error = %error, "création du fichier temporaire d'upload impossible");
            return internal_error();
        }
    };
    let temp = Arc::new(temp);
    let upload_id = Uuid::new_v4();
    // Only what joins the board or plays once may play before its end.
    let watched = !montage_source
        && !body.force_refresh
        && !matches!(target, BoardTarget::Replace(_))
        && kind_from_extension(&filename).is_some();
    let watcher = watched.then(|| {
        let upload = UploadToPlay {
            upload_id,
            filename: filename.clone(),
            size,
            file,
            temp: Arc::clone(&temp),
            target,
            title: title.clone(),
            play_text: play_text.clone(),
        };
        spawn_upload_play(state.clone(), auth.clone(), upload)
    });
    let session = UploadSession {
        target,
        montage_source,
        force_refresh: body.force_refresh,
        filename,
        content_type,
        title,
        play_text,
        size,
        hasher: Sha256::new(),
        writer,
        temp,
        watcher,
    };
    // A refused session drops its writer, which also ends the watcher.
    match state.uploads.insert(
        upload_id,
        auth.guild_id().clone(),
        auth.client.id.as_uuid(),
        session,
        montage_quota,
    ) {
        Ok(()) => {}
        Err(SessionInsertError::TooManySessions) => {
            return ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_uploads")
                .into_response();
        }
        Err(SessionInsertError::MontageFull) => return montage_sources_full(),
    }
    json_response(
        StatusCode::CREATED,
        serde_json::json!({ "uploadId": upload_id }),
    )
}

/// Body of `POST /overlay/media-board/uploads/lookup`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UploadLookupBody {
    #[serde(default)]
    sha256: Option<String>,
}

/// Handler for `POST /overlay/media-board/uploads/lookup`.
///
/// The answer has no media metadata: `cached` says the guild may import the
/// content without sending it, `onBoard` says a card already shows it. A hash
/// that is cached but not owned by this guild and absent from its board is
/// indistinguishable from an unknown file.
pub async fn lookup_upload(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    body: Result<Json<UploadLookupBody>, JsonRejection>,
) -> Response {
    if let Err(response) = ensure_writable(&auth) {
        return response;
    }
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => {
            tracing::debug!(
                error = %rejection.body_text(),
                "corps invalide sur POST /overlay/media-board/uploads/lookup"
            );
            return invalid_payload("La recherche d’upload est invalide.");
        }
    };
    let source_hash = match upload_source_hash(body.sha256.as_deref()) {
        Ok(Some(source_hash)) => source_hash,
        Ok(None) => return invalid_payload("Le sha256 est requis."),
        Err(response) => return response,
    };
    let db = match db(&state) {
        Ok(db) => db,
        Err(response) => return response,
    };
    let role = auth.role();
    let can_add = state
        .rights
        .allowed(Surface::Overlay, Action::AddMedia, role.into());
    let can_play = state
        .rights
        .allowed(Surface::Overlay, Action::TriggerPlayback, role.into());
    if !can_add && !can_play {
        return super::error(StatusCode::FORBIDDEN, "forbidden");
    }
    if let Err(response) = ensure_board_visible_for(&state, db, auth.guild_id(), role).await {
        return response;
    }
    match upload_cache_accessible(&state, db, auth.guild_id(), &source_hash).await {
        Ok(access) => json_response(
            StatusCode::OK,
            serde_json::json!({ "cached": access.cached, "onBoard": access.on_board }),
        ),
        Err(response) => response,
    }
}

/// Handler for `PUT /overlay/media-board/uploads/{uploadId}/parts`.
pub async fn put_part(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    AxumPath(upload_id): AxumPath<String>,
    query: Result<Query<PartQuery>, QueryRejection>,
    body: Body,
) -> Response {
    if let Err(response) = ensure_writable(&auth) {
        return response;
    }
    let Some(offset) = query.ok().and_then(|Query(query)| query.offset) else {
        return invalid_payload("L’offset est requis.");
    };
    let Some((upload_id, slot)) = session_slot(&state, &auth, &upload_id) else {
        return upload_not_found();
    };
    let Ok(mut guard) = slot.session.try_lock() else {
        return upload_conflict("upload_busy", None);
    };
    let Some(session) = guard.as_mut() else {
        return upload_not_found();
    };
    let received = session.writer.received();
    if offset != received {
        return upload_conflict("upload_offset_mismatch", Some(received));
    }
    slot.touch();

    let part = tokio::select! {
        biased;
        () = slot.cancelled.notified() => Err(upload_not_found()),
        part = receive_part(session, body) => part,
    };
    match part {
        Ok(()) => {
            let received = session.writer.received();
            slot.touch();
            json_response(StatusCode::OK, serde_json::json!({ "received": received }))
        }
        Err(response) => {
            // The hash cannot go back: the session is over.
            *guard = None;
            state.uploads.remove(upload_id);
            response
        }
    }
}

/// Streams one part to the temporary file.
async fn receive_part(session: &mut UploadSession, body: Body) -> Result<(), Response> {
    let mut stream = body.into_data_stream();
    let mut part_bytes = 0_u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            tracing::debug!(error = %error, "partie d'upload interrompue");
            invalid_payload("Le corps de la requête n’a pas pu être lu.")
        })?;
        let length = chunk.len() as u64;
        part_bytes = part_bytes.saturating_add(length);
        if part_bytes > MAX_PART_BYTES {
            return Err(
                ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "part_too_large")
                    .detail("maxBytes", MAX_PART_BYTES)
                    .into_response(),
            );
        }
        if session.writer.received().saturating_add(length) > session.size {
            return Err(invalid_payload(
                "La requête contient plus d’octets que la taille déclarée.",
            ));
        }
        session.writer.append(&chunk).await.map_err(|error| {
            tracing::error!(error = %error, "écriture du fichier temporaire d'upload impossible");
            internal_error()
        })?;
        session.hasher.update(&chunk);
    }
    Ok(())
}

/// Handler for `POST /overlay/media-board/uploads/{uploadId}/complete`.
pub async fn complete_upload(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    AxumPath(upload_id): AxumPath<String>,
) -> Response {
    if let Err(response) = ensure_writable(&auth) {
        return response;
    }
    let Some((upload_id, slot)) = session_slot(&state, &auth, &upload_id) else {
        return upload_not_found();
    };
    let Ok(mut guard) = slot.session.try_lock() else {
        return upload_conflict("upload_busy", None);
    };
    let Some(session) = guard.take() else {
        return upload_not_found();
    };
    // Every exit removes the slot, including a future dropped while the montage
    // probe is awaited: the slot must not keep counting for `IDLE_TIMEOUT`.
    let mut cleanup = UploadSessionCleanup::new(&state.uploads, upload_id);
    if session.writer.received() != session.size {
        state.uploads.remove(upload_id);
        cleanup.defuse();
        return invalid_payload("Le fichier n’a pas été reçu en totalité.");
    }
    let UploadSession {
        target,
        montage_source,
        force_refresh,
        filename,
        content_type,
        title,
        play_text,
        size,
        hasher,
        writer,
        temp,
        watcher,
    } = session;

    if montage_source {
        writer.complete();
        // The extension only says what the file claims to be: decide the kind
        // from the real streams, so an audio-only `.mp4` is not put on the
        // video track and a file without any stream never reaches a render.
        // The session keeps counting against the guild quota until the source
        // is registered: a concurrent upload cannot take the slot being freed.
        let path = temp.file_path();
        let Some(kind) = probe_montage_kind(&state, &path).await else {
            tracing::debug!(
                filename = %filename,
                "média de montage sans flux lisible refusé"
            );
            state.uploads.remove(upload_id);
            cleanup.defuse();
            // `temp` is dropped here, deleting the received directory.
            return invalid_payload(MONTAGE_UNREADABLE_MESSAGE);
        };
        let path = temp.keep();
        let source_id = Uuid::new_v4();
        montage_sources()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                source_id,
                MontageSource {
                    path,
                    guild_id: auth.guild_id().clone(),
                    created: Instant::now(),
                    size,
                    kind,
                },
            );
        state.uploads.remove(upload_id);
        cleanup.defuse();
        return json_response(
            StatusCode::CREATED,
            serde_json::json!({ "sourceId": source_id }),
        );
    }

    state.uploads.remove(upload_id);
    cleanup.defuse();
    drop(cleanup);

    let ingestion_id = match state.ingestions.start(
        auth.guild_id().clone(),
        auth.client.id.as_uuid(),
        IngestionSource::upload(&filename),
        now(&state),
    ) {
        Ok(ingestion_id) => ingestion_id,
        Err(StartIngestionError::TooManyProcessing) => return too_many_ingestions(),
    };
    let file = writer.file();
    writer.complete();
    // The directory goes with the last reader of the file.
    spawn_ingestion(
        state,
        auth,
        ingestion_id.clone(),
        IngestionInput::Upload {
            file: UploadedFile {
                temp,
                file,
                filename,
                content_type,
                content_sha256: format!("{:x}", hasher.finalize()),
                force_refresh,
            },
            watcher,
        },
        target,
        title,
        play_text,
    );
    json_response(
        StatusCode::ACCEPTED,
        serde_json::json!({ "ingestionId": ingestion_id }),
    )
}

/// Handler for `DELETE /overlay/media-board/uploads/{uploadId}`.
///
/// A part still being received is stopped, and whatever reads the file fails.
pub async fn cancel_upload(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    AxumPath(upload_id): AxumPath<String>,
) -> Response {
    let Some((upload_id, slot)) = session_slot(&state, &auth, &upload_id) else {
        return upload_not_found();
    };
    drop(slot);
    state.uploads.cancel(upload_id);
    StatusCode::NO_CONTENT.into_response()
}

/// Looks up a session of the caller from the raw path segment.
fn session_slot(
    state: &AppState,
    auth: &AuthedOverlayClient,
    raw: &str,
) -> Option<(Uuid, Arc<SessionSlot>)> {
    let upload_id = Uuid::parse_str(raw.trim()).ok()?;
    state
        .uploads
        .get(upload_id, auth)
        .map(|slot| (upload_id, slot))
}

fn non_blank(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Validates the original filename without ever using it as a path.
fn validate_filename(raw: Option<&str>) -> Result<String, Response> {
    let Some(raw) = raw else {
        return Err(invalid_payload("Le nom du fichier est requis."));
    };
    let filename = raw.trim();
    if filename.is_empty() {
        return Err(invalid_payload("Le nom du fichier est requis."));
    }
    if filename.chars().count() > MAX_FILENAME_CHARS {
        return Err(invalid_payload(
            "Le nom du fichier est trop long (255 caractères au maximum).",
        ));
    }
    if filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.chars().any(char::is_control)
    {
        return Err(invalid_payload("Le nom du fichier est invalide."));
    }
    Ok(filename.to_owned())
}

/// Default title: filename without its last extension.
fn default_title(filename: &str) -> String {
    filename
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .filter(|stem| !stem.is_empty())
        .unwrap_or(filename)
        .to_owned()
}

/// Kind of a video or a sound, from its filename extension; `None` for
/// anything else.
///
/// This is a cheap gate: the real kind is decided from the streams once bytes
/// are on disk.
fn kind_from_extension(filename: &str) -> Option<MediaKind> {
    let extension = Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())?
        .to_ascii_lowercase();
    match extension.as_str() {
        "mp4" | "mov" | "m4v" | "mkv" | "webm" | "avi" => Some(MediaKind::Video),
        "mp3" | "wav" | "ogg" | "m4a" | "aac" | "flac" | "opus" => Some(MediaKind::Audio),
        _ => None,
    }
}

/// Kind of a completed montage upload, decided by `ffprobe` on its streams.
///
/// A video stream wins over an audio stream (a video with sound is a video); a
/// lone audio stream is an audio; an embedded cover does not count as a video
/// stream (`ProbeInfo::has_video` already excludes it). `None` when the file
/// has neither stream or cannot be probed: the caller refuses it.
async fn probe_montage_kind(state: &AppState, path: &Path) -> Option<MediaKind> {
    let config = crate::media::settings::media_config_for_state(state);
    match lc_media::probe::probe(&config.tools.ffprobe, path, lc_media::probe::PROBE_TIMEOUT).await
    {
        Ok(info) if info.has_video => Some(MediaKind::Video),
        Ok(info) if info.has_audio => Some(MediaKind::Audio),
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "sonde ffprobe d'un média de montage impossible"
            );
            None
        }
    }
}

/// Maps upload ingestion errors for the asynchronous `media.ingestion` report.
///
/// An unsupported type is distinguishable (`UNSUPPORTED_SOURCE`) →
/// `unsupported_media`; other media errors keep the board vocabulary
/// (`media_ingestion_failed`, `internal_error`).
pub(super) fn upload_service_failure(service_error: &MediaServiceError) -> IngestionFailure {
    if service_error.media_code() == Some(MediaErrorCode::UnsupportedSource) {
        return IngestionFailure {
            code: "unsupported_media",
            message: None,
        };
    }
    super::media_board::media_service_failure(service_error)
}

/// `400 invalid_payload` with a message.
fn invalid_payload(message: &'static str) -> Response {
    ApiError::invalid_payload()
        .with_message(message)
        .into_response()
}

/// `415 unsupported_media`: the extension can never be used in a montage.
fn unsupported_montage_format() -> Response {
    ApiError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media")
        .with_message(MONTAGE_FORMAT_MESSAGE)
        .into_response()
}

/// `429 montage_sources_full`: the guild reached a montage-source cap.
fn montage_sources_full() -> Response {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "montage_sources_full")
        .with_message(MONTAGE_FULL_MESSAGE)
        .into_response()
}

/// `413 payload_too_large` with the server's limit.
fn payload_too_large(max_bytes: u64) -> Response {
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
        .detail("maxBytes", max_bytes)
        .into_response()
}

/// `404 upload_not_found`.
fn upload_not_found() -> Response {
    ApiError::new(StatusCode::NOT_FOUND, "upload_not_found").into_response()
}

/// `409` with the bytes already received when known.
fn upload_conflict(code: &'static str, received: Option<u64>) -> Response {
    let error = ApiError::new(StatusCode::CONFLICT, code);
    match received {
        Some(received) => error.detail("received", received).into_response(),
        None => error.into_response(),
    }
}

/// A file uploaded only for a montage, kept until the composition reads it.
#[derive(Clone)]
pub(super) struct MontageSource {
    /// Path of the temporary file.
    path: PathBuf,
    /// Guild that uploaded it: another guild must never read it.
    guild_id: GuildId,
    /// When it was received, for the idle cleanup.
    created: Instant,
    /// Declared size, for the guild's byte cap.
    size: u64,
    /// Kind decided from the probed streams, used by the composition.
    kind: MediaKind,
}

impl MontageSource {
    /// Directory holding the source file, as protected from the sweep.
    fn directory(&self) -> Option<PathBuf> {
        self.path.parent().map(Path::to_path_buf)
    }
}

/// Upper bound for a montage source left unused by a crashed editor.
const MONTAGE_SOURCE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Delay between two upload-cleanup passes.
const UPLOAD_CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Starts the upload cleanup worker: one pass now, then every hour.
///
/// The pass expires unused montage sources and sweeps upload directories left
/// in the system temporary folder by a crash. The returned handle is detached
/// by the caller: the worker stops with the runtime.
pub fn spawn_upload_cleanup() -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            // Directory scans and deletions block: off the async workers.
            let pass = tokio::task::spawn_blocking(|| {
                let expired = {
                    let mut sources = montage_sources()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    expire_montage_sources(&mut sources, Instant::now())
                };
                // The registry lock is released: the directories are deleted
                // without blocking a compose request.
                for source in expired {
                    remove_montage_dir(&source.path);
                }
                sweep_stale_upload_dirs(&std::env::temp_dir(), SystemTime::now())
            })
            .await;
            match pass {
                Ok(0) => {}
                Ok(removed) => tracing::info!(removed, "dossiers d'upload périmés supprimés"),
                Err(error) => tracing::warn!(%error, "nettoyage des uploads interrompu"),
            }
            tokio::time::sleep(UPLOAD_CLEANUP_INTERVAL).await;
        }
    })
}

/// One montage source taken out of the registry by a render.
///
/// The source directory stays in the in-use set until this guard is released,
/// so [`sweep_stale_upload_dirs`] never deletes a file a running render is
/// still reading. Dropping the guard only releases the protection: the holder
/// decides whether the source goes back to the registry (failed render) or is
/// deleted (successful render).
struct TakenMontageSource {
    id: Uuid,
    source: MontageSource,
    /// `false` once the holder released the directory under the lock.
    protected: bool,
}

impl TakenMontageSource {
    /// Releases the in-use protection; the caller holds the in-use set lock.
    fn release(&mut self, in_use: &mut HashMap<PathBuf, InUseMontageSource>) {
        if !self.protected {
            return;
        }
        if let Some(directory) = self.source.directory() {
            in_use.remove(&directory);
        }
        self.protected = false;
    }
}

impl Drop for TakenMontageSource {
    fn drop(&mut self) {
        if !self.protected {
            return;
        }
        let mut in_use = montage_in_use()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.release(&mut in_use);
    }
}

/// Montage sources taken out of the registry by one compose request.
///
/// A request refused before its render (unknown item, invalid recipe, too many
/// ingestions...) gives its sources back on drop: the editor fixes the recipe
/// and exports again with the same files, and an abandoned source still ends
/// with the TTL or `DELETE .../montage-sources/{sourceId}`. The guard is handed
/// to the ingestion task: [`Self::finish`] deletes the files of a successful
/// render, while any failure drops it and returns the sources to the registry.
pub(super) struct TempMontageSources(Vec<TakenMontageSource>);

impl TempMontageSources {
    pub(super) fn new() -> Self {
        Self(Vec::new())
    }

    /// Takes the montage source `raw_id` of `guild_id` for this request: its
    /// path and kind, or `None` when it is unknown, expired, already taken or
    /// uploaded by another guild.
    pub(super) fn take(
        &mut self,
        raw_id: &str,
        guild_id: &GuildId,
    ) -> Option<(PathBuf, MediaKind)> {
        let taken = take_montage_source(raw_id, guild_id)?;
        let answer = (taken.source.path.clone(), taken.source.kind);
        self.0.push(taken);
        Some(answer)
    }

    /// The render succeeded: deletes the temporary directories and forgets the
    /// sources. A failure path must drop the guard instead, which gives the
    /// sources back to the registry for a retry.
    pub(super) fn finish(mut self) {
        // The deletion may block: it runs on the blocking pool when the caller
        // is a tokio worker, and the in-use protection is held until it does.
        delete_taken_montage_sources(std::mem::take(&mut self.0));
    }
}

impl Drop for TempMontageSources {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let mut to_delete = Vec::new();
        // Both locks are held while the sources go back and lose their in-use
        // protection: the sweep cannot observe a taken source in neither set.
        {
            let mut sources = montage_sources()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut in_use = montage_in_use()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for mut taken in std::mem::take(&mut self.0) {
                let discarded = taken
                    .source
                    .directory()
                    .and_then(|directory| in_use.get(&directory))
                    .is_some_and(|entry| entry.discarded);
                if discarded {
                    // The guard stays armed so its in-use entry protects the
                    // directory until the blocking deletion has run.
                    to_delete.push(taken);
                } else {
                    sources.insert(taken.id, taken.source.clone());
                    taken.release(&mut in_use);
                }
            }
        }
        // The locks are released: a discarded source is deleted off the worker
        // instead of going back to the registry for the rest of its TTL.
        delete_taken_montage_sources(to_delete);
    }
}

fn montage_sources() -> &'static StdMutex<HashMap<Uuid, MontageSource>> {
    static SOURCES: OnceLock<StdMutex<HashMap<Uuid, MontageSource>>> = OnceLock::new();
    SOURCES.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// A montage source taken out of the registry by a running render.
///
/// It keeps counting in its guild's quota and stays protected from the sweep
/// until the render ends.
struct InUseMontageSource {
    /// Registry id, so a discard can mark the source while the render runs.
    id: Uuid,
    guild_id: GuildId,
    size: u64,
    /// `true` once [`discard_montage_source`] asked for its deletion: a failed
    /// render deletes it instead of putting it back into the registry.
    discarded: bool,
}

/// Directories a running render reads: the sweep must leave them alone.
///
/// Each entry also carries the guild and size of its source, so a taken source
/// keeps counting against the guild quota while its render runs.
fn montage_in_use() -> &'static StdMutex<HashMap<PathBuf, InUseMontageSource>> {
    static IN_USE: OnceLock<StdMutex<HashMap<PathBuf, InUseMontageSource>>> = OnceLock::new();
    IN_USE.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Count and declared bytes of the registered sources of `guild_id`.
fn registered_usage(sources: &HashMap<Uuid, MontageSource>, guild_id: &GuildId) -> (usize, u64) {
    sources
        .values()
        .filter(|source| &source.guild_id == guild_id)
        .fold((0, 0), |(count, bytes), source| {
            (count + 1, bytes.saturating_add(source.size))
        })
}

/// Count and declared bytes of the sources a running render took out of
/// `guild_id`'s registry.
fn in_use_usage(in_use: &HashMap<PathBuf, InUseMontageSource>, guild_id: &GuildId) -> (usize, u64) {
    in_use
        .values()
        .filter(|entry| &entry.guild_id == guild_id)
        .fold((0, 0), |(count, bytes), entry| {
            (count + 1, bytes.saturating_add(entry.size))
        })
}

/// Count and declared bytes the guild holds in the registry and in its running
/// renders.
///
/// The caller must hold the registry lock: the two sets change under it, so a
/// source is never counted twice or forgotten in between. The in-use lock is
/// taken here, in the same order as the sweep and a source take.
fn registered_and_rendered_usage(
    sources: &HashMap<Uuid, MontageSource>,
    guild_id: &GuildId,
) -> (usize, u64) {
    let (count, bytes) = registered_usage(sources, guild_id);
    let in_use = montage_in_use()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (in_use_count, in_use_bytes) = in_use_usage(&in_use, guild_id);
    (
        count.saturating_add(in_use_count),
        bytes.saturating_add(in_use_bytes),
    )
}

/// `true` once a montage source received at `created` has outlived
/// [`MONTAGE_SOURCE_TTL`].
fn is_expired(created: Instant, now: Instant) -> bool {
    now.duration_since(created) > MONTAGE_SOURCE_TTL
}

/// Removes every montage source older than [`MONTAGE_SOURCE_TTL`] at `now`.
///
/// The expired sources are returned, not deleted: the caller releases the lock
/// before touching the disk.
fn expire_montage_sources(
    sources: &mut HashMap<Uuid, MontageSource>,
    now: Instant,
) -> Vec<MontageSource> {
    let expired: Vec<Uuid> = sources
        .iter()
        .filter(|(_, source)| is_expired(source.created, now))
        .map(|(id, _)| *id)
        .collect();
    expired
        .into_iter()
        .filter_map(|id| sources.remove(&id))
        .collect()
}

/// Expires the registered montage sources and deletes their directories once
/// the registry lock is released.
fn expire_registered_montage_sources() {
    let expired = {
        let mut sources = montage_sources()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        expire_montage_sources(&mut sources, Instant::now())
    };
    // The lock is released: a blocking deletion cannot hold a compose request.
    delete_montage_directories(expired);
}

/// Deletes the directories of montage sources no longer registered nor read by
/// a render.
///
/// A filesystem deletion blocks: it runs on the blocking pool when a runtime is
/// present, and inline without one (a plain `#[test]`). Fire and forget: a
/// failed deletion is logged by [`remove_montage_dir`].
fn delete_montage_directories(sources: Vec<MontageSource>) {
    if sources.is_empty() {
        return;
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        drop(tokio::task::spawn_blocking(move || {
            for source in sources {
                remove_montage_dir(&source.path);
            }
        }));
    } else {
        for source in sources {
            remove_montage_dir(&source.path);
        }
    }
}

/// Deletes the directories of the sources a render released, off the worker.
///
/// The guards keep their in-use protection until the blocking deletion runs:
/// the sweep cannot delete a directory an unfinished deletion still owns.
fn delete_taken_montage_sources(taken: Vec<TakenMontageSource>) {
    if taken.is_empty() {
        return;
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        drop(tokio::task::spawn_blocking(move || {
            for source in taken {
                remove_montage_dir(&source.source.path);
            }
        }));
    } else {
        for source in taken {
            remove_montage_dir(&source.source.path);
        }
    }
}

/// Takes a montage source uploaded by `guild_id`, if it still exists.
///
/// The entry is consumed: a source belongs to a single composition. Expired
/// entries are removed and their directory deleted before the lookup. The
/// returned source is protected from the sweep until the guard is dropped.
fn take_montage_source(raw_id: &str, guild_id: &GuildId) -> Option<TakenMontageSource> {
    let source_id = raw_id.trim().parse::<Uuid>().ok()?;
    let (taken, expired) = {
        let mut sources = montage_sources()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired = expire_montage_sources(&mut sources, Instant::now());
        let taken = match sources.get(&source_id) {
            Some(source) if source.guild_id == *guild_id => sources.remove(&source_id),
            _ => None,
        };
        if let Some(source) = taken.as_ref() {
            // Marked before the registry lock is released: the sweep can never
            // see the entry in neither set.
            let mut in_use = montage_in_use()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(directory) = source.directory() {
                in_use.insert(
                    directory,
                    InUseMontageSource {
                        id: source_id,
                        guild_id: source.guild_id.clone(),
                        size: source.size,
                        discarded: false,
                    },
                );
            }
        }
        (taken, expired)
    };
    // The registry lock is released: expired directories are deleted without
    // blocking another compose request.
    delete_montage_directories(expired);
    taken.map(|source| TakenMontageSource {
        id: source_id,
        source,
        protected: true,
    })
}

/// Gives up a montage source that will never be rendered (editor closed).
///
/// A source still registered is removed and its directory deleted. A source
/// already taken by a running render is marked: when that render fails and the
/// guard drops, the source is deleted instead of going back to the registry
/// for the rest of its TTL. The route stays idempotent (`204`).
pub(super) fn discard_montage_source(raw_id: &str, guild_id: &GuildId) -> bool {
    let Ok(source_id) = raw_id.trim().parse::<Uuid>() else {
        return false;
    };
    let (discarded, marked) = {
        // Lock order: the registry, then the in-use set. The registry lock
        // keeps a take from moving the source between the two lookups.
        let mut sources = montage_sources()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match sources.get(&source_id) {
            Some(source) if source.guild_id == *guild_id => (sources.remove(&source_id), false),
            _ => {
                let mut in_use = montage_in_use()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let marked = match in_use
                    .values_mut()
                    .find(|entry| entry.id == source_id && entry.guild_id == *guild_id)
                {
                    Some(entry) => {
                        entry.discarded = true;
                        true
                    }
                    None => false,
                };
                (None, marked)
            }
        }
    };
    // The registry and in-use locks are released before the blocking deletion.
    match discarded {
        Some(source) => {
            remove_montage_dir(&source.path);
            true
        }
        None => marked,
    }
}

/// Deletes the temporary file of a montage source once the render is over.
pub(super) fn remove_montage_dir(path: &std::path::Path) {
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::remove_dir_all(parent) {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(
                    path = %parent.display(),
                    error = %error,
                    "nettoyage d'un média de montage impossible"
                );
            }
        }
    }
}

/// Removes upload directories left in `base` by a crashed process.
///
/// Only direct child directories (never symlinks) whose name starts with
/// [`UPLOAD_TEMP_PREFIX`] are considered. A directory is stale when both it and
/// its direct files are older than [`MONTAGE_SOURCE_TTL`] at `now`; a live
/// upload is always younger, a source still registered in [`montage_sources`]
/// is always kept, and so is a source a running render took out of it
/// ([`montage_in_use`]). Returns the number of directories removed; a deletion
/// failure is logged and does not stop the sweep.
fn sweep_stale_upload_dirs(base: &std::path::Path, now: SystemTime) -> usize {
    let Some(cutoff) = now.checked_sub(MONTAGE_SOURCE_TTL) else {
        return 0;
    };
    // Owned copies: neither lock is held during the disk scan, which a compose
    // request would otherwise wait for. Both are taken in the same order as the
    // other users of the registry.
    let (registered, in_use): (HashSet<PathBuf>, HashSet<PathBuf>) = {
        let sources = montage_sources()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let in_use = montage_in_use()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            sources
                .values()
                .filter_map(MontageSource::directory)
                .collect(),
            in_use.keys().cloned().collect(),
        )
    };
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return 0,
        Err(error) => {
            tracing::warn!(
                path = %base.display(),
                error = %error,
                "lecture du dossier temporaire d'upload impossible"
            );
            return 0;
        }
    };

    let mut removed = 0;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(error = %error, "entrée du dossier temporaire illisible");
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                tracing::warn!(
                    path = %entry.path().display(),
                    error = %error,
                    "type d'entrée temporaire illisible"
                );
                continue;
            }
        };
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(UPLOAD_TEMP_PREFIX)
        {
            continue;
        }
        let path = entry.path();
        if registered.contains(&path) || in_use.contains(&path) {
            continue;
        }
        let Some(newest) = newest_upload_modification(&path) else {
            continue;
        };
        if newest >= cutoff {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "nettoyage d'un dossier temporaire d'upload impossible"
                );
            }
        }
    }
    removed
}

/// Newest modification time of `directory` itself and its direct files.
fn newest_upload_modification(directory: &std::path::Path) -> Option<SystemTime> {
    let mut newest = std::fs::metadata(directory).ok()?.modified().ok()?;
    let entries = std::fs::read_dir(directory).ok()?;
    for entry in entries {
        let entry = entry.ok()?;
        let file_type = entry.file_type().ok()?;
        if !file_type.is_file() {
            continue;
        }
        let modified = entry.metadata().ok()?.modified().ok()?;
        if modified > newest {
            newest = modified;
        }
    }
    Some(newest)
}

/// Temporary upload directory, removed on drop.
///
/// Owned by the upload session until the whole file is received, then moved
/// into the detached ingestion task.
pub(super) struct UploadTempDir {
    path: PathBuf,
    /// Set once the directory has another owner.
    kept: AtomicBool,
}

impl UploadTempDir {
    /// Creates a unique directory under the system temporary directory
    /// (TMP/TEMP), the same space as `lc-media` downloads.
    pub(super) async fn create() -> io::Result<Self> {
        let base = std::env::temp_dir();
        for _ in 0..TEMP_CREATE_ATTEMPTS {
            let path = base.join(format!("{UPLOAD_TEMP_PREFIX}{}", Uuid::new_v4()));
            match tokio::fs::create_dir(&path).await {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        kept: AtomicBool::new(false),
                    })
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "aucun nom de dossier temporaire d'upload disponible",
        ))
    }

    /// Path of the temporary file written while streaming.
    pub(super) fn file_path(&self) -> PathBuf {
        self.path.join("upload.bin")
    }

    /// Gives up the automatic deletion: the caller now owns the directory.
    pub(super) fn keep(&self) -> PathBuf {
        self.kept.store(true, Ordering::Release);
        self.file_path()
    }
}

impl Drop for UploadTempDir {
    fn drop(&mut self) {
        if self.kept.load(Ordering::Acquire) {
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %error,
                    "nettoyage du dossier temporaire d'upload impossible"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::time::SystemTime;

    use super::*;

    fn source_for(guild_id: &GuildId) -> (Uuid, PathBuf) {
        let directory = std::env::temp_dir().join(format!("lc-montage-test-{}", Uuid::new_v4()));
        assert!(std::fs::create_dir_all(&directory).is_ok());
        let path = directory.join("upload.bin");
        assert!(std::fs::write(&path, b"contenu").is_ok());
        let id = Uuid::new_v4();
        let mut sources = match montage_sources().lock() {
            Ok(sources) => sources,
            Err(poisoned) => poisoned.into_inner(),
        };
        sources.insert(
            id,
            MontageSource {
                path: path.clone(),
                guild_id: guild_id.clone(),
                created: Instant::now(),
                size: 7,
                kind: MediaKind::Audio,
            },
        );
        (id, path)
    }

    #[test]
    fn a_montage_source_is_readable_once_by_its_guild() {
        let guild = GuildId::generate();
        let other_guild = GuildId::generate();
        let (id, path) = source_for(&guild);
        let raw = id.to_string();

        assert!(
            take_montage_source(&raw, &other_guild).is_none(),
            "une autre guilde ne doit pas lire la source"
        );
        let taken = take_montage_source(&raw, &guild);
        assert!(taken.is_some(), "la source appartient à la guilde");
        if let Some(taken) = taken {
            assert_eq!(taken.id, id);
            assert_eq!(taken.source.path, path);
            assert_eq!(taken.source.kind, MediaKind::Audio);
        }
        assert!(
            take_montage_source(&raw, &guild).is_none(),
            "source consommée"
        );
        remove_montage_dir(&path);
    }

    #[test]
    fn a_refused_request_gives_its_sources_back() {
        let guild = GuildId::generate();
        let (id, path) = source_for(&guild);
        let raw = id.to_string();
        {
            let mut request = TempMontageSources::new();
            assert_eq!(
                request.take(&raw, &guild),
                Some((path.clone(), MediaKind::Audio))
            );
            assert!(request.take(&raw, &guild).is_none(), "déjà prise");
        }
        assert!(path.exists(), "un refus ne supprime pas le fichier");
        assert!(
            take_montage_source(&raw, &guild).is_some(),
            "la source refusée est rendue au registre"
        );
        remove_montage_dir(&path);
    }

    #[test]
    fn a_successful_render_deletes_its_sources_and_forgets_them() {
        let guild = GuildId::generate();
        let (id, path) = source_for(&guild);
        let raw = id.to_string();
        let mut render = TempMontageSources::new();
        assert!(render.take(&raw, &guild).is_some());
        render.finish();
        assert!(!path.exists(), "un rendu réussi supprime le fichier");
        assert!(
            take_montage_source(&raw, &guild).is_none(),
            "un rendu réussi ne rend pas la source"
        );
    }

    #[tokio::test]
    async fn a_montage_source_taken_by_a_render_still_counts_against_its_guild_quota() {
        let harness = crate::http::overlay::guild_tests::Harness::new().await;
        let guild = GuildId::generate();
        // Two sources fill the guild's quota exactly.
        let quota = MontageQuota {
            max_sources: 2,
            max_bytes: 1024,
        };
        let (first_id, first_path) = source_for(&guild);
        let (second_id, second_path) = source_for(&guild);
        assert!(!montage_has_room(&harness.state, &guild, 1, quota));

        let mut render = TempMontageSources::new();
        assert!(render.take(&first_id.to_string(), &guild).is_some());
        // The source left the registry but its render still reads the file: it
        // must keep its slot, otherwise the guild could exceed its cap.
        assert!(!montage_has_room(&harness.state, &guild, 1, quota));

        drop(render);
        // The failed render gave the source back: the quota never went above
        // its cap while the source was held.
        let (count, _bytes) = {
            let sources = montage_sources()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            registered_usage(&sources, &guild)
        };
        assert_eq!(count, 2, "la source rendue compte de nouveau");
        assert!(!montage_has_room(&harness.state, &guild, 1, quota));

        for id in [first_id, second_id] {
            drop(take_montage_source(&id.to_string(), &guild));
        }
        remove_montage_dir(&first_path);
        remove_montage_dir(&second_path);
    }

    #[tokio::test]
    async fn an_expired_montage_source_no_longer_counts_against_the_quota() {
        let harness = crate::http::overlay::guild_tests::Harness::new().await;
        let guild = GuildId::generate();
        let quota = MontageQuota {
            max_sources: 1,
            max_bytes: 1024,
        };
        let (id, path) = source_for(&guild);
        {
            let mut sources = montage_sources()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sources.get_mut(&id).expect("source enregistrée").created =
                Instant::now() - MONTAGE_SOURCE_TTL - Duration::from_secs(60);
        }

        // The only source is expired: it no longer holds the guild's slot.
        assert!(montage_has_room(&harness.state, &guild, 1, quota));

        let registered = montage_sources()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&id);
        assert!(!registered, "la source expirée est retirée du registre");
        let deadline = Instant::now() + Duration::from_secs(5);
        while path.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !path.exists(),
            "le dossier de la source expirée est supprimé"
        );
    }

    #[test]
    fn a_discard_while_a_montage_render_holds_a_source_deletes_it_on_failure() {
        let guild = GuildId::generate();
        let (id, path) = source_for(&guild);
        let raw = id.to_string();
        {
            let mut render = TempMontageSources::new();
            assert!(render.take(&raw, &guild).is_some());
            // The source is already out of the registry: the discard must mark
            // the running render instead of being a no-op.
            assert!(
                discard_montage_source(&raw, &guild),
                "un rejet pendant le rendu est pris en compte"
            );
            assert!(path.exists(), "le rendu lit encore le fichier");
        }
        // The render failed after the discard: the source is deleted instead of
        // going back to the registry for the rest of its TTL.
        assert!(
            !path.exists(),
            "le rejet supprime le fichier au lieu de le rendre"
        );
        assert!(
            take_montage_source(&raw, &guild).is_none(),
            "une source rejetée ne revient pas au registre"
        );
    }

    #[test]
    fn a_discard_from_another_guild_does_not_mark_a_taken_montage_source() {
        let guild = GuildId::generate();
        let other_guild = GuildId::generate();
        let (id, path) = source_for(&guild);
        let raw = id.to_string();
        {
            let mut render = TempMontageSources::new();
            assert!(render.take(&raw, &guild).is_some());
            assert!(
                !discard_montage_source(&raw, &other_guild),
                "une autre guilde ne rejette pas la source prise"
            );
            assert!(path.exists(), "le rendu lit encore le fichier");
        }
        // The failed render gives the source back to its own guild: the foreign
        // discard neither deleted nor marked it.
        assert!(path.exists(), "une autre guilde ne supprime pas le fichier");
        assert!(
            take_montage_source(&raw, &guild).is_some(),
            "la source non rejetée revient au registre de sa guilde"
        );
        remove_montage_dir(&path);
    }

    #[test]
    fn a_discard_of_another_id_does_not_mark_a_taken_montage_source() {
        let guild = GuildId::generate();
        let (id, path) = source_for(&guild);
        let raw = id.to_string();
        let unknown = Uuid::new_v4().to_string();
        {
            let mut render = TempMontageSources::new();
            assert!(render.take(&raw, &guild).is_some());
            assert!(
                !discard_montage_source(&unknown, &guild),
                "un identifiant inconnu ne rejette pas la source prise"
            );
            assert!(path.exists(), "le rendu lit encore le fichier");
        }
        // The failed render gives the source back: the unknown id was not
        // matched against the in-use entry of this guild.
        assert!(
            path.exists(),
            "un autre identifiant ne supprime pas le fichier"
        );
        assert!(
            take_montage_source(&raw, &guild).is_some(),
            "la source non rejetée revient au registre"
        );
        remove_montage_dir(&path);
    }

    #[test]
    fn a_failed_montage_render_returns_a_source_that_was_not_discarded() {
        let guild = GuildId::generate();
        let (id, path) = source_for(&guild);
        let raw = id.to_string();
        {
            let mut render = TempMontageSources::new();
            assert!(render.take(&raw, &guild).is_some());
        }
        assert!(path.exists(), "un échec ne supprime pas le fichier");
        assert!(
            take_montage_source(&raw, &guild).is_some(),
            "la source est rendue au registre pour un réessai"
        );
        remove_montage_dir(&path);
    }

    #[test]
    fn a_dropped_upload_cleanup_removes_the_session_unless_defused() {
        let uploads = UploadSessions::default();
        let upload_id = Uuid::new_v4();
        let dir = tempfile::TempDir::new().unwrap();
        let (_writer, file) = growing_file(dir.path().join("upload.bin")).unwrap();
        let insert_slot = |uploads: &UploadSessions| {
            uploads.slots.lock().unwrap().insert(
                upload_id,
                Arc::new(SessionSlot {
                    guild_id: GuildId::generate(),
                    client_id: Uuid::new_v4(),
                    montage_source: true,
                    size: 7,
                    touched: StdMutex::new(Instant::now()),
                    cancelled: Notify::new(),
                    file: file.clone(),
                    session: tokio::sync::Mutex::new(None),
                }),
            );
        };

        insert_slot(&uploads);
        {
            let _cleanup = UploadSessionCleanup::new(&uploads, upload_id);
        }
        assert_eq!(uploads.len(), 0, "un abandon retire la session");

        insert_slot(&uploads);
        {
            let mut cleanup = UploadSessionCleanup::new(&uploads, upload_id);
            cleanup.defuse();
        }
        assert_eq!(uploads.len(), 1, "une session désarmée reste ouverte");
        uploads.remove(upload_id);
    }

    #[test]
    fn a_taken_source_is_not_swept_while_its_render_runs() {
        let base = tempfile::TempDir::new().expect("dossier temporaire");
        let guild = GuildId::generate();
        let directory = base
            .path()
            .join(format!("{UPLOAD_TEMP_PREFIX}{}", Uuid::new_v4()));
        assert!(std::fs::create_dir_all(&directory).is_ok());
        let path = directory.join("upload.bin");
        assert!(std::fs::write(&path, b"taken").is_ok());
        let id = Uuid::new_v4();
        {
            let mut sources = montage_sources()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sources.insert(
                id,
                MontageSource {
                    path: path.clone(),
                    guild_id: guild.clone(),
                    created: Instant::now(),
                    size: 5,
                    kind: MediaKind::Audio,
                },
            );
        }
        let raw = id.to_string();
        let taken = take_montage_source(&raw, &guild).expect("source prise");
        let later = SystemTime::now() + MONTAGE_SOURCE_TTL + Duration::from_secs(60);

        assert_eq!(
            sweep_stale_upload_dirs(base.path(), later),
            0,
            "un média lu par un rendu n'est pas balayé"
        );
        assert!(path.exists());

        drop(taken);
        assert_eq!(
            sweep_stale_upload_dirs(base.path(), later),
            1,
            "le média redevient balayable une fois le rendu fini"
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_montage_source_expires_six_hours_after_its_upload() {
        let created = Instant::now();
        let six_hours = Duration::from_secs(6 * 60 * 60);
        let minute = Duration::from_secs(60);
        assert!(!is_expired(created, created + six_hours - minute));
        assert!(!is_expired(created, created + six_hours));
        assert!(is_expired(created, created + six_hours + minute));
    }

    #[test]
    fn expired_montage_sources_are_removed_with_their_directory() {
        let base = tempfile::TempDir::new().expect("dossier temporaire");
        let guild = GuildId::generate();
        let created = Instant::now();
        let mut sources = HashMap::new();

        let old_dir = base
            .path()
            .join(format!("lc-montage-test-{}", Uuid::new_v4()));
        assert!(std::fs::create_dir_all(&old_dir).is_ok());
        let old_file = old_dir.join("upload.bin");
        assert!(std::fs::write(&old_file, b"old").is_ok());
        let old_id = Uuid::new_v4();
        sources.insert(
            old_id,
            MontageSource {
                path: old_file.clone(),
                guild_id: guild.clone(),
                created,
                size: 3,
                kind: MediaKind::Audio,
            },
        );

        let young_dir = base
            .path()
            .join(format!("lc-montage-test-{}", Uuid::new_v4()));
        assert!(std::fs::create_dir_all(&young_dir).is_ok());
        let young_file = young_dir.join("upload.bin");
        assert!(std::fs::write(&young_file, b"young").is_ok());
        let young_id = Uuid::new_v4();
        sources.insert(
            young_id,
            MontageSource {
                path: young_file.clone(),
                guild_id: guild,
                created: created + Duration::from_secs(60),
                size: 5,
                kind: MediaKind::Audio,
            },
        );

        let expired = expire_montage_sources(
            &mut sources,
            created + MONTAGE_SOURCE_TTL + Duration::from_secs(60),
        );
        for source in &expired {
            remove_montage_dir(&source.path);
        }

        assert!(!sources.contains_key(&old_id), "entrée expirée retirée");
        assert!(!old_file.exists(), "dossier expiré supprimé");
        assert!(
            sources.contains_key(&young_id),
            "une entrée plus jeune reste"
        );
        assert!(young_file.exists(), "le fichier plus jeune reste");
    }

    #[test]
    fn sweep_removes_only_stale_unregistered_upload_directories() {
        let base = tempfile::TempDir::new().expect("dossier temporaire");
        let guild = GuildId::generate();

        let first_upload = base
            .path()
            .join(format!("{UPLOAD_TEMP_PREFIX}{}", Uuid::new_v4()));
        assert!(std::fs::create_dir_all(&first_upload).is_ok());
        assert!(std::fs::write(first_upload.join("upload.bin"), b"first").is_ok());

        let second_upload = base
            .path()
            .join(format!("{UPLOAD_TEMP_PREFIX}{}", Uuid::new_v4()));
        assert!(std::fs::create_dir_all(&second_upload).is_ok());
        assert!(std::fs::write(second_upload.join("upload.bin"), b"second").is_ok());

        let unprefixed = base.path().join(format!("other-{}", Uuid::new_v4()));
        assert!(std::fs::create_dir_all(&unprefixed).is_ok());
        assert!(std::fs::write(unprefixed.join("upload.bin"), b"other").is_ok());

        let prefixed_file = base
            .path()
            .join(format!("{UPLOAD_TEMP_PREFIX}regular-file"));
        assert!(std::fs::write(&prefixed_file, b"not a directory").is_ok());

        let registered = base.path().join(format!("{UPLOAD_TEMP_PREFIX}registered"));
        assert!(std::fs::create_dir_all(&registered).is_ok());
        let registered_file = registered.join("upload.bin");
        assert!(std::fs::write(&registered_file, b"registered").is_ok());
        let registered_id = Uuid::new_v4();
        {
            let mut sources = montage_sources()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sources.insert(
                registered_id,
                MontageSource {
                    path: registered_file.clone(),
                    guild_id: guild,
                    created: Instant::now(),
                    size: 10,
                    kind: MediaKind::Audio,
                },
            );
        }

        assert_eq!(
            sweep_stale_upload_dirs(base.path(), SystemTime::now()),
            0,
            "aucun dossier n'est encore périmé"
        );
        assert!(first_upload.exists());
        assert!(second_upload.exists());

        assert_eq!(
            sweep_stale_upload_dirs(
                base.path(),
                SystemTime::now() + MONTAGE_SOURCE_TTL + Duration::from_secs(60),
            ),
            2,
            "les deux dossiers d'upload non enregistrés sont périmés"
        );
        assert!(!first_upload.exists());
        assert!(!second_upload.exists());
        assert!(unprefixed.exists(), "un dossier sans préfixe est ignoré");
        assert!(
            prefixed_file.exists(),
            "un fichier préfixé n'est pas un dossier"
        );
        assert!(
            registered_file.exists(),
            "un dossier enregistré dans le registre est conservé"
        );

        {
            let mut sources = montage_sources()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sources.remove(&registered_id);
        }
    }

    #[tokio::test]
    async fn a_kept_upload_directory_outlives_its_session() {
        let created = UploadTempDir::create().await;
        assert!(created.is_ok(), "dossier temporaire");
        let Ok(temp) = created else { return };
        assert!(std::fs::write(temp.file_path(), b"contenu").is_ok());
        let path = temp.keep();
        assert!(path.ends_with("upload.bin"), "{}", path.display());
        assert!(path.exists(), "le fichier survit à la session");
        remove_montage_dir(&path);
        assert!(!path.exists());
    }

    #[test]
    fn a_recent_file_keeps_its_upload_directory_alive() {
        // An upload still being written: its directory was created long ago,
        // but its file was just touched. The newest of both decides.
        let base = tempfile::TempDir::new().expect("dossier temporaire");
        let upload = base
            .path()
            .join(format!("{UPLOAD_TEMP_PREFIX}{}", Uuid::new_v4()));
        assert!(std::fs::create_dir_all(&upload).is_ok());
        let file = upload.join("upload.bin");
        assert!(std::fs::write(&file, b"partie").is_ok());
        let later = SystemTime::now() + MONTAGE_SOURCE_TTL * 2;
        let opened = std::fs::File::options().write(true).open(&file);
        assert!(opened.is_ok_and(|handle| handle.set_modified(later).is_ok()));

        let now = SystemTime::now() + MONTAGE_SOURCE_TTL + Duration::from_secs(60);
        assert_eq!(sweep_stale_upload_dirs(base.path(), now), 0);
        assert!(file.exists(), "le fichier récent garde son dossier");
    }

    #[test]
    fn a_montage_extension_selects_the_candidate_kind() {
        assert_eq!(kind_from_extension("clip.MP4"), Some(MediaKind::Video));
        assert_eq!(kind_from_extension("voix.mp3"), Some(MediaKind::Audio));
        assert_eq!(kind_from_extension("clip.ts"), None);
        assert_eq!(kind_from_extension("photo.png"), None);
        assert_eq!(kind_from_extension("sans-extension"), None);
    }

    #[test]
    fn the_montage_byte_cap_is_four_maximal_uploads() {
        assert_eq!(max_montage_bytes_per_guild(1024), 4 * 1024);
        assert_eq!(max_montage_bytes_per_guild(u64::MAX), u64::MAX);
        let quota = MontageQuota::for_upload_limit(1024);
        assert!(quota.admits(0, 0, 1024));
        assert!(quota.admits(0, 3 * 1024, 1024));
        assert!(!quota.admits(0, 4 * 1024, 1));
        assert!(quota.admits(MAX_MONTAGE_SOURCES_PER_GUILD - 1, 0, 1));
        assert!(!quota.admits(MAX_MONTAGE_SOURCES_PER_GUILD, 0, 1));
    }

    #[test]
    fn discarding_a_montage_source_deletes_its_file() {
        let guild = GuildId::generate();
        let other_guild = GuildId::generate();
        let (id, path) = source_for(&guild);
        let raw = id.to_string();

        assert!(!discard_montage_source(&raw, &other_guild));
        assert!(path.exists(), "une autre guilde ne doit rien supprimer");
        assert!(discard_montage_source(&raw, &guild));
        assert!(!path.exists(), "le dossier temporaire est supprimé");
        assert!(!discard_montage_source(&raw, &guild));
    }
}
