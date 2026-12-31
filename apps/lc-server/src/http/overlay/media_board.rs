//! Routes `/overlay/media-board/*`.
//!
//! Parité REST avec `server/src/components/overlay/overlayRoutes.ts:376-567` et
//! `server/src/services/mediaBoard.ts`. Le board média est une liste ordonnée de
//! médias épinglés appartenant à la guilde du client overlay authentifié.
//!
//! ## Routes
//!
//! | Méthode | Chemin | Authentification | Réponse |
//! |---------|--------|------------------|---------|
//! | `GET` | `/overlay/media-board/items?q=&limit=&cursor=` | Bearer | `{items, nextCursor, total, limit}` (`total` nul dès la 2e page) |
//! | `GET` | `/overlay/media-board/items/{itemId}` | Bearer | `{item}` (même objet que dans la liste) |
//! | `POST` | `/overlay/media-board/items` | Bearer | `202 {ingestionId}` |
//! | `POST` | `/overlay/media-board/uploads` (+ `PUT …/{uploadId}/parts`, `POST …/{uploadId}/complete`) | Bearer | `202 {ingestionId}` on completion (see `media_upload`) |
//! | `POST` | `/overlay/media-board/items/{itemId}/edit` | Bearer | `202 {ingestionId}` (see [`super::media_edit`]) |
//! | `POST` | `/overlay/media-board/items/{itemId}/cover` | Bearer | `200 {cover:{width,height,mime}}` (see [`super::media_cover`]) |
//! | `POST` | `/overlay/media-board/import` | Bearer + `X-LiveChat-Source-Token` | `{results:[...]}` (see [`super::media_import`]) |
//! | `GET` | `/overlay/media-board/ingestions` | Bearer | `{items:[...]}` |
//! | `GET` | `/overlay/media-board/media/{assetId}?clientId=&exp=&sig=` | URL signée | flux binaire (`Range` supporté) |
//! | `GET` | `/overlay/media-board/media/{assetId}/audio?clientId=&exp=&sig=` | même URL signée | son seul : le MP3 d'un audio tel quel, la piste AAC d'une vidéo en ADTS progressif (see [`super::media_audio`]) |
//! | `PATCH` | `/overlay/media-board/items/{itemId}` | Bearer | `{updated:true, item:{id,title,message}}` |
//! | `DELETE` | `/overlay/media-board/items/{itemId}` | Bearer | `{deleted}` |
//!
//! La liste est paginée par curseur : `limit` (défaut 50, borné 1..=200) et
//! `cursor` (opaque, base64url) remplacent l'ancien `offset`. L'ordre reste
//! `created_at DESC, id ASC` ; `nextCursor` vaut `null` sur la dernière page et
//! `total` n'est renseigné que sur la première. Un curseur illisible répond
//! `400 invalid_cursor`. Le même contrat sert la route admin
//! `/admin/api/guilds/{id}/media-board/items`.
//!
//! ## Asynchronous ingestion
//!
//! `POST items`, `POST upload` and `POST items/{itemId}/edit` validate the
//! request, register an ingestion in [`crate::ingestions::IngestionRegistry`]
//! and answer `202 {ingestionId}`. The download/transcode/edit then runs in a
//! detached Tokio task, so a client disconnection (Cloudflare's 100 s limit,
//! Nginx's 90 s limit) can no longer cancel it. When the task finishes it
//! updates the registry, sends `media.ingestion` to every socket of the
//! requesting overlay client and, for a new item, broadcasts `board.changed
//! {change:"added"}` to the guild.
//!
//! An upload with `replaceItemId`, or an edit with `replace:true`, replaces the
//! media of an existing item instead of creating one: the item keeps its id,
//! title, message, author, date, favorites and picture. Its result is
//! `media.ingestion {ok:true, created:false, itemId}` and `board.changed
//! {change:"updated"}`.
//!
//! ## Réponses exactes
//!
//! - item : `{id, guildId, mediaAssetId, title, message, createdByName, createdAt,
//!   mediaUrl, mediaUrlExpiresAt,
//!   media:{id,kind,mime,durationSec,width,height,isVertical,sizeBytes,sourceUrl,edited}}`
//!   (`createdAt` en ISO-8601 UTC millisecondes, comme le JSON du legacy).
//!   `mediaUrl` est une URL absolue signée une heure pour le client demandeur
//!   (`board:{assetId}`), utilisable verbatim par `<img>`/`<video>` ;
//! - erreurs synchrones : `400 invalid_payload` (+ `message`), `401 unauthorized`,
//!   `403 read_only_session` (session invitée en écriture), `404 item_not_found`
//!   / `media_not_found` / `media_not_found_on_disk`, `413 payload_too_large`,
//!   `429 too_many_ingestions`, `500 internal_error` ;
//! - les échecs d'ingestion (`media_ingestion_failed`, `unsupported_media`,
//!   `internal_error`) sont envoyés après coup par `media.ingestion`, jamais
//!   comme réponse de la requête `202`.
//!
//! ## Sessions en lecture seule (`INVITE_READ_ONLY`)
//!
//! Le protocole v2 (§9) réserve la session `invite_read_only` à la lecture. Les
//! mutations du board média (`POST items`, `POST upload`, `POST item/edit`,
//! `PATCH item`, `DELETE item`) sont donc refusées avec `403 {"error":"read_only_session"}`
//! **avant toute validation de charge utile**, tandis que les `GET` (`items`,
//! `ingestions`, `media`) restent autorisés.
//! Le mode provient de l'extracteur [`AuthedOverlayClient::is_read_only`]
//! (colonne `overlay_clients.session_mode`, chargée à l'authentification) et ne
//! peut pas être influencé par le corps de requête. Le flux média signé applique
//! la même règle de visibilité à partir du rôle du client.

use std::collections::{HashMap, HashSet};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine as _;
use lc_domain::rights::{Action, Surface};
use lc_domain::{
    GuildId, GuildMember, GuildRole, MediaAsset, MediaAssetId, MediaBoardItem, MediaBoardItemId,
    MediaKind, MediaStatus, OverlayClientId, Permission,
};
use lc_protocol::{BoardChange, BoardChangedPayload, ServerMessage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::UtcDateTime;
use url::Url;

use crate::app::AppState;
use crate::http::error::ApiError;
use crate::ingestions::{IngestionEntry, IngestionSource, StartIngestionError};
use crate::media::assets;
use crate::media::errors::MediaServiceError;

use super::auth::AuthedOverlayClient;
use super::guild::require;
use super::media_ingestion::{spawn_ingestion, BoardTarget, IngestionInput};
use super::{
    audit as overlay_audit, db, db_failure, error, is_conflict, json_response, now, ActorInfo,
};

/// Alias local pour garder les signatures courtes.
type Db = lc_db::Db;

/// Limite legacy de la longueur du titre.
const TITLE_MAX_CHARS: usize = 240;
/// Limite legacy de la longueur du message.
const MESSAGE_MAX_CHARS: usize = 500;
/// Limite legacy du nom d'auteur.
const AUTHOR_NAME_MAX_CHARS: usize = 120;
/// Taille d'un mébioctet.
const MIB: u64 = 1024 * 1024;

/// Query de liste (tout optionnel : `q`, `limit`, `cursor`).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListQuery {
    /// Recherche plein texte sur titre/message/auteur/URL source.
    #[serde(default)]
    pub(crate) q: Option<String>,
    /// Taille de page demandée (défaut 50, clamp 1..=200).
    #[serde(default)]
    pub(crate) limit: Option<String>,
    /// Curseur opaque de la page précédente (absent pour la première page).
    #[serde(default)]
    pub(crate) cursor: Option<String>,
    /// Ancien filtre admin : doit correspondre à la guilde du Bearer.
    #[serde(default)]
    pub(crate) guild_id: Option<String>,
}

/// Paramètres de l'URL signée d'un média du board.
///
/// La route n'accepte ni `Authorization: Bearer` ni `?token=` : les tags
/// `<img>`/`<video>` ne peuvent pas porter d'en-tête, seule la signature HMAC
/// authentifie la requête.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BoardMediaQuery {
    /// Identifiant du client overlay auquel l'URL est liée.
    #[serde(default)]
    client_id: Option<String>,
    /// Expiration en secondes UNIX.
    #[serde(default)]
    exp: Option<String>,
    /// Signature HMAC-SHA256 hexadécimale minuscule.
    #[serde(default)]
    sig: Option<String>,
}

/// Corps `POST /media-board/items`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateItemRequest {
    /// URL source à ingérer.
    #[serde(default)]
    url: Option<String>,
    /// Titre affiché (≤ 240 caractères).
    #[serde(default)]
    title: Option<String>,
    /// Text shown for a play-once only (≤ 500 characters). It is never stored
    /// on the board: an add-to-board ignores it.
    #[serde(default)]
    message: Option<String>,
    /// Force une nouvelle ingestion même si le média est déjà en base.
    #[serde(default)]
    force_refresh: Option<serde_json::Value>,
    /// `true` : le média est joué une fois sur les overlays de la guilde sans
    /// créer d'item de board (droit `TriggerPlayback` au lieu d'`AddMedia`).
    #[serde(default)]
    play_once: bool,
    /// Durée d'affichage demandée pour le « Jouer une fois » (1 à 600 s).
    /// Absente ou `null` : durée par défaut de la guilde. Le genre du média
    /// n'est connu qu'après l'ingestion : la valeur n'est appliquée qu'à une
    /// image (une vidéo ou un son garde sa propre durée).
    #[serde(default)]
    display_duration_sec: Option<serde_json::Value>,
}

/// Board list shared by `GET /overlay/media-board/items` and the admin console.
///
/// Signed media URLs are bound to the actor's overlay client; an admin request
/// therefore uses one of the guild's active clients when it has one.
pub(crate) async fn list_items_payload(
    state: &AppState,
    actor: &ActorInfo,
    query: &ListQuery,
) -> Result<BoardPage, Response> {
    let limit = normalize_limit(query.limit.as_deref());
    let cursor = match query.cursor.as_deref() {
        Some(raw) => Some(decode_cursor(raw).ok_or_else(invalid_cursor)?),
        None => None,
    };
    let search = query
        .q
        .as_deref()
        .map(|value| truncate_chars(value.trim(), TITLE_MAX_CHARS).to_lowercase())
        .filter(|value| !value.is_empty());
    // B-03 : filtre, tri, pagination et comptage poussés en SQL. `total` n'est
    // calculé que pour la première page : une page suivante porte son curseur.
    let count_total = cursor.is_none();
    let (items, next_cursor, total) = load_board_items(
        state,
        actor,
        search.as_deref(),
        limit,
        cursor.as_ref(),
        None,
        count_total,
    )
    .await?;

    Ok(BoardPage {
        items,
        limit,
        next_cursor,
        total,
    })
}

/// Reads one board item (`GET /overlay/media-board/items/{itemId}`).
///
/// It reuses the list's page query with an item-id filter and the very same
/// per-row serialization, so the `item` object is identical to the one the list
/// returns for that row.
pub(crate) async fn get_item_payload(
    state: &AppState,
    actor: &ActorInfo,
    item_id_raw: &str,
) -> Result<BoardEntry, Response> {
    let Ok(item_id) = item_id_raw.trim().parse::<MediaBoardItemId>() else {
        return Err(item_not_found());
    };
    let item_key = item_id.to_canonical();
    let (mut items, _, _) =
        load_board_items(state, actor, None, 1, None, Some(item_key.as_str()), false).await?;
    match items.pop() {
        Some(item) => Ok(BoardEntry { item }),
        None => Err(item_not_found()),
    }
}

/// Loads one page of serialized board entries.
///
/// `item_id` narrows the same query to a single row (single-item read). The
/// total is only requested by the caller for a first page without a cursor.
async fn load_board_items(
    state: &AppState,
    actor: &ActorInfo,
    search: Option<&str>,
    limit: usize,
    cursor: Option<&(i64, String)>,
    item_id: Option<&str>,
    count_total: bool,
) -> Result<(Vec<BoardItemPayload>, Option<String>, Option<usize>), Response> {
    let db = db(state)?;
    ensure_board_visible_for(state, db, actor.guild_id(), actor.role()).await?;

    let secret = state.config.media_url_secret.expose_secret();
    if secret.is_empty() {
        tracing::warn!("MEDIA_URL_SECRET absent : URLs du board non signables");
        return Err(super::internal_error());
    }
    let expires_at_sec =
        crate::media_url::board_url_expiry(u64::try_from(now(state).unix_timestamp()).unwrap_or(0));
    let client_id = actor.client.id.to_canonical();

    // Fetch one extra row to know whether a next page exists, then drop it.
    let fetch_limit = limit.saturating_add(1);
    let mut page = load_board_page(db, actor.guild_id(), search, fetch_limit, cursor, item_id)
        .await
        .map_err(|db_error| db_failure("overlay_media_board.list_items", &db_error))?;
    let has_more = page.len() > limit;
    if has_more {
        page.truncate(limit);
    }
    let next_cursor = if has_more {
        page.last().map(|row| {
            encode_cursor(
                lc_domain::time::datetime_to_ms(row.item.created_at),
                &row.item.id.to_canonical(),
            )
        })
    } else {
        None
    };
    let total = if count_total {
        Some(
            count_board_rows(db, actor.guild_id(), search)
                .await
                .map_err(|db_error| db_failure("overlay_media_board.list_total", &db_error))?,
        )
    } else {
        None
    };

    // L'auteur est résolu une fois pour toute la page : le filtre « Ajouté par »
    // regroupe les médias d'un même membre, même renommé ou lié à Discord.
    let members = db
        .guild_members()
        .list_by_guild(actor.guild_id())
        .await
        .map_err(|db_error| db_failure("overlay_media_board.list_members", &db_error))?;
    let authors = BoardAuthors::new(&members);
    let favorites: HashSet<MediaBoardItemId> = match actor.member_id() {
        Some(member_id) => db
            .media_board()
            .favorite_item_ids(member_id)
            .await
            .map_err(|db_error| db_failure("overlay_media_board.favorites", &db_error))?
            .into_iter()
            .collect(),
        None => HashSet::new(),
    };
    let context = BoardRowContext {
        actor,
        favorites: &favorites,
        secret,
        api_origin: &state.config.api_origin(),
        client_id: &client_id,
        expires_at_sec,
    };
    let mut items = Vec::with_capacity(page.len());
    for row in page {
        items.push(board_row_payload(row, &authors, &context)?);
    }
    Ok((items, next_cursor, total))
}

/// Serialization context shared by the list and the single-item read.
struct BoardRowContext<'a> {
    actor: &'a ActorInfo,
    favorites: &'a HashSet<MediaBoardItemId>,
    secret: &'a str,
    api_origin: &'a str,
    client_id: &'a str,
    expires_at_sec: u64,
}

/// One page of the board (`GET /overlay/media-board/items`).
///
/// The answer is written straight from these structs: a page holds up to 200
/// items, and building it as a tree of [`Value`] first cost most of the
/// request. Fields are in alphabetical order of their JSON name, the order the
/// clients have always received.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BoardPage {
    items: Vec<BoardItemPayload>,
    limit: usize,
    next_cursor: Option<String>,
    total: Option<usize>,
}

/// One board item alone (`GET /overlay/media-board/items/{itemId}`).
#[derive(Debug, Serialize)]
pub(crate) struct BoardEntry {
    item: BoardItemPayload,
}

/// REST object of a board item, the same in the list and in the single read.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BoardItemPayload {
    artwork: Option<ArtworkPayload>,
    artwork_on_overlay: bool,
    can_edit: bool,
    /// The card-size copy of the picture a card shows (see
    /// [`super::media_card`]): the picture of an audio, the thumbnail of a
    /// video, an image itself. `null` when the card has no picture.
    card: Option<CardPayload>,
    created_at: String,
    /// Identité stable de l'auteur (membre, compte Discord, ou nom
    /// historique) : le filtre du board s'appuie dessus pour ne pas séparer un
    /// membre de son compte Discord lié.
    created_by_author_id: Option<String>,
    created_by_member_id: Option<String>,
    created_by_name: Option<String>,
    display_duration_sec: Option<i64>,
    display_scale_percent: Option<i64>,
    /// A card whose media was replaced keeps its place when the new media
    /// fails: it never becomes ready, the overlay stops waiting for it.
    failed: bool,
    favorite: bool,
    guild_id: GuildId,
    id: MediaBoardItemId,
    /// `online` / `offline` for a live (what its platform said last), `null`
    /// for every other media.
    live_status: Option<&'static str>,
    media: MediaPayload,
    media_asset_id: MediaAssetId,
    media_url: Option<String>,
    media_url_expires_at: u64,
    message: Option<String>,
    /// Un média ajouté depuis un lien direct arrive sur le board avant la fin
    /// de sa normalisation : l'overlay affiche « en cours » mais peut déjà le
    /// jouer (le serveur sert les octets du flux).
    processing: bool,
    start_offset_sec: Option<Value>,
    thumbnail: Option<ThumbnailPayload>,
    title: Option<String>,
}

/// The media of a [`BoardItemPayload`].
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MediaPayload {
    duration_sec: Option<i64>,
    edited: bool,
    height: Option<i64>,
    id: MediaAssetId,
    is_vertical: bool,
    kind: &'static str,
    mime: String,
    size_bytes: i64,
    source_url: String,
    width: Option<i64>,
}

/// The picture a member gave to a media.
#[derive(Debug, Serialize)]
struct ArtworkPayload {
    height: Option<i64>,
    url: String,
    width: Option<i64>,
}

/// A video's thumbnail: the platform's picture of a link, fetched in the
/// background after the import (see `media::thumbnails`).
#[derive(Debug, Serialize)]
struct ThumbnailPayload {
    height: Option<i64>,
    url: String,
    /// A video's picture keeps its URL when it is replaced (the editor's frame
    /// rewrites the same cover): the size of its bytes tells the client when
    /// to fetch it again instead of showing the cached one.
    version: i64,
    width: Option<i64>,
}

/// See [`BoardItemPayload::card`].
#[derive(Debug, Serialize)]
struct CardPayload {
    url: String,
    /// Same rule as [`ThumbnailPayload::version`].
    version: i64,
}

/// Turns one fully joined board row into its REST object.
fn board_row_payload(
    row: BoardRow,
    authors: &BoardAuthors<'_>,
    context: &BoardRowContext<'_>,
) -> Result<BoardItemPayload, Response> {
    let author = authors.resolve(&row);
    let BoardRow {
        item,
        asset,
        artwork,
        thumbnail,
        created_by_member_id,
    } = row;
    let sign = |asset_id: MediaAssetId| {
        crate::media_url::sign_board_url(
            context.secret.as_bytes(),
            context.api_origin,
            &asset_id.to_canonical(),
            context.client_id,
            context.expires_at_sec,
        )
    };
    // A live has no file to preview: the board shows its status instead.
    let is_live = asset.kind == MediaKind::Live;
    let media_url = if is_live {
        None
    } else {
        match sign(asset.id) {
            Ok(url) => Some(url),
            Err(error) => {
                tracing::warn!(%error, "signature d'une URL du board impossible");
                return Err(super::internal_error());
            }
        }
    };
    let live_status = asset
        .live_status
        .as_deref()
        .filter(|_| is_live)
        .and_then(|raw| lc_domain::LiveStatus::from_db_str(raw).ok())
        .map(lc_domain::LiveStatus::as_wire_str);
    let thumbnail = thumbnail.filter(|_| asset.kind == MediaKind::Video);
    let card_picture = match asset.kind {
        MediaKind::Audio => artwork
            .as_ref()
            .map(|picture| (picture.id, picture.size_bytes)),
        MediaKind::Video => thumbnail
            .as_ref()
            .map(|picture| (picture.id, picture.size_bytes)),
        MediaKind::Image => {
            (asset.status == MediaStatus::Ready).then_some((asset.id, asset.size_bytes))
        }
        MediaKind::Live => None,
    };
    let card =
        card_picture.and_then(
            |(picture_id, size_bytes)| match crate::media_url::sign_board_card_url(
                context.secret.as_bytes(),
                context.api_origin,
                &picture_id.to_canonical(),
                context.client_id,
                context.expires_at_sec,
            ) {
                Ok(url) => Some(CardPayload {
                    url,
                    version: size_bytes,
                }),
                Err(error) => {
                    tracing::warn!(%error, "signature de l'image de carte impossible");
                    None
                }
            },
        );
    let artwork = artwork.and_then(|picture| match sign(picture.id) {
        Ok(url) => Some(ArtworkPayload {
            height: picture.height,
            url,
            width: picture.width,
        }),
        Err(error) => {
            tracing::warn!(%error, "signature de l'image d'un média impossible");
            None
        }
    });
    let thumbnail = thumbnail.and_then(|picture| match sign(picture.id) {
        Ok(url) => Some(ThumbnailPayload {
            height: picture.height,
            url,
            version: picture.size_bytes,
            width: picture.width,
        }),
        Err(error) => {
            tracing::warn!(%error, "signature de la miniature d'une vidéo impossible");
            None
        }
    });
    let (created_by_author_id, created_by_name) = match author {
        Some(author) => (Some(author.key), Some(author.name)),
        None => (None, None),
    };
    Ok(BoardItemPayload {
        artwork,
        artwork_on_overlay: item.artwork_on_overlay,
        can_edit: context.actor.can_edit_item(created_by_member_id.as_deref()),
        card,
        created_at: lc_domain::time::to_rfc3339_millis(item.created_at),
        created_by_author_id,
        created_by_member_id,
        created_by_name,
        display_duration_sec: item.display_duration_sec,
        display_scale_percent: item.display_scale_percent,
        failed: asset.status == MediaStatus::Failed,
        favorite: context.favorites.contains(&item.id),
        guild_id: item.guild_id,
        id: item.id,
        live_status,
        media: MediaPayload {
            duration_sec: asset.duration_sec,
            edited: is_edited_asset(&asset),
            height: asset.height,
            id: asset.id,
            is_vertical: asset.is_vertical,
            kind: asset.kind.as_wire_str(),
            mime: asset.mime,
            size_bytes: asset.size_bytes,
            source_url: asset.source_url,
            width: asset.width,
        },
        media_asset_id: item.media_asset_id,
        media_url,
        media_url_expires_at: context.expires_at_sec.saturating_mul(1000),
        message: item.message,
        processing: asset.status == MediaStatus::Processing,
        start_offset_sec: item.start_offset_cs.map(start_offset_seconds_json),
        thumbnail,
        title: item.title,
    })
}

/// Handler `GET /overlay/media-board/items`.
pub async fn list_items(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    Query(query): Query<ListQuery>,
) -> Response {
    if let Some(requested) = query
        .guild_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if requested != auth.guild_id().as_str() {
            return error(StatusCode::FORBIDDEN, "forbidden");
        }
    }
    let actor = ActorInfo::from_auth(&state, &auth);
    match list_items_payload(&state, &actor, &query).await {
        Ok(payload) => json_response(StatusCode::OK, payload),
        Err(response) => response,
    }
}

/// Handler `GET /overlay/media-board/items/{itemId}`.
pub async fn get_item(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    Path(item_id_raw): Path<String>,
) -> Response {
    let actor = ActorInfo::from_auth(&state, &auth);
    match get_item_payload(&state, &actor, &item_id_raw).await {
        Ok(payload) => json_response(StatusCode::OK, payload),
        Err(response) => response,
    }
}

/// Handler `POST /overlay/media-board/items`.
///
/// Validates the payload, registers the ingestion and returns `202
/// {ingestionId}` immediately; the download and board insertion run in a
/// detached task (see [`super::media_ingestion`]).
pub async fn create_item(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    payload: Result<Json<CreateItemRequest>, JsonRejection>,
) -> Response {
    // Garde de session : refus avant validation/ingestion (403 read_only_session).
    if let Err(response) = ensure_writable(&auth) {
        return response;
    }
    // AUD-A2-009 : un corps JSON malformé est une erreur de validation dédiée
    // (`400 invalid_payload`), et non la réécriture générique `request_error`
    // appliquée par le normaliseur aux réponses non JSON d'Axum.
    let payload = match payload {
        Ok(Json(payload)) => payload,
        Err(rejection) => {
            tracing::debug!(
                error = %rejection.body_text(),
                "corps JSON invalide sur POST /overlay/media-board/items"
            );
            return json_rejection_error(rejection);
        }
    };
    // « Jouer une fois » déclenche une lecture au lieu d'ajouter au board :
    // c'est le droit d'un déclenchement manuel (`TriggerPlayback`), pas
    // `AddMedia` (403 comme les autres refus). L'ajout au board est une
    // opération `AddMedia`, même quand l'import ou l'upload sont mis en cache.
    if payload.play_once {
        if let Err(response) = require(&state, &auth, Permission::TriggerPlayback) {
            return response;
        }
    } else if let Err(response) = require(&state, &auth, Permission::AddMedia) {
        return response;
    }
    // The display time only belongs to a play once; its media kind is unknown
    // until the ingestion, so only the bounds are checked here.
    if !payload.play_once && payload.display_duration_sec.is_some() {
        return ApiError::invalid_payload()
            .with_message("La durée d’affichage n’est autorisée que pour une lecture unique.")
            .into_response();
    }
    let display_duration_sec =
        match play_once_display_duration(payload.display_duration_sec.as_ref()) {
            Ok(seconds) => seconds,
            Err(response) => return response,
        };
    let url = payload
        .url
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if url.is_empty() {
        return ApiError::invalid_payload()
            .with_message("L’URL du média est requise.")
            .into_response();
    }
    let force_refresh = coerce_flag(payload.force_refresh.as_ref());

    // A missing database is still reported synchronously (503): the background
    // task cannot persist the media without it.
    if let Err(response) = db(&state) {
        return response;
    }

    let ingestion_id = match state.ingestions.start(
        auth.guild_id().clone(),
        auth.client.id.as_uuid(),
        IngestionSource::link(url.clone()),
        now(&state),
    ) {
        Ok(ingestion_id) => ingestion_id,
        Err(StartIngestionError::TooManyProcessing) => return too_many_ingestions(),
    };

    let target = if payload.play_once {
        BoardTarget::PlayOnce {
            display_duration_sec,
        }
    } else {
        BoardTarget::NewItem
    };
    // The text is the caption of that play only: an add-to-board never
    // receives it, so nothing sent with a media can reach the item.
    let play_text = payload.play_once.then_some(payload.message).flatten();
    spawn_ingestion(
        state,
        auth,
        ingestion_id.clone(),
        IngestionInput::Link { url, force_refresh },
        target,
        payload.title,
        play_text,
    );

    json_response(
        StatusCode::ACCEPTED,
        serde_json::json!({ "ingestionId": ingestion_id }),
    )
}

/// `429 {"error":"too_many_ingestions"}` (20 concurrent ingestions per client).
pub(super) fn too_many_ingestions() -> Response {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_ingestions").into_response()
}

/// Handler `GET /overlay/media-board/ingestions`.
///
/// Returns the requesting client's ingestions only (processing or finished less
/// than one hour ago), so a board can recover a `media.ingestion` it missed
/// while disconnected.
pub async fn list_ingestions(State(state): State<AppState>, auth: AuthedOverlayClient) -> Response {
    let entries = state
        .ingestions
        .list_for_client(auth.client.id.as_uuid(), now(&state));
    let items: Vec<serde_json::Value> = entries.iter().map(IngestionEntry::payload).collect();
    json_response(StatusCode::OK, serde_json::json!({ "items": items }))
}

/// Business outcome of a completed board ingestion.
#[derive(Debug)]
pub(crate) struct CompletedBoardItem {
    /// `true` when a new board row was created.
    pub created: bool,
    /// `true` when the media of an existing item was replaced.
    pub replaced: bool,
    /// Board item holding the media (new or already pinned).
    pub item: MediaBoardItem,
}

/// Titre demandé pour le nouvel item d'un board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ItemTitle {
    /// Titre saisi par le membre (lien, téléversement, édition) : laissé vide,
    /// il est remplacé par le titre source de l'asset — le vrai titre du lien.
    Requested(Option<String>),
    /// Titre d'un item copié depuis le board d'une autre guilde : conservé
    /// tel quel, même vide (l'import doit garder le titre de l'item source).
    Copied(Option<String>),
}

impl ItemTitle {
    /// Titre final de l'item, avec le repli éventuel sur le titre source.
    fn resolve(self, source_title: Option<&str>) -> Option<String> {
        let (requested, use_source_title) = match self {
            Self::Requested(title) => (title, true),
            Self::Copied(title) => (title, false),
        };
        let typed = requested
            .as_deref()
            .map(|value| truncate_chars(value.trim(), TITLE_MAX_CHARS))
            .filter(|value| !value.is_empty());
        match typed {
            Some(title) => Some(title),
            // Empty title: the link's real title, already normalized by the
            // pipeline (trimmed, whitespace collapsed, at most 240 characters).
            None if use_source_title => source_title.map(str::to_owned),
            None => None,
        }
    }
}

/// Business failure of an asynchronous ingestion (protocol vocabulary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IngestionFailure {
    /// REST/protocol machine code (`media_ingestion_failed`,
    /// `unsupported_media`, `internal_error`, ...).
    pub code: &'static str,
    /// Readable detail, when available.
    pub message: Option<String>,
}

/// Common board insertion steps after media ingestion.
///
/// Handles `(guild, asset)` deduplication, storage quota, 100-year pinning,
/// item insertion and author recording. Returns a business result instead of an
/// HTTP response: the same function serves the asynchronous task (which maps it
/// to `media.ingestion`) and keeps the error vocabulary shared with the REST
/// helpers below.
///
/// The quota is read and enforced inside the same `BEGIN IMMEDIATE` transaction
/// as the insertion and the pin, so two concurrent ingestions cannot both pass
/// the limit check.
pub(crate) async fn complete_board_item(
    state: &AppState,
    auth: &AuthedOverlayClient,
    db: &Db,
    asset: MediaAsset,
    title: ItemTitle,
    message: Option<String>,
    now: UtcDateTime,
) -> Result<CompletedBoardItem, IngestionFailure> {
    complete_board_item_with_offset(state, auth, db, asset, title, message, None, now).await
}

/// Same as [`complete_board_item`], with a default start offset (centiseconds)
/// read from the source URL. Images and non-positive offsets are ignored.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn complete_board_item_with_offset(
    state: &AppState,
    auth: &AuthedOverlayClient,
    db: &Db,
    asset: MediaAsset,
    title: ItemTitle,
    message: Option<String>,
    start_offset_cs: Option<i64>,
    now: UtcDateTime,
) -> Result<CompletedBoardItem, IngestionFailure> {
    // Dédoublonnage board : (guilde, asset) déjà épinglé → `created:false`.
    // Le média est tout de même ré-épinglé : une ré-ingestion concurrente a pu
    // écraser son échéance avec le TTL de cache entre-temps, et le média doit
    // rester lisible tant que la carte est affichée.
    match db
        .media_board()
        .get_by_guild_and_asset(auth.guild_id(), asset.id)
        .await
    {
        Ok(Some(_)) => {
            return repin_existing_board_item(db, auth.guild_id(), &asset, now).await;
        }
        Ok(None) => {}
        Err(db_error) => {
            return Err(completion_db_failure(
                "overlay_media_board.board_lookup",
                &db_error,
            ));
        }
    }

    let item = MediaBoardItem {
        id: MediaBoardItemId::new_v4(),
        guild_id: auth.guild_id().clone(),
        media_asset_id: asset.id,
        // Empty title: the asset's source title (see [`ItemTitle::resolve`]).
        title: title.resolve(asset.source_title.as_deref()),
        message: message
            .as_deref()
            .map(|value| truncate_chars(value.trim(), MESSAGE_MAX_CHARS))
            .filter(|value| !value.is_empty()),
        created_by_discord_user_id: auth.client.created_by_discord_user_id.clone(),
        created_by_name: board_author_name(auth),
        created_at: now,
        artwork_asset_id: None,
        artwork_on_overlay: false,
        display_duration_sec: None,
        display_scale_percent: None,
        start_offset_cs: start_offset_cs
            .filter(|centiseconds| *centiseconds > 0 && asset.kind != MediaKind::Image),
    };

    let mut transaction = begin_board_write_transaction(db).await?;
    match create_board_item_locked(
        state,
        db,
        &mut transaction,
        auth.guild_id(),
        &item,
        asset.size_bytes,
        now,
    )
    .await
    {
        Ok(LockedCreate::Created) => {
            commit_board_write_transaction(transaction).await?;
            // L'auteur sert au droit « modifier ses propres médias ». The item is
            // already visible, so an author-recording failure is logged but does
            // not turn a successful ingestion into a failure.
            if let Some(member_id) = auth.member_id() {
                if let Err(db_error) = db
                    .media_board()
                    .set_creator_member(item.id, member_id)
                    .await
                {
                    tracing::warn!(
                        error = %db_error,
                        item_id = %item.id,
                        "enregistrement de l'auteur d'un média de board impossible"
                    );
                }
            }
            Ok(CompletedBoardItem {
                created: true,
                replaced: false,
                item,
            })
        }
        Ok(LockedCreate::Existing) => {
            rollback_board_write_transaction(transaction).await;
            repin_existing_board_item(db, auth.guild_id(), &asset, now).await
        }
        Err(failure) => {
            rollback_board_write_transaction(transaction).await;
            Err(failure)
        }
    }
}

/// Ré-épingle et relit l'item d'un asset déjà présent sur la board.
async fn repin_existing_board_item(
    db: &Db,
    guild_id: &GuildId,
    asset: &MediaAsset,
    now: UtcDateTime,
) -> Result<CompletedBoardItem, IngestionFailure> {
    if let Err(service_error) = assets::pin(db, asset.id, now).await {
        return Err(match service_error {
            MediaServiceError::Database(db_error) => {
                completion_db_failure("overlay_media_board.repin_board_asset", &db_error)
            }
            other => media_service_failure(&other),
        });
    }
    match db
        .media_board()
        .get_by_guild_and_asset(guild_id, asset.id)
        .await
    {
        Ok(Some(existing_item)) => Ok(CompletedBoardItem {
            created: false,
            replaced: false,
            item: existing_item,
        }),
        Ok(None) => {
            tracing::error!("item du board introuvable après une ingestion concurrente");
            Err(internal_failure())
        }
        Err(db_error) => Err(completion_db_failure(
            "overlay_media_board.reload_item",
            &db_error,
        )),
    }
}

/// Résultat de l'insertion tentée dans la transaction d'écriture du board.
enum LockedCreate {
    /// Item inséré (et asset épinglé) dans la transaction.
    Created,
    /// L'asset a été inséré par une ingestion concurrente : l'appelant relit
    /// l'item après le rollback et le ré-épingle.
    Existing,
}

/// Insère l'item dans la transaction, après avoir relu le quota sur la même
/// connexion : la vérification et l'écriture ne peuvent plus s'intercaler.
async fn create_board_item_locked(
    state: &AppState,
    db: &Db,
    connection: &mut sqlx::SqliteConnection,
    guild_id: &GuildId,
    item: &MediaBoardItem,
    requested_bytes: i64,
    now: UtcDateTime,
) -> Result<LockedCreate, IngestionFailure> {
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT id FROM media_board_items WHERE guild_id = ? AND media_asset_id = ?",
    )
    .bind(guild_id.as_str())
    .bind(item.media_asset_id.to_canonical())
    .fetch_optional(&mut *connection)
    .await
    .map_err(|error| {
        completion_db_failure(
            "overlay_media_board.board_lookup_tx",
            &lc_db::DbError::from(error),
        )
    })?;
    if existing.is_some() {
        return Ok(LockedCreate::Existing);
    }
    ensure_board_capacity_locked(state, connection, guild_id, 0, requested_bytes).await?;
    match db.media_board().create_on(connection, item).await {
        Ok(()) => {}
        Err(db_error) if is_conflict(&db_error) => return Ok(LockedCreate::Existing),
        Err(db_error) => {
            return Err(completion_db_failure(
                "overlay_media_board.insert_item",
                &db_error,
            ));
        }
    }
    assets::pin_on(connection, item.media_asset_id, now)
        .await
        .map_err(|db_error| {
            completion_db_failure("overlay_media_board.pin_board_asset", &db_error)
        })?;
    Ok(LockedCreate::Created)
}

/// Replaces the media of an existing board item with an ingested asset.
///
/// The item keeps its id, title, message, author, date, favorites and
/// picture. The new asset must be of the same kind as the previous one and
/// must not already be on the guild's board. The storage quota is checked on
/// the size difference inside the same transaction as the replacement, so a
/// concurrent replacement cannot exceed the limit; the new asset is pinned and
/// the previous one is released when no item shows it any more.
pub(crate) async fn replace_board_item_media(
    state: &AppState,
    auth: &AuthedOverlayClient,
    db: &Db,
    item_id: MediaBoardItemId,
    asset: MediaAsset,
    now: UtcDateTime,
) -> Result<CompletedBoardItem, IngestionFailure> {
    let item = match db.media_board().get(item_id).await {
        Ok(Some(item)) if &item.guild_id == auth.guild_id() => item,
        Ok(_) => {
            return Err(replace_failure(
                "le média à remplacer n'est plus sur le board",
            ));
        }
        Err(db_error) => {
            return Err(completion_db_failure(
                "overlay_media_board.replace_lookup",
                &db_error,
            ));
        }
    };
    if item.media_asset_id == asset.id {
        // The edit produced the very same file: nothing to replace.
        return Ok(CompletedBoardItem {
            created: false,
            replaced: false,
            item,
        });
    }
    let previous = match db.media_assets().get(item.media_asset_id).await {
        Ok(previous) => previous,
        Err(db_error) => {
            return Err(completion_db_failure(
                "overlay_media_board.replace_previous_asset",
                &db_error,
            ));
        }
    };
    if let Some(previous) = &previous {
        if previous.kind != asset.kind {
            return Err(replace_failure(
                "le média de remplacement doit être du même type que l'original (vidéo, image ou son)",
            ));
        }
    }
    match db
        .media_board()
        .get_by_guild_and_asset(auth.guild_id(), asset.id)
        .await
    {
        Ok(Some(_)) => return Err(replace_failure(ALREADY_ON_BOARD)),
        Ok(None) => {}
        Err(db_error) => {
            return Err(completion_db_failure(
                "overlay_media_board.replace_board_lookup",
                &db_error,
            ));
        }
    }

    let release_seconds = i64::try_from(state.runtime().media_cache_ttl_hours())
        .unwrap_or(i64::MAX / 3_600)
        .saturating_mul(3_600);
    let released_expiry = now + time::Duration::seconds(release_seconds);

    let mut transaction = begin_board_write_transaction(db).await?;
    match replace_board_item_media_locked(
        state,
        db,
        &mut transaction,
        auth.guild_id(),
        item_id,
        &asset,
        now,
        released_expiry,
    )
    .await
    {
        Ok(previous_media_asset_id) => {
            commit_board_write_transaction(transaction).await?;
            Ok(CompletedBoardItem {
                created: false,
                replaced: previous_media_asset_id != asset.id,
                item: MediaBoardItem {
                    media_asset_id: asset.id,
                    ..item
                },
            })
        }
        Err(failure) => {
            rollback_board_write_transaction(transaction).await;
            Err(failure)
        }
    }
}

/// Replacement performed inside the board write transaction: re-reads the
/// item's previous size, checks the quota on the same connection, replaces and
/// pins.
async fn replace_board_item_media_locked(
    state: &AppState,
    db: &Db,
    connection: &mut sqlx::SqliteConnection,
    guild_id: &GuildId,
    item_id: MediaBoardItemId,
    asset: &MediaAsset,
    now: UtcDateTime,
    released_expiry: UtcDateTime,
) -> Result<MediaAssetId, IngestionFailure> {
    let previous: Option<(i64, String)> = sqlx::query_as(
        "SELECT a.size_bytes, a.source_url FROM media_board_items b \
           JOIN media_assets a ON a.id = b.media_asset_id \
          WHERE b.id = ? AND b.guild_id = ?",
    )
    .bind(item_id.to_canonical())
    .bind(guild_id.as_str())
    .fetch_optional(&mut *connection)
    .await
    .map_err(|error| {
        completion_db_failure(
            "overlay_media_board.replace_board_usage",
            &lc_db::DbError::from(error),
        )
    })?;
    let Some((previous_bytes, previous_source_url)) = previous else {
        return Err(replace_failure(
            "le média à remplacer n'est plus sur le board",
        ));
    };
    let taken: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM media_board_items \
          WHERE guild_id = ? AND media_asset_id = ? AND id <> ?",
    )
    .bind(guild_id.as_str())
    .bind(asset.id.to_canonical())
    .bind(item_id.to_canonical())
    .fetch_optional(&mut *connection)
    .await
    .map_err(|error| {
        completion_db_failure(
            "overlay_media_board.replace_board_lookup",
            &lc_db::DbError::from(error),
        )
    })?;
    if taken.is_some() {
        return Err(replace_failure(ALREADY_ON_BOARD));
    }
    ensure_board_capacity_locked(
        state,
        connection,
        guild_id,
        previous_bytes,
        asset.size_bytes,
    )
    .await?;
    let previous = db
        .media_board()
        .replace_media_on(
            connection,
            item_id,
            guild_id,
            asset.id,
            now,
            released_expiry,
        )
        .await
        .map_err(|db_error| {
            if is_conflict(&db_error) {
                replace_failure(ALREADY_ON_BOARD)
            } else {
                completion_db_failure("overlay_media_board.replace_media", &db_error)
            }
        })?;
    let Some(previous) = previous else {
        return Err(replace_failure(
            "le média à remplacer n'est plus sur le board",
        ));
    };
    assets::pin_on(connection, asset.id, now)
        .await
        .map_err(|db_error| {
            completion_db_failure("overlay_media_board.replace_pin_asset", &db_error)
        })?;
    // An edited link keeps the URL it came from: the rendered file has its own
    // content hash, but the card must still be reachable from its source. A
    // plain upload (`upload:…`) or an already-remote replacement is left as is.
    if is_http_source_url(&previous_source_url) && !is_http_source_url(&asset.source_url) {
        assets::set_source_url_on(connection, asset.id, &previous_source_url)
            .await
            .map_err(|db_error| {
                completion_db_failure("overlay_media_board.replace_source_url", &db_error)
            })?;
    }
    Ok(previous)
}

/// Sentence shown when the result of a replacement is already on the board.
const ALREADY_ON_BOARD: &str = "ce média est déjà sur le board de la guilde";

/// Readable failure of a replacement (`media_ingestion_failed`).
fn replace_failure(message: &str) -> IngestionFailure {
    IngestionFailure {
        code: "media_ingestion_failed",
        message: Some(message.to_owned()),
    }
}

/// Opens the board write transaction.
///
/// `BEGIN IMMEDIATE` takes the SQLite write lock before the quota is read, so
/// two concurrent additions or replacements are serialized: the second one
/// re-reads the committed total and cannot both pass the limit check.
///
/// This uses sqlx's tracked [`Transaction`](sqlx::Transaction) rather than raw
/// SQL: sqlx starts a rollback when the guard is dropped without a commit
/// (including during a panic), so a failed path cannot leave the connection
/// holding the SQLite write lock.
async fn begin_board_write_transaction(
    db: &Db,
) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>, IngestionFailure> {
    db.pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|error| {
            completion_db_failure("overlay_media_board.begin", &lc_db::DbError::from(error))
        })
}

/// Commits the board write transaction; sqlx starts a rollback by itself when
/// the commit fails.
async fn commit_board_write_transaction(
    transaction: sqlx::Transaction<'static, sqlx::Sqlite>,
) -> Result<(), IngestionFailure> {
    transaction.commit().await.map_err(|error| {
        completion_db_failure("overlay_media_board.commit", &lc_db::DbError::from(error))
    })
}

/// Rolls back the board write transaction; the caller is already on a failure
/// path, so a rollback error is only logged.
async fn rollback_board_write_transaction(transaction: sqlx::Transaction<'static, sqlx::Sqlite>) {
    if let Err(error) = transaction.rollback().await {
        tracing::warn!(error = %error, "rollback de la transaction board impossible");
    }
}

/// Storage limit of a guild's board, in bytes, read on the transaction's
/// connection.
///
/// The per-guild `board_quota_mb` column (migration 0011) overrides
/// `MEDIA_BOARD_MAX_TOTAL_MB` when it is set. A guild without a settings row
/// keeps the server-wide limit. The query mirrors
/// `GuildsRepository::board_quota_mb` but runs on the transaction's connection:
/// reading it through the pool would deadlock a one-connection test pool and,
/// more importantly, would not be part of the write transaction.
async fn board_limit_bytes(
    state: &AppState,
    connection: &mut sqlx::SqliteConnection,
    guild_id: &GuildId,
) -> Result<i64, IngestionFailure> {
    let quota: Option<i64> = sqlx::query_scalar("SELECT board_quota_mb FROM guilds WHERE id = ?")
        .bind(guild_id.as_str())
        .fetch_optional(&mut *connection)
        .await
        .map_err(|error| {
            completion_db_failure(
                "overlay_media_board.board_limit",
                &lc_db::DbError::from(error),
            )
        })?
        .flatten();
    let megabytes = match quota {
        Some(quota) => u64::try_from(quota).unwrap_or(1).max(1),
        None => state.runtime().media_board_max_total_mb().max(1),
    };
    Ok(i64::try_from(megabytes.saturating_mul(MIB)).unwrap_or(i64::MAX))
}

/// Re-checks the guild's board capacity on the transaction's connection.
///
/// `freed_bytes` is the size the write removes (0 for an addition, the replaced
/// asset's size for a replacement).
async fn ensure_board_capacity_locked(
    state: &AppState,
    connection: &mut sqlx::SqliteConnection,
    guild_id: &GuildId,
    freed_bytes: i64,
    requested_bytes: i64,
) -> Result<(), IngestionFailure> {
    let used: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(a.size_bytes), 0) \
           FROM media_board_items b \
           JOIN media_assets a ON a.id = b.media_asset_id \
          WHERE b.guild_id = ?",
    )
    .bind(guild_id.as_str())
    .fetch_one(&mut *connection)
    .await
    .map_err(|error| {
        completion_db_failure(
            "overlay_media_board.board_usage",
            &lc_db::DbError::from(error),
        )
    })?;
    let limit_bytes = board_limit_bytes(state, connection, guild_id).await?;
    if used
        .saturating_sub(freed_bytes.max(0))
        .saturating_add(requested_bytes)
        > limit_bytes
    {
        return Err(board_full_failure(limit_bytes));
    }
    Ok(())
}

/// Failure sent when a media would not fit in the guild's board.
fn board_full_failure(limit_bytes: i64) -> IngestionFailure {
    let limit_mb = u64::try_from(limit_bytes / i64::try_from(MIB).unwrap_or(1)).unwrap_or(0);
    IngestionFailure {
        code: "media_ingestion_failed",
        message: Some(format!(
            "la board de la guilde dépasserait la limite de {limit_mb} Mo"
        )),
    }
}

/// Logs a database error and turns it into the protocol `internal_error`.
fn completion_db_failure(operation: &'static str, db_error: &lc_db::DbError) -> IngestionFailure {
    tracing::error!(operation, error = %db_error, "échec d'accès base pendant une ingestion média");
    internal_failure()
}

/// Protocol `internal_error`, without detail for the client.
fn internal_failure() -> IngestionFailure {
    IngestionFailure {
        code: "internal_error",
        message: None,
    }
}

/// Handler `GET`/`HEAD /overlay/media-board/media/{assetId}`.
///
/// Authentification **uniquement** par URL signée (`clientId`, `exp`, `sig`) :
/// ni Bearer ni `?token=`, qui ne sont plus acceptés sur cette route. La
/// signature couvre `board:{assetId}`, donc une URL de lecture ne peut pas être
/// rejouée ici (et inversement).
///
/// The asset is served when it is on the board of the client's guild (right
/// `ViewBoard`), or when it is the picture of a media that guild played (right
/// `ViewQueue`, see [`super::queue::history_picture_exists`]).
pub async fn get_media(
    State(state): State<AppState>,
    Path(asset_id_raw): Path<String>,
    Query(query): Query<BoardMediaQuery>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> Response {
    let media = match authorize_board_media(&state, &asset_id_raw, query).await {
        Ok(media) => media,
        Err(response) => return response,
    };
    serve_board_file(&media, method, &headers).await
}

/// A board media the signed URL may read: its asset `READY`, its file found
/// and confined, and the signed expiry.
pub(crate) struct BoardMedia {
    pub(crate) asset: MediaAsset,
    pub(crate) file_path: std::path::PathBuf,
    exp_sec: u64,
    now_sec: u64,
}

/// Serves the board media file as it is, `Range` and `HEAD` included, kept by
/// the client until the URL expires.
pub(crate) async fn serve_board_file(
    media: &BoardMedia,
    method: axum::http::Method,
    headers: &HeaderMap,
) -> Response {
    serve_board_file_as(media, &media.file_path, &media.asset.mime, method, headers).await
}

/// Serves `file` of type `mime` in place of the board media's own file (its
/// card-size copy), with the same `Range`, `HEAD` and cache rules.
pub(crate) async fn serve_board_file_as(
    media: &BoardMedia,
    file: &std::path::Path,
    mime: &str,
    method: axum::http::Method,
    headers: &HeaderMap,
) -> Response {
    let range = headers.get(axum::http::header::RANGE).cloned();
    let mut response = super::media::serve_file(
        &media.asset,
        file,
        method,
        range.as_ref(),
        super::media::MediaCache::UntilExpiry {
            expires_at_sec: media.exp_sec,
            now_sec: media.now_sec,
        },
    )
    .await;
    if mime != media.asset.mime {
        if let Ok(value) = axum::http::HeaderValue::from_str(mime) {
            response
                .headers_mut()
                .insert(axum::http::header::CONTENT_TYPE, value);
        }
    }
    response
}

/// Checks of a signed board media URL, shared by `GET …/media/{assetId}` and
/// `GET …/media/{assetId}/audio`: signature `board:{assetId}`, expiry, active
/// client, board or history access of its guild, asset `READY` and its file.
pub(crate) async fn authorize_board_media(
    state: &AppState,
    asset_id_raw: &str,
    query: BoardMediaQuery,
) -> Result<BoardMedia, Response> {
    // Mêmes avertissements que la route de lecture : un refus ici laisse une
    // carte de board sans image, sans que le client puisse le distinguer d'un
    // média encore en cours de chargement.
    let (client_id_raw, exp_raw, sig) = match (query.client_id, query.exp, query.sig) {
        (Some(client_id), Some(exp), Some(sig)) => (client_id, exp, sig),
        _ => {
            tracing::warn!(
                asset_id = asset_id_raw,
                "média du board demandé sans signature : refus"
            );
            return Err(super::media::media_url_invalid());
        }
    };
    let Ok(asset_id) = MediaAssetId::parse(asset_id_raw.trim()) else {
        tracing::warn!(
            asset_id = asset_id_raw,
            "identifiant de média du board illisible : refus"
        );
        return Err(super::media::media_not_found());
    };
    let Ok(client_id) = OverlayClientId::parse(client_id_raw.trim()) else {
        tracing::warn!(
            client_id = client_id_raw,
            "client overlay illisible : média du board refusé"
        );
        return Err(super::media::media_url_invalid());
    };
    let Ok(exp_sec) = exp_raw.trim().parse::<u64>() else {
        tracing::warn!(
            exp = exp_raw,
            "expiration illisible : média du board refusé"
        );
        return Err(super::media::media_url_invalid());
    };
    if sig.len() != 64 || !sig.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        tracing::warn!(
            asset_id = %asset_id.to_canonical(),
            sig_len = sig.len(),
            "signature mal formée : média du board refusé"
        );
        return Err(super::media::media_url_invalid());
    }

    let secret = state.config.media_url_secret.expose_secret();
    if secret.is_empty() {
        tracing::warn!("MEDIA_URL_SECRET absent : média du board refusé");
        return Err(super::media::media_url_invalid());
    }
    let asset_key = asset_id.to_canonical();
    let client_key = client_id.to_canonical();
    if !crate::media_url::verify_board(secret.as_bytes(), &asset_key, &client_key, exp_sec, &sig) {
        tracing::warn!(
            asset_id = %asset_key,
            client_id = %client_key,
            exp_sec,
            "signature d'URL de média du board invalide : refus"
        );
        return Err(super::media::media_url_invalid());
    }

    let timestamp = now(state);
    let now_sec = u64::try_from(timestamp.unix_timestamp()).unwrap_or(0);
    if !crate::media_url::is_expiry_within_max(exp_sec, now_sec) {
        tracing::warn!(
            asset_id = %asset_key,
            exp_sec,
            now_sec,
            max_ttl_sec = lc_protocol::MEDIA_URL_TTL_MAX_SEC,
            "URL de média du board au-delà du plafond d'expiration : refus"
        );
        return Err(super::media::media_url_invalid());
    }
    if crate::media_url::is_expired(exp_sec, now_sec) {
        tracing::warn!(
            asset_id = %asset_key,
            client_id = %client_key,
            exp_sec,
            now_sec,
            "URL de média du board expirée : refus"
        );
        return Err(super::media::media_url_expired());
    }

    let db = db(state)?;
    let client = match db.overlay_clients().get(client_id).await {
        Ok(Some(client)) => client,
        Ok(None) => {
            tracing::warn!(client_id = %client_key, "client overlay inconnu : média du board refusé");
            return Err(super::media::media_url_invalid());
        }
        Err(db_error) => return Err(db_failure("overlay_media_board.media_client", &db_error)),
    };
    if !client.is_active() {
        tracing::warn!(
            client_id = %client_key,
            "client overlay inactif : média du board refusé"
        );
        return Err(super::media::media_url_invalid());
    }

    let role = match db.guild_members().get_for_overlay_client(client.id).await {
        Ok(Some(member)) => member.role,
        Ok(None) => match client.session_mode {
            lc_domain::OverlaySessionMode::InviteReadOnly => GuildRole::Guest,
            lc_domain::OverlaySessionMode::Normal => GuildRole::Member,
        },
        Err(db_error) => return Err(db_failure("overlay_media_board.media_member", &db_error)),
    };
    // Two ways in: a media of the guild's board, for who may see the board;
    // or the picture of a media the guild played, for who may read the queue
    // (the history shows it, and that media need not be on the board).
    let board_visible = ensure_board_visible_for(state, db, &client.guild_id, role).await;
    let on_board = match &board_visible {
        Ok(()) => match db
            .media_board()
            .guild_references_asset(&client.guild_id, asset_id)
            .await
        {
            Ok(on_board) => on_board,
            Err(db_error) => {
                return Err(db_failure("overlay_media_board.media_binding", &db_error))
            }
        },
        Err(_) => false,
    };
    if !on_board {
        let can_view_queue = state
            .rights
            .allowed(Surface::Overlay, Action::ViewQueue, role.into());
        let in_history = can_view_queue
            && match super::queue::history_picture_exists(db, &client.guild_id, asset_id).await {
                Ok(in_history) => in_history,
                Err(sqlx_error) => {
                    return Err(db_failure(
                        "overlay_media_board.media_history",
                        &lc_db::DbError::from(sqlx_error),
                    ))
                }
            };
        if !in_history {
            board_visible?;
            tracing::warn!(
                asset_id = %asset_key,
                guild_id = client.guild_id.as_str(),
                "média absent du board et de l'historique de la guilde : refus"
            );
            return Err(super::media::media_not_found());
        }
    }
    let asset = match db.media_assets().get(asset_id).await {
        Ok(Some(asset)) => asset,
        Ok(None) => {
            tracing::warn!(asset_id = %asset_key, "média du board inconnu : refus");
            return Err(super::media::media_not_found());
        }
        Err(db_error) => return Err(db_failure("overlay_media_board.media_asset", &db_error)),
    };
    if !asset.is_ready() || asset.is_expired_at(timestamp) {
        tracing::warn!(
            asset_id = %asset_key,
            status = ?asset.status,
            expires_at = ?asset.expires_at,
            "média du board indisponible ou expiré : refus"
        );
        return Err(super::media::media_not_found());
    }
    let file_path = super::media::resolve_media_file(state, &asset).await?;
    Ok(BoardMedia {
        asset,
        file_path,
        exp_sec,
        now_sec,
    })
}

/// Board item update shared by `PATCH /overlay/media-board/items/{itemId}` and
/// the admin console. The read-only guard runs before any payload check.
pub(crate) async fn update_item_payload(
    state: &AppState,
    actor: &ActorInfo,
    item_id_raw: &str,
    body: Value,
) -> Result<Value, Response> {
    if actor.is_read_only() {
        return Err(error(StatusCode::FORBIDDEN, "read_only_session"));
    }
    let Some(object) = body.as_object() else {
        return Err(ApiError::invalid_payload()
            .with_message("Un titre ou un message est requis.")
            .into_response());
    };
    let has_title = object.contains_key("title");
    let has_message = object.contains_key("message");
    let artwork_on_overlay = match object.get("artworkOnOverlay") {
        None => None,
        Some(serde_json::Value::Bool(value)) => Some(*value),
        Some(_) => {
            return Err(ApiError::invalid_payload()
                .with_message("L’option d’illustration doit être un booléen.")
                .into_response());
        }
    };
    // Absent → kept; `null` → cleared; else an integer within the bounds.
    let display_duration = match object.get("displayDurationSec") {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(value) => match value.as_i64() {
            Some(seconds) if lc_domain::entities::is_valid_display_duration(seconds) => {
                Some(Some(seconds))
            }
            _ => return Err(invalid_display_duration()),
        },
    };
    // Absent → kept; `null` → cleared; else an integer within the bounds.
    let display_scale = match object.get("displayScalePercent") {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(value) => match value.as_i64() {
            Some(percent) if lc_domain::entities::is_valid_display_scale(percent) => {
                Some(Some(percent))
            }
            _ => return Err(invalid_display_scale()),
        },
    };
    // Absent → kept; `null` → cleared; else seconds, rounded to the centisecond.
    let start_offset_cs = match object.get("startOffsetSec") {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(value) => {
            let Some(seconds) = value.as_f64() else {
                return Err(invalid_start_offset());
            };
            if !seconds.is_finite() || seconds < 0.0 {
                return Err(invalid_start_offset());
            }
            let centiseconds = (seconds * 100.0).round();
            if centiseconds > i64::MAX as f64 {
                return Err(invalid_start_offset());
            }
            Some(Some(centiseconds as i64))
        }
    };
    if !has_title
        && !has_message
        && artwork_on_overlay.is_none()
        && display_duration.is_none()
        && display_scale.is_none()
        && start_offset_cs.is_none()
    {
        return Err(ApiError::invalid_payload()
            .with_message("Un titre ou un message est requis.")
            .into_response());
    }
    let Ok(item_id) = item_id_raw.trim().parse::<MediaBoardItemId>() else {
        return Err(error(StatusCode::NOT_FOUND, "item_not_found"));
    };
    let db = db(state)?;
    let existing = match db.media_board().get(item_id).await {
        Ok(Some(item)) if &item.guild_id == actor.guild_id() => item,
        Ok(_) => return Err(error(StatusCode::NOT_FOUND, "item_not_found")),
        Err(db_error) => {
            return Err(db_failure("overlay_media_board.patch_lookup", &db_error));
        }
    };
    ensure_actor_can_edit(db, actor, item_id).await?;

    // Only an image takes a chosen display time, and only audio/video take a
    // start offset (bounded by the asset duration when it is known). A scale
    // applies to every kind: the overlay sizes the picture of a video, and the
    // artwork of a sound, exactly like a picture.
    if matches!(display_duration, Some(Some(_))) || matches!(start_offset_cs, Some(Some(_))) {
        let asset = match db.media_assets().get(existing.media_asset_id).await {
            Ok(Some(asset)) => asset,
            Ok(None) => {
                return Err(if matches!(display_duration, Some(Some(_))) {
                    invalid_display_duration()
                } else {
                    invalid_start_offset()
                });
            }
            Err(db_error) => {
                return Err(db_failure("overlay_media_board.patch_asset", &db_error));
            }
        };
        if matches!(display_duration, Some(Some(_))) && asset.kind != MediaKind::Image {
            return Err(invalid_display_duration());
        }
        if let Some(Some(centiseconds)) = start_offset_cs {
            if !matches!(asset.kind, MediaKind::Audio | MediaKind::Video) {
                return Err(invalid_start_offset());
            }
            // The exact duration is the reference when it is known: a 6,4 s
            // media whose legacy seconds say 7 rejects a 6,5 s offset.
            let duration_cs = asset.duration_cs.or_else(|| {
                asset
                    .duration_sec
                    .map(|seconds| seconds.saturating_mul(100))
            });
            if let Some(duration_cs) = duration_cs {
                if centiseconds >= duration_cs {
                    return Err(invalid_start_offset());
                }
            }
        }
    }

    // Valeur absente → on conserve ; null/vide → on efface (parité legacy
    // `hasOwnProperty` + `toNonEmptyString`).
    let title = if has_title {
        normalize_optional_text(object.get("title"), TITLE_MAX_CHARS)
    } else {
        existing.title.clone()
    };
    let message = if has_message {
        normalize_optional_text(object.get("message"), MESSAGE_MAX_CHARS)
    } else {
        existing.message.clone()
    };

    let edit = lc_db::BoardItemEdit {
        title: title.as_deref(),
        message: message.as_deref(),
        artwork_on_overlay,
        display_duration_sec: display_duration,
        display_scale_percent: display_scale,
        start_offset_cs,
    };
    // Read before the update: the author is what makes this a moderation of
    // another member's media (the item itself is not removed here).
    let creator = overlay_audit::creator_member(db, item_id).await;
    match db.media_board().update(item_id, &edit).await {
        Ok(true) => {
            state.admin_hub.broadcast_to_guild(
                actor.guild_id(),
                ServerMessage::BoardChanged(BoardChangedPayload {
                    change: BoardChange::Updated,
                    item_id: item_id.to_canonical(),
                }),
            );
            overlay_audit::record_moderation(
                state,
                actor,
                creator,
                "overlay.media_update",
                "PATCH",
                &format!("/overlay/media-board/items/{}", item_id.to_canonical()),
            )
            .await;
            Ok(serde_json::json!({
                "updated": true,
                "item": {
                    "id": existing.id.to_canonical(),
                    "title": title,
                    "message": message,
                    "artworkOnOverlay": artwork_on_overlay.unwrap_or(existing.artwork_on_overlay),
                    "displayDurationSec": display_duration.unwrap_or(existing.display_duration_sec),
                    "displayScalePercent": display_scale.unwrap_or(existing.display_scale_percent),
                    "startOffsetSec": start_offset_cs
                        .unwrap_or(existing.start_offset_cs)
                        .map(start_offset_seconds_json),
                },
            }))
        }
        Ok(false) => Err(error(StatusCode::NOT_FOUND, "item_not_found")),
        Err(db_error) => Err(db_failure("overlay_media_board.patch_update", &db_error)),
    }
}

/// Handler `PATCH /overlay/media-board/items/{itemId}`.
pub async fn update_item(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    Path(item_id_raw): Path<String>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    // Garde de session : aucune écriture en INVITE_READ_ONLY.
    if let Err(response) = ensure_writable(&auth) {
        return response;
    }
    let body = match body {
        Ok(Json(value)) => value,
        Err(rejection) => {
            tracing::debug!(
                error = %rejection.body_text(),
                "corps JSON invalide sur PATCH /overlay/media-board/items"
            );
            return json_rejection_error(rejection);
        }
    };
    let actor = ActorInfo::from_auth(&state, &auth);
    match update_item_payload(&state, &actor, &item_id_raw, body).await {
        Ok(payload) => json_response(StatusCode::OK, payload),
        Err(response) => response,
    }
}

/// Deletes a board item shared by the overlay route and the admin console.
pub(crate) async fn delete_item_payload(
    state: &AppState,
    actor: &ActorInfo,
    item_id_raw: &str,
) -> Result<Value, Response> {
    if actor.is_read_only() {
        return Err(error(StatusCode::FORBIDDEN, "read_only_session"));
    }
    let Ok(item_id) = item_id_raw.trim().parse::<MediaBoardItemId>() else {
        return Ok(serde_json::json!({"deleted": false}));
    };
    let db = db(state)?;
    let existing = match db.media_board().get(item_id).await {
        Ok(Some(item)) if &item.guild_id == actor.guild_id() => item,
        Ok(_) => return Ok(serde_json::json!({"deleted": false})),
        Err(db_error) => {
            return Err(db_failure("overlay_media_board.delete_lookup", &db_error));
        }
    };
    ensure_actor_can_edit(db, actor, item_id).await?;

    // AUD-A2-013 : suppression et libération de l'expiration épinglée dans une
    // même transaction (le comptage de références est fait côté SQL), au lieu
    // d'un DELETE puis d'un comptage applicatif non transactionnel.
    // L'auteur est lu avant la suppression : c'est lui qui distingue une
    // modération d'un simple retrait de son propre média.
    let creator = overlay_audit::creator_member(db, item_id).await;
    let deleted = delete_item_and_release(
        db,
        item_id,
        actor.guild_id(),
        None,
        &[Some(existing.media_asset_id), existing.artwork_asset_id],
        released_expiry(state),
    )
    .await
    .map_err(|db_error| db_failure("overlay_media_board.delete", &db_error))?;

    if deleted {
        state.admin_hub.broadcast_to_guild(
            actor.guild_id(),
            ServerMessage::BoardChanged(BoardChangedPayload {
                change: BoardChange::Deleted,
                item_id: item_id.to_canonical(),
            }),
        );
        overlay_audit::record_moderation(
            state,
            actor,
            creator,
            "overlay.media_remove",
            "DELETE",
            &format!("/overlay/media-board/items/{}", item_id.to_canonical()),
        )
        .await;
    }

    Ok(serde_json::json!({"deleted": deleted}))
}

/// Handler `DELETE /overlay/media-board/items/{itemId}`.
pub async fn delete_item(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    Path(item_id_raw): Path<String>,
) -> Response {
    // Garde de session : aucune suppression en INVITE_READ_ONLY.
    if let Err(response) = ensure_writable(&auth) {
        return response;
    }
    let actor = ActorInfo::from_auth(&state, &auth);
    match delete_item_payload(&state, &actor, &item_id_raw).await {
        Ok(payload) => json_response(StatusCode::OK, payload),
        Err(response) => response,
    }
}

/// Garde d'écriture : refuse les mutations en session `INVITE_READ_ONLY`.
///
/// Le mode est celui du client authentifié par Bearer (persisté en
/// `overlay_clients.session_mode`). Les erreurs du legacy
/// (`400`, `404`) ne sont volontairement pas évaluées avant cette garde : une
/// session invitée ne doit obtenir aucune information sur la validité d'une
/// charge utile ou d'un identifiant.
pub(super) fn ensure_writable(auth: &AuthedOverlayClient) -> Result<(), Response> {
    if auth.is_read_only() {
        return Err(error(StatusCode::FORBIDDEN, "read_only_session"));
    }
    Ok(())
}

/// Read guard: `viewBoard` comes from the rights cache; a guest must also be
/// allowed by the guild setting (`guilds.guests_can_view_board`, true by
/// default).
pub(super) async fn ensure_board_visible_for(
    state: &AppState,
    db: &Db,
    guild_id: &GuildId,
    role: GuildRole,
) -> Result<(), Response> {
    if !state
        .rights
        .allowed(Surface::Overlay, Action::ViewBoard, role.into())
    {
        return Err(error(StatusCode::FORBIDDEN, "forbidden"));
    }
    if role != GuildRole::Guest {
        return Ok(());
    }
    let guests_can_view_board = match db.guilds().access(guild_id).await {
        Ok(access) => access.is_none_or(|access| access.guests_can_view_board),
        Err(db_error) => return Err(db_failure("overlay_media_board.board_access", &db_error)),
    };
    if guests_can_view_board {
        Ok(())
    } else {
        Err(error(StatusCode::FORBIDDEN, "forbidden"))
    }
}

/// Garde de modification d'un média existant (`403 forbidden` sinon).
pub(super) async fn ensure_can_edit(
    state: &AppState,
    auth: &AuthedOverlayClient,
    item_id: MediaBoardItemId,
) -> Result<(), Response> {
    let db = db(state)?;
    let actor = ActorInfo::from_auth(state, auth);
    ensure_actor_can_edit(db, &actor, item_id).await
}

/// Item of the caller's guild, or `404 item_not_found`.
pub(super) async fn guild_item(
    db: &Db,
    auth: &AuthedOverlayClient,
    item_id_raw: &str,
    operation: &'static str,
) -> Result<MediaBoardItem, Response> {
    let Ok(item_id) = item_id_raw.trim().parse::<MediaBoardItemId>() else {
        return Err(item_not_found());
    };
    match db.media_board().get(item_id).await {
        Ok(Some(item)) if &item.guild_id == auth.guild_id() => Ok(item),
        Ok(_) => Err(item_not_found()),
        Err(db_error) => Err(db_failure(operation, &db_error)),
    }
}

/// Garde de modification d'un média existant pour un [`ActorInfo`]
/// (`403 forbidden` sinon).
pub(crate) async fn ensure_actor_can_edit(
    db: &Db,
    actor: &ActorInfo,
    item_id: MediaBoardItemId,
) -> Result<(), Response> {
    if actor.operator {
        return Ok(());
    }
    let creator = match db.media_board().creator_member(item_id).await {
        Ok(creator) => creator.map(lc_domain::GuildMemberId::to_canonical),
        Err(db_error) => {
            return Err(db_failure("overlay_media_board.item_author", &db_error));
        }
    };
    if actor.can_edit_item(creator.as_deref()) {
        Ok(())
    } else {
        Err(error(StatusCode::FORBIDDEN, "forbidden"))
    }
}

/// `400 invalid_payload` for a display time out of bounds, not an integer, or
/// set on a media that is not an image.
fn invalid_display_duration() -> Response {
    ApiError::invalid_payload()
        .with_message(
            "La durée d’affichage doit être un entier entre 1 et 600 secondes, ou null, sur une image.",
        )
        .into_response()
}

/// Reads the optional `displayDurationSec` sent with a play once.
///
/// Absent or `null` → `None` (the guild default). The media kind is unknown
/// before the ingestion, so only the bounds are checked here: the value is
/// applied to the playback job when the ready asset is an image (see
/// [`super::media_ingestion`]).
pub(super) fn play_once_display_duration(
    raw: Option<&serde_json::Value>,
) -> Result<Option<i64>, Response> {
    match raw {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => match value.as_i64() {
            Some(seconds) if lc_domain::entities::is_valid_display_duration(seconds) => {
                Ok(Some(seconds))
            }
            _ => Err(invalid_play_once_duration()),
        },
    }
}

/// `400 invalid_payload` for a play-once display time out of bounds or not an
/// integer. The media kind is not known yet, so this message never mentions
/// the kind.
pub(super) fn invalid_play_once_duration() -> Response {
    ApiError::invalid_payload()
        .with_message("La durée d’affichage doit être un entier entre 1 et 600 secondes, ou null.")
        .into_response()
}

/// `400 invalid_payload` for a display scale out of bounds, or not an integer.
fn invalid_display_scale() -> Response {
    ApiError::invalid_payload()
        .with_message("Le facteur d’échelle doit être un entier entre 10 et 1000, ou null.")
        .into_response()
}

/// JSON seconds for a centisecond offset: whole seconds stay integers
/// (API compatibility), fractions keep their two decimals.
fn start_offset_seconds_json(centiseconds: i64) -> serde_json::Value {
    if centiseconds % 100 == 0 {
        serde_json::json!(centiseconds / 100)
    } else {
        serde_json::json!(centiseconds as f64 / 100.0)
    }
}

/// `400 invalid_payload` for a start offset that is negative, set on an image,
/// or not strictly before the end of the media.
fn invalid_start_offset() -> Response {
    ApiError::invalid_payload()
        .with_message(
            "L’offset de départ doit être un nombre positif au centième près, strictement inférieur à la durée du média.",
        )
        .into_response()
}

/// Whether the asset is an edited version of a link.
///
/// The rendered bytes are content-addressed (`upload:sha256:…`) while the
/// imported URL is kept as the display source, so the board can still find the
/// card from that link without pretending the original cache entry is the
/// edited media.
fn is_edited_asset(asset: &BoardAsset) -> bool {
    asset.source_hash.starts_with("upload:sha256:") && is_http_source_url(&asset.source_url)
}

/// A public `http(s)` source, as stored for an imported link.
fn is_http_source_url(raw: &str) -> bool {
    matches!(Url::parse(raw), Ok(url) if matches!(url.scheme(), "http" | "https"))
}

/// Nom d'auteur affiché d'un client overlay (repli label legacy).
fn board_author_name(auth: &AuthedOverlayClient) -> Option<String> {
    auth.member
        .as_ref()
        .map(|member| member.display_name.as_str())
        .or(auth.client.default_author_name.as_deref())
        .or(Some(auth.client.label.as_str()))
        .map(|value| truncate_chars(value.trim(), AUTHOR_NAME_MAX_CHARS))
        .filter(|value| !value.is_empty())
}

/// Normalise `limit` (défaut 50, clamp 1..=200, parité legacy).
fn normalize_limit(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<i64>().ok())
        .map(|value| value.clamp(1, 200) as usize)
        .unwrap_or(50)
}

/// Longueur maximale acceptée d'un curseur brut.
const CURSOR_MAX_CHARS: usize = 512;

/// Encodes the last row of a page as an opaque base64url cursor.
///
/// The text is `"{created_at}:{id}"`: the same key as the SQL
/// `ORDER BY created_at DESC, id ASC` keyset condition.
fn encode_cursor(created_at: i64, id: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{created_at}:{id}"))
}

/// Decodes a cursor without ever panicking.
///
/// Rejects bad base64, non-UTF-8 payloads, a missing `:`, a non-integer
/// creation time, an empty id and anything longer than [`CURSOR_MAX_CHARS`].
fn decode_cursor(raw: &str) -> Option<(i64, String)> {
    if raw.is_empty() || raw.chars().count() > CURSOR_MAX_CHARS {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let (created_at, id) = text.split_once(':')?;
    if id.is_empty() {
        return None;
    }
    let created_at = created_at.parse::<i64>().ok()?;
    Some((created_at, id.to_owned()))
}

/// `400 invalid_cursor` for a cursor that [`decode_cursor`] refuses.
fn invalid_cursor() -> Response {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_cursor").into_response()
}

/// `404 item_not_found`, shared by the single-item and mutation routes.
fn item_not_found() -> Response {
    error(StatusCode::NOT_FOUND, "item_not_found")
}

/// Parses the text `column` of a board row, or reports the row as corrupt.
fn parsed_column<T, E: std::fmt::Display>(
    raw: &sqlx::sqlite::SqliteRow,
    column: &'static str,
    parse: impl FnOnce(&str) -> Result<T, E>,
) -> lc_db::DbResult<T> {
    use sqlx::Row as _;

    let text: &str = raw.try_get(column)?;
    parse(text).map_err(|error| corrupt_row(format!("{column} invalide ({text}): {error}")))
}

/// B-03: read the media of a board row.
fn joined_asset(raw: &sqlx::sqlite::SqliteRow) -> lc_db::DbResult<BoardAsset> {
    use sqlx::Row as _;

    Ok(BoardAsset {
        id: parsed_column(raw, "asset_id", MediaAssetId::parse)?,
        source_hash: raw.try_get("asset_source_hash")?,
        source_url: raw.try_get("asset_source_url")?,
        kind: parsed_column(raw, "asset_kind", MediaKind::from_db_str)?,
        mime: raw.try_get("asset_mime")?,
        duration_sec: raw.try_get("asset_duration_sec")?,
        width: raw.try_get("asset_width")?,
        height: raw.try_get("asset_height")?,
        is_vertical: raw.try_get::<i64, _>("asset_is_vertical")? != 0,
        size_bytes: raw.try_get("asset_size_bytes")?,
        status: parsed_column(raw, "asset_status", MediaStatus::from_db_str)?,
        live_status: raw.try_get("asset_live_status")?,
    })
}

/// Column names of a picture joined to a board row.
///
/// Written out rather than built from a prefix: they are read for every row
/// of every page.
struct PictureColumns {
    id: &'static str,
    width: &'static str,
    height: &'static str,
    size_bytes: &'static str,
}

const ARTWORK_COLUMNS: PictureColumns = PictureColumns {
    id: "art_id",
    width: "art_width",
    height: "art_height",
    size_bytes: "art_size_bytes",
};

const THUMBNAIL_COLUMNS: PictureColumns = PictureColumns {
    id: "thumb_id",
    width: "thumb_width",
    height: "thumb_height",
    size_bytes: "thumb_size_bytes",
};

/// B-03: read a picture of a board row, `None` when the join found none.
fn joined_picture(
    raw: &sqlx::sqlite::SqliteRow,
    columns: &PictureColumns,
) -> lc_db::DbResult<Option<BoardPicture>> {
    use sqlx::Row as _;

    if raw.try_get::<Option<&str>, _>(columns.id)?.is_none() {
        return Ok(None);
    }
    Ok(Some(BoardPicture {
        id: parsed_column(raw, columns.id, MediaAssetId::parse)?,
        width: raw.try_get(columns.width)?,
        height: raw.try_get(columns.height)?,
        size_bytes: raw.try_get(columns.size_bytes)?,
    }))
}

/// B-03 (chef review) : `lower()` de SQLite ne replie que l'ASCII, alors que le
/// needle est déjà passé par `to_lowercase()` (Unicode) côté Rust. Quand le
/// needle contient des non-ASCII, on replie explicitement les majuscules
/// correspondantes avec `replace()` ; sinon on garde `lower(col)` tel quel.
fn folded_search_expr(column: &str, folds: &[(char, char)]) -> String {
    let mut expr = format!("lower({column})");
    for &(upper, lower) in folds {
        // Les littéraux insérés dans le SQL échappent `'` en le doublant.
        let upper_literal = upper.to_string().replace('\'', "''");
        let lower_literal = lower.to_string().replace('\'', "''");
        expr = format!("replace({expr}, '{upper_literal}', '{lower_literal}')");
    }
    expr
}

/// B-03: build the shared `WHERE` for the filter. `q` uses `instr(folded(col), ?)`
/// to keep the exact legacy substring semantics (`%`/`_` are literals), with
/// Unicode case folding matching Rust's `to_lowercase()` on the stored text.
fn board_filter_clause(search: Option<&str>) -> (String, Vec<String>) {
    let mut clause = String::from("b.guild_id = ?1");
    let mut binds: Vec<String> = Vec::new();
    if let Some(needle) = search {
        // Une seule passe sur le needle, bornée par ses caractères non-ASCII
        // distincts (pas par l'alphabet). Les uppercases multi-char sont
        // ignorés : c'est le seul cas exotique toléré par la spec B-03.
        let mut folds: Vec<(char, char)> = Vec::new();
        if !needle.is_ascii() {
            for lower in needle.chars().filter(|c| !c.is_ascii()) {
                let mut uppercase = lower.to_uppercase();
                let upper = match (uppercase.next(), uppercase.next()) {
                    (Some(upper), None) if upper != lower => upper,
                    _ => continue,
                };
                if !folds.iter().any(|(known, _)| *known == upper) {
                    folds.push((upper, lower));
                }
            }
        }
        let folded = |column: &str| folded_search_expr(column, &folds);
        // `created_by_name` is the name copied at creation time; the active
        // member display name is matched through the two author paths used
        // by `BoardAuthors::resolve` (legacy `row_matches` matches the
        // resolved author name).
        clause.push_str(&format!(
            " AND (instr({title}, ?2) > 0 \
                  OR instr({message}, ?2) > 0 \
                  OR instr({by_name}, ?2) > 0 \
                  OR instr({author}, ?2) > 0 \
                  OR instr({url}, ?2) > 0)",
            title = folded("b.title"),
            message = folded("b.message"),
            by_name = folded("b.created_by_name"),
            author = folded(
                "COALESCE(author_member.display_name, \
                           author_discord.display_name, b.created_by_name)"
            ),
            url = folded("a.source_url"),
        ));
        binds.push(needle.to_owned());
    }
    (clause, binds)
}

/// B-03: all page rows, with every joined asset in the same query.
///
/// `LEFT JOIN` on artwork/cover keeps rows whose extra assets are missing or
/// not ready — the payload then omits that field, exactly as before. The main
/// asset uses an inner join (legacy skipped rows with no asset), and `total`
/// is computed by [`count_board_rows`] with the same filter.
async fn load_board_page(
    db: &Db,
    guild_id: &GuildId,
    search: Option<&str>,
    limit: usize,
    cursor: Option<&(i64, String)>,
    item_id: Option<&str>,
) -> lc_db::DbResult<Vec<BoardRow>> {
    use sqlx::Row as _;

    let (filter, binds) = board_filter_clause(search);
    // `board_filter_clause` uses ?1 for the guild and ?2 for an optional search.
    let mut next_param = if search.is_some() { 3 } else { 2 };
    let mut conditions = String::new();
    if cursor.is_some() {
        // Strictly after the cursor in `created_at DESC, id ASC` order.
        conditions.push_str(&format!(
            " AND (b.created_at < ?{next_param} \
                 OR (b.created_at = ?{next_param} AND b.id > ?{}))",
            next_param + 1
        ));
        next_param += 2;
    }
    if item_id.is_some() {
        conditions.push_str(&format!(" AND b.id = ?{next_param}"));
        next_param += 1;
    }
    let limit_ph = next_param;
    let sql = format!(
        "SELECT b.id, b.guild_id, b.media_asset_id, b.title, b.message, \
                b.created_by_discord_user_id, b.created_by_name, b.created_at, b.created_by_member_id, \
                b.artwork_asset_id, b.artwork_on_overlay, b.display_duration_sec, b.display_scale_percent, \
                b.start_offset_cs, \
                a.id AS asset_id, a.source_hash AS asset_source_hash, a.source_url AS asset_source_url, \
                a.kind AS asset_kind, a.mime AS asset_mime, a.duration_sec AS asset_duration_sec, \
                a.width AS asset_width, a.height AS asset_height, \
                a.is_vertical AS asset_is_vertical, a.size_bytes AS asset_size_bytes, \
                a.status AS asset_status, a.live_status AS asset_live_status, \
                art.id AS art_id, art.width AS art_width, art.height AS art_height, \
                art.size_bytes AS art_size_bytes, \
                thumb.id AS thumb_id, thumb.width AS thumb_width, thumb.height AS thumb_height, \
                thumb.size_bytes AS thumb_size_bytes \
           FROM media_board_items b \
           JOIN media_assets a ON a.id = b.media_asset_id \
           LEFT JOIN guild_members author_member \
                  ON author_member.id = b.created_by_member_id \
                 AND author_member.removed_at IS NULL \
           LEFT JOIN guild_members author_discord \
                  ON author_discord.discord_user_id = b.created_by_discord_user_id \
                 AND author_discord.removed_at IS NULL \
           LEFT JOIN media_assets art \
                  ON art.id = b.artwork_asset_id AND art.status = 'READY' \
           LEFT JOIN media_assets cover ON cover.id = a.cover_asset_id \
           LEFT JOIN media_assets thumb \
                  ON thumb.id = cover.id AND thumb.status = 'READY' AND thumb.kind = 'IMAGE' \
          WHERE {filter}{conditions} \
          ORDER BY b.created_at DESC, b.id ASC \
          LIMIT ?{limit_ph}"
    );
    let mut query = sqlx::query(&sql).bind(guild_id.as_str());
    for value in &binds {
        query = query.bind(value.as_str());
    }
    if let Some((created_at, id)) = cursor {
        query = query.bind(*created_at).bind(id.as_str());
    }
    if let Some(item_id) = item_id {
        query = query.bind(item_id);
    }
    let raw_rows = query
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(db.pool())
        .await
        .map_err(lc_db::DbError::from)?;

    let mut rows = Vec::with_capacity(raw_rows.len());
    for raw in raw_rows {
        let item_id_raw: String = raw.try_get("id")?;
        let guild_raw: String = raw.try_get("guild_id")?;
        let asset_id_raw: String = raw.try_get("media_asset_id")?;
        let created_at_ms: i64 = raw.try_get("created_at")?;
        let artwork_raw: Option<String> = raw.try_get("artwork_asset_id")?;
        let artwork_on_overlay: i64 = raw.try_get("artwork_on_overlay")?;
        let item = MediaBoardItem {
            id: MediaBoardItemId::parse(&item_id_raw)
                .map_err(|error| corrupt_row(format!("id invalide ({item_id_raw}): {error}")))?,
            guild_id: GuildId::parse(&guild_raw).map_err(|error| {
                corrupt_row(format!("guild_id invalide ({guild_raw}): {error}"))
            })?,
            media_asset_id: MediaAssetId::parse(&asset_id_raw).map_err(|error| {
                corrupt_row(format!("media_asset_id invalide ({asset_id_raw}): {error}"))
            })?,
            title: raw.try_get("title")?,
            message: raw.try_get("message")?,
            created_by_discord_user_id: raw.try_get("created_by_discord_user_id")?,
            created_by_name: raw.try_get("created_by_name")?,
            created_at: lc_domain::time::ms_to_datetime(created_at_ms)
                .ok_or_else(|| corrupt_row(format!("created_at invalide ({created_at_ms})")))?,
            artwork_asset_id: artwork_raw
                .as_deref()
                .map(MediaAssetId::parse)
                .transpose()
                .map_err(|error| corrupt_row(format!("artwork_asset_id invalide: {error}")))?,
            artwork_on_overlay: artwork_on_overlay != 0,
            display_duration_sec: raw.try_get("display_duration_sec")?,
            display_scale_percent: raw.try_get("display_scale_percent")?,
            start_offset_cs: raw.try_get("start_offset_cs")?,
        };
        rows.push(BoardRow {
            item,
            asset: joined_asset(&raw)?,
            artwork: joined_picture(&raw, &ARTWORK_COLUMNS)?,
            thumbnail: joined_picture(&raw, &THUMBNAIL_COLUMNS)?,
            created_by_member_id: raw.try_get("created_by_member_id")?,
        });
    }
    Ok(rows)
}

/// B-03: count matching rows with the exact same filter as the page query.
async fn count_board_rows(
    db: &Db,
    guild_id: &GuildId,
    search: Option<&str>,
) -> lc_db::DbResult<usize> {
    use sqlx::Row as _;

    let (filter, binds) = board_filter_clause(search);
    let sql = format!(
        "SELECT COUNT(*) AS total FROM media_board_items b \
                JOIN media_assets a ON a.id = b.media_asset_id \
                LEFT JOIN guild_members author_member \
                       ON author_member.id = b.created_by_member_id \
                      AND author_member.removed_at IS NULL \
                LEFT JOIN guild_members author_discord \
                       ON author_discord.discord_user_id = b.created_by_discord_user_id \
                      AND author_discord.removed_at IS NULL \
          WHERE {filter}"
    );
    let mut query = sqlx::query(&sql).bind(guild_id.as_str());
    for value in &binds {
        query = query.bind(value.as_str());
    }
    let total: i64 = query
        .fetch_one(db.pool())
        .await
        .map_err(lc_db::DbError::from)?
        .try_get("total")?;
    Ok(usize::try_from(total).unwrap_or(0))
}
/// Ligne de board paginée en SQL : item et assets joints en une seule requête.
struct BoardRow {
    item: MediaBoardItem,
    /// Le média lui-même.
    asset: BoardAsset,
    /// Illustration prête, si elle existe.
    artwork: Option<BoardPicture>,
    /// Miniature de la vidéo (couverture prête), si elle existe.
    thumbnail: Option<BoardPicture>,
    /// Membre auteur (`media_board_items.created_by_member_id`), s'il est connu.
    created_by_member_id: Option<String>,
}

/// The columns of a media that the board shows, and only those: a page reads
/// them up to 200 times.
struct BoardAsset {
    id: MediaAssetId,
    source_hash: String,
    source_url: String,
    kind: MediaKind,
    mime: String,
    duration_sec: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    is_vertical: bool,
    size_bytes: i64,
    status: MediaStatus,
    /// Last status of a live (`ONLINE` / `OFFLINE`), `None` otherwise.
    live_status: Option<String>,
}

/// A picture joined to a board row. The page query only joins ready ones.
struct BoardPicture {
    id: MediaAssetId,
    width: Option<i64>,
    height: Option<i64>,
    size_bytes: i64,
}

/// Auteur canonique d'un média du board.
struct BoardAuthor {
    key: String,
    name: String,
}

/// Index des membres actifs de la guilde, pour attribuer chaque média à son auteur.
struct BoardAuthors<'a> {
    by_member_id: HashMap<String, &'a GuildMember>,
    by_discord_user_id: HashMap<String, &'a GuildMember>,
}

impl<'a> BoardAuthors<'a> {
    fn new(members: &'a [GuildMember]) -> Self {
        let mut by_member_id = HashMap::with_capacity(members.len());
        let mut by_discord_user_id = HashMap::new();
        for member in members {
            by_member_id.insert(member.id.to_canonical(), member);
            if let Some(discord_user_id) = member.discord_user_id.as_deref() {
                by_discord_user_id.insert(discord_user_id.to_owned(), member);
            }
        }
        Self {
            by_member_id,
            by_discord_user_id,
        }
    }

    fn resolve(&self, row: &BoardRow) -> Option<BoardAuthor> {
        let member = row
            .created_by_member_id
            .as_deref()
            .and_then(|member_id| self.by_member_id.get(member_id).copied())
            .or_else(|| {
                row.item
                    .created_by_discord_user_id
                    .as_deref()
                    .and_then(|discord_user_id| {
                        self.by_discord_user_id.get(discord_user_id).copied()
                    })
            });
        if let Some(member) = member {
            return Some(BoardAuthor {
                key: format!("member:{}", member.id.to_canonical()),
                name: member.display_name.clone(),
            });
        }
        let name = row.item.created_by_name.clone()?;
        let key = match (
            row.created_by_member_id.as_deref(),
            row.item.created_by_discord_user_id.as_deref(),
        ) {
            (Some(member_id), _) => format!("member:{member_id}"),
            (None, Some(discord_user_id)) => format!("discord:{discord_user_id}"),
            (None, None) => format!("name:{name}"),
        };
        Some(BoardAuthor { key, name })
    }
}
/// Erreur `Corrupt` ciblée pour une ligne de board illisible.
fn corrupt_row(detail: String) -> lc_db::DbError {
    lc_db::DbError::Corrupt {
        table: "media_board_items",
        detail,
    }
}

/// When a media that no card shows any more leaves the cache.
pub(super) fn released_expiry(state: &AppState) -> UtcDateTime {
    let release_seconds = i64::try_from(state.runtime().media_cache_ttl_hours())
        .unwrap_or(i64::MAX / 3_600)
        .saturating_mul(3_600);
    now(state) + time::Duration::seconds(release_seconds)
}

/// Supprime un item de board et libère l'expiration épinglée si l'asset n'est
/// plus référencé, le tout dans une transaction (AUD-A2-013).
///
/// With `shown`, only an item that still shows this media is deleted.
pub(super) async fn delete_item_and_release(
    db: &Db,
    item_id: MediaBoardItemId,
    guild_id: &GuildId,
    shown: Option<MediaAssetId>,
    asset_ids: &[Option<MediaAssetId>],
    released_expiry: UtcDateTime,
) -> lc_db::DbResult<bool> {
    let mut transaction = db.pool().begin().await.map_err(lc_db::DbError::from)?;

    let shown = shown.map(|asset_id| asset_id.to_canonical());
    let deleted = sqlx::query(
        "DELETE FROM media_board_items \
          WHERE id = ? AND guild_id = ? AND media_asset_id = COALESCE(?, media_asset_id)",
    )
    .bind(item_id.to_canonical())
    .bind(guild_id.as_str())
    .bind(shown)
    .execute(&mut *transaction)
    .await
    .map_err(lc_db::DbError::from)?
    .rows_affected()
        > 0;

    for media_asset_id in asset_ids.iter().flatten().filter(|_| deleted) {
        let remaining = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM media_board_items \
              WHERE media_asset_id = ? OR artwork_asset_id = ?",
        )
        .bind(media_asset_id.to_canonical())
        .bind(media_asset_id.to_canonical())
        .fetch_one(&mut *transaction)
        .await
        .map_err(lc_db::DbError::from)?;
        if remaining == 0 {
            // `touch_last_accessed` ne peut pas rejoindre la transaction
            // (repository séparé) : l'UPDATE est fait directement sur la même
            // connexion pour rester atomique avec la suppression.
            sqlx::query(
                "UPDATE media_assets SET last_accessed_at = ?, expires_at = ? WHERE id = ?",
            )
            .bind(lc_domain::time::datetime_to_ms(UtcDateTime::now()))
            .bind(lc_domain::time::datetime_to_ms(released_expiry))
            .bind(media_asset_id.to_canonical())
            .execute(&mut *transaction)
            .await
            .map_err(lc_db::DbError::from)?;
            // Its cover (a video's thumbnail, an audio's album art) was
            // pinned with it, unless an item still shows it as its picture.
            sqlx::query(
                "UPDATE media_assets SET last_accessed_at = ?, expires_at = ? \
                  WHERE id = (SELECT cover_asset_id FROM media_assets WHERE id = ?) \
                    AND id NOT IN (SELECT artwork_asset_id FROM media_board_items \
                                    WHERE artwork_asset_id IS NOT NULL)",
            )
            .bind(lc_domain::time::datetime_to_ms(UtcDateTime::now()))
            .bind(lc_domain::time::datetime_to_ms(released_expiry))
            .bind(media_asset_id.to_canonical())
            .execute(&mut *transaction)
            .await
            .map_err(lc_db::DbError::from)?;
        }
    }

    transaction.commit().await.map_err(lc_db::DbError::from)?;
    Ok(deleted)
}

/// Error vocabulary shared by the REST responses and `media.ingestion`.
///
/// `rest_code` is the detailed code documented by the REST contract
/// (`UNSUPPORTED_SOURCE`, `BOARD_STORAGE_LIMIT_REACHED`, ...); `ws_code` is the
/// single machine code carried by the protocol payload.
pub(super) struct MediaErrorPayload {
    /// HTTP status of the synchronous equivalent.
    status: StatusCode,
    /// Value of the REST `error` field.
    error: &'static str,
    /// Value of the REST detailed `code` field, when the contract has one.
    rest_code: Option<&'static str>,
    /// Readable message, when available.
    message: Option<String>,
    /// Machine code used by `media.ingestion`.
    ws_code: &'static str,
}

impl MediaErrorPayload {
    /// `500 {"error":"internal_error"}` / `{code:"internal_error"}`.
    fn internal() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error: "internal_error",
            rest_code: None,
            message: None,
            ws_code: "internal_error",
        }
    }

    /// Builds the synchronous REST response from the same data.
    fn response(&self) -> Response {
        let mut body = serde_json::Map::new();
        body.insert(
            "error".to_owned(),
            serde_json::Value::String(self.error.to_owned()),
        );
        if let Some(code) = self.rest_code {
            body.insert(
                "code".to_owned(),
                serde_json::Value::String(code.to_owned()),
            );
        }
        if let Some(message) = &self.message {
            body.insert(
                "message".to_owned(),
                serde_json::Value::String(message.clone()),
            );
        }
        json_response(self.status, serde_json::Value::Object(body))
    }

    /// Builds the asynchronous failure sent through `media.ingestion`.
    fn failure(&self) -> IngestionFailure {
        IngestionFailure {
            code: self.ws_code,
            message: self.message.clone(),
        }
    }
}

/// Traduit une erreur du service média (`Database`/`Unavailable` → 500, comme
/// le board legacy qui ne documente que `422 media_ingestion_failed`).
fn media_service_error_payload(service_error: &MediaServiceError) -> MediaErrorPayload {
    if let Some(media_error) = service_error.media_error() {
        // The board shows a sentence for people; the technical detail (an
        // ffmpeg line, a yt-dlp error) stays in the logs.
        tracing::info!(
            code = media_error.code().as_str(),
            detail = media_error.message(),
            raw = media_error.raw_message().unwrap_or(""),
            "média du board refusé"
        );
        return MediaErrorPayload {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            error: "media_ingestion_failed",
            rest_code: Some(media_error.code().as_str()),
            message: service_error.user_message_fr().map(str::to_owned),
            ws_code: "media_ingestion_failed",
        };
    }
    tracing::warn!(error = %service_error, "opération média du board impossible");
    MediaErrorPayload::internal()
}

/// Asynchronous failure for a media-service error.
pub(super) fn media_service_failure(service_error: &MediaServiceError) -> IngestionFailure {
    media_service_error_payload(service_error).failure()
}

/// Réponse REST d'une erreur du service média.
pub(super) fn media_service_error(service_error: &MediaServiceError) -> Response {
    media_service_error_payload(service_error).response()
}

/// JSON extraction error response.
///
/// Exceeding the global limit (`DefaultBodyLimit`, 1 MiB) keeps its `413`
/// status; other rejections remain `400 invalid_payload` (AUD-A2-009).
pub(super) fn json_rejection_error(rejection: JsonRejection) -> Response {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large").into_response();
    }
    invalid_json()
}

/// Réponse `400 invalid_payload` pour un corps JSON malformé (AUD-A2-009).
fn invalid_json() -> Response {
    ApiError::invalid_payload()
        .with_message("Le corps de la requête n’est pas un JSON valide.")
        .into_response()
}

/// Tronque proprement (frontières UTF-8) après trim.
pub(super) fn truncate_chars(raw: &str, max: usize) -> String {
    raw.trim()
        .chars()
        .take(max)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Normalise un champ texte optionnel : null/vide → `None`, sinon tronqué.
fn normalize_optional_text(value: Option<&serde_json::Value>, max: usize) -> Option<String> {
    match value {
        Some(serde_json::Value::String(raw)) => {
            let trimmed = truncate_chars(raw, max);
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        _ => None,
    }
}

/// Interprète `forceRefresh` (booléen JSON, `"true"`/`"1"`/`"on"` legacy).
fn coerce_flag(value: Option<&serde_json::Value>) -> bool {
    match value {
        Some(serde_json::Value::Bool(flag)) => *flag,
        Some(serde_json::Value::String(raw)) => matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        Some(serde_json::Value::Number(number)) => number.as_i64().is_some_and(|value| value != 0),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    };
    use std::thread::ThreadId;

    use lc_domain::rights::{Action, RightsRole, RightsTable, Surface};
    use lc_domain::{
        FixedClock, Guild, GuildId, GuildMember, GuildMemberId, GuildRole, MediaAsset,
        MediaAssetId, MediaBoardItem, MediaBoardItemId, MediaKind, MediaStatus, OverlayClient,
        OverlayClientId, OverlaySessionMode,
    };
    use serde_json::json;
    use tempfile::TempDir;
    use time::{Duration as TimeDuration, UtcDateTime};
    use tracing::dispatcher::Dispatch;
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::Layer;

    /// Compteurs SQL d'une seule connexion (celle du test qui les a attachés).
    #[derive(Default)]
    struct SqlCounts {
        asset_lookups: AtomicUsize,
        statements: AtomicUsize,
    }

    /// Répartition des événements `sqlx::query` par connexion.
    ///
    /// sqlx-sqlite journalise chaque requête depuis le thread dédié de sa
    /// connexion. `cargo test` lance tous les tests dans un seul processus :
    /// un compteur global additionne donc le SQL des tests voisins (observé :
    /// 55 « lookups » sur une page qui n'en fait aucun). Chaque test marque sa
    /// connexion avec une requête jeton ; le thread qui la journalise est
    /// alors rattaché aux compteurs de ce test, et lui seul.
    #[derive(Default)]
    struct SqlProbeRegistry {
        pending: Mutex<HashMap<String, Arc<SqlCounts>>>,
        by_thread: Mutex<HashMap<ThreadId, Arc<SqlCounts>>>,
    }

    const SQL_PROBE_MARKER: &str = "lc_sql_probe_";
    /// La requête du N+1 legacy (~2 fois par item), absente de la liste paginée.
    const ASSET_LOOKUP_SQL: &str = "FROM media_assets WHERE id = ?";

    struct SqlProbeLayer(Arc<SqlProbeRegistry>);

    impl<S: tracing::Subscriber> Layer<S> for SqlProbeLayer {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            // Pas de filtre de niveau : une requête lente (≥ 1 s sous charge)
            // est journalisée en WARN par sqlx et doit compter aussi.
            if event.metadata().target() != "sqlx::query" {
                return;
            }
            /// `db.statement` porte le SQL complet, `summary` ses premiers mots
            /// (et tout le SQL quand il est court) : on lit les deux.
            #[derive(Default)]
            struct StatementVisitor(String);
            impl StatementVisitor {
                fn push(&mut self, field: &tracing::field::Field, text: &str) {
                    if matches!(field.name(), "db.statement" | "summary") {
                        self.0.push_str(text);
                        self.0.push('\n');
                    }
                }
            }
            impl tracing::field::Visit for StatementVisitor {
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    self.push(field, value);
                }
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.push(field, &format!("{value:?}"));
                }
            }
            let mut visitor = StatementVisitor::default();
            event.record(&mut visitor);
            let statement = visitor.0;
            let thread = std::thread::current().id();

            if let Some(position) = statement.find(SQL_PROBE_MARKER) {
                let token: String = statement[position..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                let counts = self.0.pending.lock().expect("jetons SQL").remove(&token);
                if let Some(counts) = counts {
                    self.0
                        .by_thread
                        .lock()
                        .expect("threads SQL")
                        .insert(thread, counts);
                }
                return;
            }
            let counts = self
                .0
                .by_thread
                .lock()
                .expect("threads SQL")
                .get(&thread)
                .cloned();
            if let Some(counts) = counts {
                counts.statements.fetch_add(1, Ordering::SeqCst);
                if statement.contains(ASSET_LOOKUP_SQL) {
                    counts.asset_lookups.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    }

    /// Installé une seule fois avec un filtre DEBUG pour rendre les événements
    /// sqlx visibles.
    fn sql_probe_registry() -> Arc<SqlProbeRegistry> {
        static REGISTRY: OnceLock<Arc<SqlProbeRegistry>> = OnceLock::new();
        REGISTRY
            .get_or_init(|| {
                let registry = Arc::new(SqlProbeRegistry::default());
                let subscriber = tracing_subscriber::registry()
                    .with(SqlProbeLayer(registry.clone()))
                    .with(tracing_subscriber::filter::LevelFilter::DEBUG);
                tracing::dispatcher::set_global_default(Dispatch::new(subscriber))
                    .expect("subscriber SQL global");
                registry
            })
            .clone()
    }

    /// Compte le SQL de l'unique connexion d'une base en mémoire
    /// (`Db::open_in_memory` force une connexion, donc un seul thread).
    struct SqlProbe(Arc<SqlCounts>);

    impl SqlProbe {
        async fn attach(db: &lc_db::Db) -> Self {
            assert_eq!(
                db.pool().options().get_max_connections(),
                1,
                "la sonde SQL suit une seule connexion"
            );
            let registry = sql_probe_registry();
            let counts = Arc::new(SqlCounts::default());
            let token = format!("{SQL_PROBE_MARKER}{}", uuid::Uuid::new_v4().simple());
            registry
                .pending
                .lock()
                .expect("jetons SQL")
                .insert(token.clone(), counts.clone());
            sqlx::query(&format!("SELECT 1 AS {token} WHERE 1 = 1"))
                .execute(db.pool())
                .await
                .expect("requête jeton");
            assert!(
                !registry
                    .pending
                    .lock()
                    .expect("jetons SQL")
                    .contains_key(&token),
                "la requête jeton n'a pas été journalisée (instrumentation cassée)"
            );
            Self(counts)
        }

        fn reset(&self) {
            self.0.asset_lookups.store(0, Ordering::SeqCst);
            self.0.statements.store(0, Ordering::SeqCst);
        }

        fn asset_lookups(&self) -> usize {
            self.0.asset_lookups.load(Ordering::SeqCst)
        }

        fn statements(&self) -> usize {
            self.0.statements.load(Ordering::SeqCst)
        }
    }

    use super::super::auth::{hash_token, AuthedOverlayClient};
    use super::{
        coerce_flag, decode_cursor, delete_item_payload, encode_cursor, get_item_payload,
        list_items_payload, normalize_limit, update_item_payload, ItemTitle, ListQuery,
    };
    use axum::http::StatusCode;

    use crate::app::AppState;
    use crate::config::Config;
    use crate::http::overlay::ActorInfo;
    use crate::shutdown::Shutdown;

    fn fixed_now() -> UtcDateTime {
        time::macros::utc_datetime!(2026-11-10 12:00:00)
    }

    fn guild() -> GuildId {
        GuildId::parse("123456789012345678").expect("guild id valide")
    }

    fn test_config(media_dir: &std::path::Path) -> Config {
        let pairs: Vec<(String, String)> = vec![
            ("API_URL".to_owned(), "http://127.0.0.1:8099".to_owned()),
            (
                "MEDIA_URL_SECRET".to_owned(),
                "secret-de-test-overlay".to_owned(),
            ),
            (
                "MEDIA_STORAGE_DIR".to_owned(),
                media_dir.to_string_lossy().into_owned(),
            ),
        ];
        Config::from_pairs(pairs).expect("configuration de test valide")
    }

    fn overlay_client(token: &str) -> OverlayClient {
        OverlayClient {
            id: OverlayClientId::new_v4(),
            guild_id: guild(),
            label: "Poste".to_owned(),
            token_hash: hash_token(token),
            session_mode: OverlaySessionMode::Normal,
            default_author_name: None,
            default_author_image: None,
            created_by_discord_user_id: None,
            device_hash: None,
            last_seen_at: None,
            created_at: fixed_now(),
            revoked_at: None,
        }
    }

    fn member(discord_user_id: Option<&str>) -> GuildMember {
        GuildMember {
            id: GuildMemberId::new_v4(),
            guild_id: guild(),
            display_name: "Alice".to_owned(),
            avatar: None,
            role: GuildRole::Member,
            created_at: fixed_now() - TimeDuration::minutes(1),
            removed_at: None,
            discord_user_id: discord_user_id.map(str::to_owned),
            profile_custom: false,
            discord_synced_at: None,
        }
    }

    async fn insert_asset(
        db: &lc_db::Db,
        media_dir: &std::path::Path,
        name: &str,
        kind: MediaKind,
    ) -> MediaAsset {
        let path = media_dir.join(name);
        tokio::fs::write(&path, b"asset")
            .await
            .expect("écriture média");
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: format!("hash-{name}"),
            source_url: format!("https://example.test/{name}"),
            source_title: Some(format!("Source {name}")),
            kind,
            mime: "video/mp4".to_owned(),
            duration_sec: Some(30),
            duration_cs: Some(3000),
            width: None,
            height: None,
            is_vertical: false,
            crop: None,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: 5,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: fixed_now(),
            expires_at: fixed_now() + TimeDuration::hours(1),
            created_at: fixed_now(),
        };
        db.media_assets()
            .insert(&asset)
            .await
            .expect("insertion média");
        asset
    }

    async fn insert_item(
        db: &lc_db::Db,
        asset: &MediaAsset,
        title: Option<&str>,
        message: Option<&str>,
        author_name: Option<&str>,
        created_at: UtcDateTime,
    ) -> MediaBoardItemId {
        insert_item_in_guild(db, &guild(), asset, title, message, author_name, created_at).await
    }

    async fn insert_item_in_guild(
        db: &lc_db::Db,
        guild_id: &GuildId,
        asset: &MediaAsset,
        title: Option<&str>,
        message: Option<&str>,
        author_name: Option<&str>,
        created_at: UtcDateTime,
    ) -> MediaBoardItemId {
        let item = MediaBoardItem {
            id: MediaBoardItemId::new_v4(),
            guild_id: guild_id.clone(),
            media_asset_id: asset.id,
            title: title.map(str::to_owned),
            message: message.map(str::to_owned),
            created_by_discord_user_id: None,
            created_by_name: author_name.map(str::to_owned),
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
        item.id
    }

    async fn harness(media_dir: &std::path::Path) -> (AppState, lc_db::Db, OverlayClient) {
        let db = lc_db::Db::open_in_memory(&lc_db::DbConfig::default())
            .await
            .expect("base en mémoire");
        db.guilds()
            .upsert(&Guild {
                id: guild(),
                name: Some("Test".to_owned()),
                busy_until: None,
                default_media_time: None,
                max_media_time: None,
                display_media_full: false,
            })
            .await
            .expect("guild");
        let client = overlay_client("token-de-test");
        db.overlay_clients().create(&client).await.expect("client");
        let clock: Arc<dyn lc_domain::Clock> = Arc::new(FixedClock::new(fixed_now()));
        let state = AppState::new(
            Arc::new(test_config(media_dir)),
            Some(db.clone()),
            Shutdown::detached(),
        )
        .with_clock(clock);
        (state, db, client)
    }

    fn auth(client: &OverlayClient, member: Option<GuildMember>) -> AuthedOverlayClient {
        AuthedOverlayClient {
            client: client.clone(),
            member,
            authenticated_at: fixed_now(),
        }
    }

    async fn list_result(
        state: &AppState,
        client: &OverlayClient,
        member: Option<GuildMember>,
        query: ListQuery,
    ) -> Result<serde_json::Value, axum::response::Response> {
        let actor = ActorInfo::from_auth(state, &auth(client, member));
        let page = list_items_payload(state, &actor, &query).await?;
        let body = serde_json::to_value(&page).expect("JSON");
        // Same bytes as the tree of values: keys stay in alphabetical order.
        assert_eq!(
            serde_json::to_string(&page).expect("JSON"),
            body.to_string()
        );
        Ok(body)
    }

    async fn list(
        state: &AppState,
        client: &OverlayClient,
        member: Option<GuildMember>,
        query: ListQuery,
    ) -> serde_json::Value {
        list_result(state, client, member, query)
            .await
            .expect("liste du board")
    }

    async fn get_item_result(
        state: &AppState,
        client: &OverlayClient,
        member: Option<GuildMember>,
        item_id: &str,
    ) -> Result<serde_json::Value, axum::response::Response> {
        let actor = ActorInfo::from_auth(state, &auth(client, member));
        get_item_payload(state, &actor, item_id)
            .await
            .map(|entry| serde_json::to_value(entry).expect("JSON"))
    }

    async fn response_json(response: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("corps de réponse");
        serde_json::from_slice(&bytes).expect("JSON d'erreur")
    }

    #[test]
    fn a_requested_title_falls_back_to_the_source_title_when_empty() {
        let source = Some("Titre de la vidéo");
        assert_eq!(
            ItemTitle::Requested(None).resolve(source).as_deref(),
            source
        );
        assert_eq!(
            ItemTitle::Requested(Some("   ".to_owned()))
                .resolve(source)
                .as_deref(),
            source
        );
        // A typed title always wins.
        assert_eq!(
            ItemTitle::Requested(Some("  Mon titre ".to_owned()))
                .resolve(source)
                .as_deref(),
            Some("Mon titre")
        );
        assert_eq!(ItemTitle::Requested(None).resolve(None), None);
    }

    #[test]
    fn a_copied_title_never_takes_the_source_title() {
        let source = Some("Titre de la vidéo");
        assert_eq!(ItemTitle::Copied(None).resolve(source), None);
        assert_eq!(
            ItemTitle::Copied(Some("Titre copié".to_owned()))
                .resolve(source)
                .as_deref(),
            Some("Titre copié")
        );
    }

    #[test]
    fn coerce_flag_accepts_legacy_truthy_values() {
        // AUD-A2-014 : `toBooleanFlag` legacy accepte aussi "on".
        for value in [
            json!(true),
            json!(1),
            json!("1"),
            json!("true"),
            json!("TRUE"),
            json!("yes"),
            json!("on"),
            json!(" On "),
        ] {
            assert!(coerce_flag(Some(&value)), "valeur acceptee : {value}");
        }
        for value in [json!(false), json!(0), json!("0"), json!("no"), json!("")] {
            assert!(!coerce_flag(Some(&value)), "valeur refusee : {value}");
        }
        assert!(!coerce_flag(None));
    }

    async fn seeded_board(
        media_dir: &std::path::Path,
    ) -> (AppState, lc_db::Db, OverlayClient, Vec<MediaBoardItemId>) {
        let (state, db, client) = harness(media_dir).await;
        let a = insert_asset(&db, media_dir, "alpha.mp4", MediaKind::Video).await;
        let b = insert_asset(&db, media_dir, "beta.mp4", MediaKind::Video).await;
        let c = insert_asset(&db, media_dir, "gamma.mp4", MediaKind::Video).await;
        let t0 = fixed_now() - TimeDuration::minutes(3);
        let mut ids = Vec::new();
        ids.push(
            insert_item(
                &db,
                &a,
                Some("100% Alpha"),
                Some("note _ brute"),
                Some("Alice"),
                t0,
            )
            .await,
        );
        ids.push(
            insert_item(
                &db,
                &b,
                Some("Beta"),
                Some("note normale"),
                Some("Bob"),
                t0 + TimeDuration::minutes(1),
            )
            .await,
        );
        ids.push(
            insert_item(
                &db,
                &c,
                Some("Gamma"),
                None,
                Some("Alice"),
                t0 + TimeDuration::minutes(2),
            )
            .await,
        );
        (state, db, client, ids)
    }

    fn query(q: Option<&str>, limit: Option<&str>, cursor: Option<&str>) -> ListQuery {
        ListQuery {
            q: q.map(str::to_owned),
            limit: limit.map(str::to_owned),
            cursor: cursor.map(str::to_owned),
            guild_id: None,
        }
    }

    fn titles(body: &serde_json::Value) -> Vec<String> {
        body["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["title"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn item_ids(body: &serde_json::Value) -> Vec<String> {
        body["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["id"].as_str().expect("id").to_owned())
            .collect()
    }

    fn next_cursor(body: &serde_json::Value) -> Option<String> {
        body["nextCursor"].as_str().map(str::to_owned)
    }

    /// `q` and `limit` keep their legacy semantics: substring matching (with
    /// literal `%`/`_` and case insensitivity), stable order and clamped
    /// limits. The first page has a total; it never exposes an `offset`.
    #[tokio::test]
    async fn board_list_keeps_filter_order_and_limit_semantics() {
        let dir = TempDir::new().expect("tempdir");
        let (state, _db, client, ids) = seeded_board(dir.path()).await;
        let expected_all = vec![
            "Gamma".to_owned(),
            "Beta".to_owned(),
            "100% Alpha".to_owned(),
        ];

        for (label, q, limit, want_total, want_limit, want_titles) in [
            ("défaut", None, None, 3, 50, expected_all.clone()),
            ("q vide", Some(""), None, 3, 50, expected_all.clone()),
            ("q inconnu", Some("zzz"), None, 0, 50, Vec::new()),
            (
                "q insensible à la casse",
                Some("alPhA"),
                None,
                1,
                50,
                vec!["100% Alpha".to_owned()],
            ),
            (
                "q avec % littéral",
                Some("100%"),
                None,
                1,
                50,
                vec!["100% Alpha".to_owned()],
            ),
            (
                "q avec _ littéral",
                Some("note _ brute"),
                None,
                1,
                50,
                vec!["100% Alpha".to_owned()],
            ),
            (
                "q sur message",
                Some("note normale"),
                None,
                1,
                50,
                vec!["Beta".to_owned()],
            ),
            (
                "q sur auteur",
                Some("ALICE"),
                None,
                2,
                50,
                vec!["Gamma".to_owned(), "100% Alpha".to_owned()],
            ),
            (
                "q sur URL source",
                Some("beta.mp4"),
                None,
                1,
                50,
                vec!["Beta".to_owned()],
            ),
            (
                "limite legacy 0",
                None,
                Some("0"),
                3,
                1,
                vec!["Gamma".to_owned()],
            ),
            (
                "limite legacy 999",
                None,
                Some("999"),
                3,
                200,
                expected_all.clone(),
            ),
        ] {
            let body = list(&state, &client, None, query(q, limit, None)).await;
            assert_eq!(body["total"], want_total, "{label}");
            assert_eq!(body["limit"], want_limit, "{label}");
            assert_eq!(titles(&body), want_titles, "{label}");
            assert!(
                body.get("offset").is_none(),
                "la réponse ne doit plus exposer offset : {label}"
            );
        }

        // Les identifiants et l'ordre restent stables pour la page par défaut.
        let body = list(&state, &client, None, query(None, None, None)).await;
        assert_eq!(
            item_ids(&body),
            vec![
                ids[2].to_canonical(),
                ids[1].to_canonical(),
                ids[0].to_canonical()
            ]
        );
        assert!(next_cursor(&body).is_none(), "board complet en une page");
    }

    /// Seed `count` items with distinct creation times, oldest first.
    async fn seed_distinct_items(
        db: &lc_db::Db,
        media_dir: &std::path::Path,
        prefix: &str,
        count: usize,
    ) -> Vec<MediaBoardItemId> {
        let t0 = fixed_now() - TimeDuration::hours(1);
        let mut ids = Vec::with_capacity(count);
        for index in 0..count {
            let name = format!("{prefix}-{index}.mp4");
            let asset = insert_asset(db, media_dir, &name, MediaKind::Video).await;
            ids.push(
                insert_item(
                    db,
                    &asset,
                    Some(&format!("Item {index}")),
                    None,
                    Some("Alice"),
                    t0 + TimeDuration::minutes(i64::try_from(index).expect("index i64")),
                )
                .await,
            );
        }
        ids
    }

    /// Walk every cursor page and return the ids seen, checking the totals.
    async fn walk_board(
        state: &AppState,
        client: &OverlayClient,
        q: Option<&str>,
        limit: usize,
        first_total: usize,
    ) -> (Vec<String>, usize) {
        let mut cursor = None;
        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            let body = list(
                state,
                client,
                None,
                query(q, Some(&limit.to_string()), cursor.as_deref()),
            )
            .await;
            if pages == 0 {
                assert_eq!(body["total"], first_total, "total de la première page");
            } else {
                assert!(body["total"].is_null(), "total null après la première page");
            }
            assert_eq!(body["limit"], limit);
            let page = item_ids(&body);
            assert!(
                !page.is_empty() || pages > 0,
                "une page intermédiaire est vide"
            );
            seen.extend(page);
            pages += 1;
            assert!(pages <= 20, "la pagination ne progresse pas");
            match next_cursor(&body) {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        (seen, pages)
    }

    /// A walk of 7 items, 3 per page, sees every id once in order; only the
    /// first page reports a total.
    #[tokio::test]
    async fn board_list_walks_seven_items_by_cursor() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;
        let ids = seed_distinct_items(&db, dir.path(), "walk", 7).await;
        let expected: Vec<String> = ids.iter().rev().map(|id| id.to_canonical()).collect();

        let (seen, pages) = walk_board(&state, &client, None, 3, 7).await;
        assert_eq!(pages, 3);
        assert_eq!(seen, expected);
    }

    /// Deleting an item already read on page 2 must not shift page 3: the keyset
    /// cursor names a row, not an offset.
    #[tokio::test]
    async fn board_list_deleting_a_read_item_does_not_skip_the_rest() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;
        let ids = seed_distinct_items(&db, dir.path(), "delete", 7).await;

        let first = list(&state, &client, None, query(None, Some("3"), None)).await;
        let second_cursor = next_cursor(&first).expect("curseur page 2");
        let second = list(
            &state,
            &client,
            None,
            query(None, Some("3"), Some(&second_cursor)),
        )
        .await;
        let deleted_id = item_ids(&second)[1].clone();
        let deleted = MediaBoardItemId::parse(&deleted_id).expect("id supprimé");
        assert!(db.media_board().delete(deleted).await.expect("suppression"));
        let third_cursor = next_cursor(&second).expect("curseur page 3");
        let third = list(
            &state,
            &client,
            None,
            query(None, Some("3"), Some(&third_cursor)),
        )
        .await;

        let deleted_page = item_ids(&third);
        assert!(
            !deleted_page.contains(&deleted_id),
            "l'item supprimé ne revient pas dans la page suivante"
        );
        let mut seen = item_ids(&first);
        seen.extend(item_ids(&second));
        seen.extend(deleted_page);
        // The deleted row was already read on page 2; every other row must
        // still be seen exactly once, in order.
        let expected: Vec<String> = ids.iter().rev().map(|id| id.to_canonical()).collect();
        assert_eq!(seen, expected);
        let remaining: Vec<&String> = expected.iter().filter(|id| *id != &deleted_id).collect();
        for id in remaining {
            assert_eq!(
                seen.iter().filter(|seen_id| *seen_id == id).count(),
                1,
                "chaque item restant est vu une fois : {id}"
            );
        }
        assert!(next_cursor(&third).is_none());
    }

    /// Items sharing one `created_at` are ordered by id and never skipped or
    /// repeated across pages.
    #[tokio::test]
    async fn board_list_cursor_handles_shared_created_at() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;
        let shared = fixed_now() - TimeDuration::hours(1);
        let mut ids = Vec::new();
        for index in 0..7 {
            let name = format!("same-time-{index}.mp4");
            let asset = insert_asset(&db, dir.path(), &name, MediaKind::Video).await;
            ids.push(
                insert_item(
                    &db,
                    &asset,
                    Some(&format!("Item {index}")),
                    None,
                    Some("Alice"),
                    shared,
                )
                .await,
            );
        }
        ids.sort_by_key(|id| id.to_canonical());
        let expected: Vec<String> = ids.iter().map(|id| id.to_canonical()).collect();

        let (seen, pages) = walk_board(&state, &client, None, 2, 7).await;
        assert_eq!(pages, 4);
        assert_eq!(seen, expected);
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), seen.len(), "aucun item répété");
    }

    /// Invalid cursors are a client error, never a panic or a 500.
    #[tokio::test]
    async fn board_list_rejects_invalid_cursors() {
        use base64::Engine as _;

        let dir = TempDir::new().expect("tempdir");
        let (state, _db, client) = harness(dir.path()).await;
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let invalid = vec![
            "!!".to_owned(),
            "abc".to_owned(),
            b64(b"x:1"),
            b64(b"5:"),
            b64(&[0xff, 0xfe]),
            String::new(),
            "A".repeat(513),
        ];
        for raw in invalid {
            let response = list_result(&state, &client, None, query(None, Some("2"), Some(&raw)))
                .await
                .expect_err("curseur invalide");
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "curseur {raw:?}"
            );
            let body = response_json(response).await;
            assert_eq!(body["error"], "invalid_cursor", "curseur {raw:?}");
        }
    }

    /// Encoding is base64url without padding and decoding survives garbage.
    #[test]
    fn board_cursor_round_trips_and_never_panics() {
        use base64::Engine as _;

        let encoded = encode_cursor(1_700_000_000_123, "item-id");
        assert!(!encoded.contains('='), "{encoded}");
        assert_eq!(
            decode_cursor(&encoded),
            Some((1_700_000_000_123, "item-id".to_owned()))
        );
        assert_eq!(
            decode_cursor(&encode_cursor(-7, "x")),
            Some((-7, "x".to_owned()))
        );

        let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        for raw in [
            String::new(),
            "!!".to_owned(),
            "abc".to_owned(),
            b64(b"x:1"),
            b64(b"5:"),
            b64(b":id"),
            b64(&[0xff, 0xfe]),
            "A".repeat(512),
            "A".repeat(513),
        ] {
            drop(decode_cursor(&raw));
        }
        assert_eq!(decode_cursor("!!"), None);
        assert_eq!(decode_cursor(&b64(b"x:1")), None);
        assert_eq!(decode_cursor(&b64(b"5:")), None);
        assert_eq!(decode_cursor(&b64(b":id")), None);
        assert_eq!(decode_cursor(&b64(&[0xff, 0xfe])), None);
        assert_eq!(decode_cursor(&"A".repeat(512)), None);
        assert_eq!(decode_cursor(&"A".repeat(513)), None);

        // The length cap is exact: a well-formed 512-char cursor decodes, a
        // well-formed 516-char one (the next valid base64 length) is refused.
        let id_512 = "i".repeat(382);
        let at_cap = encode_cursor(5, &id_512);
        assert_eq!(at_cap.len(), 512);
        assert_eq!(decode_cursor(&at_cap), Some((5, id_512)));
        let over_cap = encode_cursor(5, &"i".repeat(385));
        assert_eq!(over_cap.len(), 516);
        assert_eq!(decode_cursor(&over_cap), None);
    }

    /// The text filter and the cursor compose: following `q=clip` pages returns
    /// every matching item exactly once.
    #[tokio::test]
    async fn board_list_q_search_pages_with_cursors() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;
        let t0 = fixed_now() - TimeDuration::hours(1);
        for index in 0_i64..7 {
            let name = format!("search-{index}.mp4");
            let asset = insert_asset(&db, dir.path(), &name, MediaKind::Video).await;
            let title = if index % 2 == 0 {
                format!("Clip {index}")
            } else {
                format!("Autre {index}")
            };
            insert_item(
                &db,
                &asset,
                Some(&title),
                None,
                Some("Alice"),
                t0 + TimeDuration::minutes(index),
            )
            .await;
        }

        let all = list(
            &state,
            &client,
            None,
            query(Some("clip"), Some("200"), None),
        )
        .await;
        assert_eq!(all["total"], 4);
        let expected = item_ids(&all);
        assert_eq!(expected.len(), 4);

        let (seen, pages) = walk_board(&state, &client, Some("clip"), 2, 4).await;
        assert_eq!(pages, 2);
        assert_eq!(seen, expected);
    }

    /// Reading one item returns exactly its list entry; unknown and foreign ids
    /// are a 404.
    #[tokio::test]
    async fn board_get_item_matches_the_list_entry_and_hides_other_guilds() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client, _) = seeded_board(dir.path()).await;
        let listed = list(&state, &client, None, query(None, Some("50"), None)).await;
        for entry in listed["items"].as_array().expect("items") {
            let id = entry["id"].as_str().expect("id");
            let got = get_item_result(&state, &client, None, id)
                .await
                .expect("item du board");
            assert_eq!(got["item"], *entry, "même objet que dans la liste");
        }

        let unknown = MediaBoardItemId::new_v4().to_canonical();
        let response = get_item_result(&state, &client, None, &unknown)
            .await
            .expect_err("item inconnu");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = response_json(response).await;
        assert_eq!(body["error"], "item_not_found");

        let other_guild = GuildId::parse("223456789012345678").expect("guilde");
        let foreign_asset = insert_asset(&db, dir.path(), "foreign.mp4", MediaKind::Video).await;
        let foreign_id = insert_item_in_guild(
            &db,
            &other_guild,
            &foreign_asset,
            Some("Autre guilde"),
            None,
            None,
            fixed_now(),
        )
        .await;
        let response = get_item_result(&state, &client, None, &foreign_id.to_canonical())
            .await
            .expect_err("item d'une autre guilde");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = response_json(response).await;
        assert_eq!(body["error"], "item_not_found");
    }

    /// B-03 (chef review) : `lower()` de SQLite ne replie que l'ASCII. Le
    /// legacy comparait `to_lowercase().contains()` (Unicode) : une majuscule
    /// accentuée stockée doit donc être repliée quand le needle est accentué.
    #[tokio::test]
    async fn board_list_folds_accented_case_in_sql_filter() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;
        let a = insert_asset(&db, dir.path(), "acc-a.mp4", MediaKind::Video).await;
        let b = insert_asset(&db, dir.path(), "acc-b.mp4", MediaKind::Video).await;
        let c = insert_asset(&db, dir.path(), "acc-c.mp4", MediaKind::Video).await;
        let t0 = fixed_now() - TimeDuration::minutes(3);
        insert_item(
            &db,
            &a,
            Some("ÉLODIE"),
            Some("100% CAFÉ"),
            Some("Alpha"),
            t0,
        )
        .await;
        insert_item(
            &db,
            &b,
            Some("élodie"),
            Some("autre message"),
            Some("Beta"),
            t0 + TimeDuration::minutes(1),
        )
        .await;
        insert_item(
            &db,
            &c,
            Some("CAFÉ 100%"),
            Some("gamma"),
            Some("Gamma"),
            t0 + TimeDuration::minutes(2),
        )
        .await;

        // Needle accentué : la majuscule accentuée stockée doit être repliée.
        let body = list(&state, &client, None, query(Some("élodie"), None, None)).await;
        assert_eq!(body["total"], 2, "élodie doit trouver ÉLODIE et élodie");
        assert_eq!(
            titles(&body),
            vec!["élodie".to_owned(), "ÉLODIE".to_owned()],
            "le titre ÉLODIE doit correspondre à élodie"
        );

        // Le needle est lowercasé côté Rust avant le SQL : la même recherche
        // écrite en majuscules accentuées doit donner exactement le même lot.
        let body = list(&state, &client, None, query(Some("ÉLODIE"), None, None)).await;
        assert_eq!(
            titles(&body),
            vec!["élodie".to_owned(), "ÉLODIE".to_owned()],
            "ÉLODIE doit être replié en élodie côté Rust"
        );

        // CAFÉ dans un message et dans un titre, avec un needle accentué.
        let body = list(&state, &client, None, query(Some("café"), None, None)).await;
        assert_eq!(body["total"], 2, "message CAFÉ et titre CAFÉ 100%");
        assert_eq!(
            titles(&body),
            vec!["CAFÉ 100%".to_owned(), "ÉLODIE".to_owned()]
        );

        // Parité ASCII conservée : 'elodie'/'cafe' ne doivent PAS trouver les
        // formes accentuées (le legacy to_lowercase().contains() non plus).
        for needle in ["elodie", "cafe"] {
            let body = list(&state, &client, None, query(Some(needle), None, None)).await;
            assert_eq!(body["total"], 0, "{needle} (ASCII) ne doit pas replier É");
            assert!(titles(&body).is_empty(), "{needle} (ASCII)");
        }

        // `%` et `_` restent littéraux dans le chemin replié (pas de LIKE).
        let body = list(&state, &client, None, query(Some("café 100%"), None, None)).await;
        assert_eq!(titles(&body), vec!["CAFÉ 100%".to_owned()], "% littéral");
        let body = list(&state, &client, None, query(Some("café _00%"), None, None)).await;
        assert!(titles(&body).is_empty(), "_ littéral dans le chemin replié");
    }

    /// Le filtre replié doit garder la pagination par curseur (limit/nextCursor)
    /// et le total de la première page seulement.
    #[tokio::test]
    async fn board_list_unicode_filter_keeps_cursor_pagination() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;
        for (index, title) in ["ÉLODIE", "élodie", "CAFÉ"].iter().enumerate() {
            let asset = insert_asset(
                &db,
                dir.path(),
                &format!("page-{index}.mp4"),
                MediaKind::Video,
            )
            .await;
            insert_item(
                &db,
                &asset,
                Some(title),
                None,
                Some("ÉCRIVAIN"),
                fixed_now() - TimeDuration::minutes(3 - i64::try_from(index).expect("index i64")),
            )
            .await;
        }

        let first = list(
            &state,
            &client,
            None,
            query(Some("écrivain"), Some("1"), None),
        )
        .await;
        assert_eq!(first["total"], 3, "total du filtre replié");
        assert_eq!(first["limit"], 1);
        assert_eq!(titles(&first), vec!["CAFÉ".to_owned()]);

        let second = list(
            &state,
            &client,
            None,
            query(Some("écrivain"), Some("1"), next_cursor(&first).as_deref()),
        )
        .await;
        assert!(
            second["total"].is_null(),
            "pas de total après la première page"
        );
        assert_eq!(titles(&second), vec!["élodie".to_owned()]);

        let third = list(
            &state,
            &client,
            None,
            query(Some("écrivain"), Some("1"), next_cursor(&second).as_deref()),
        )
        .await;
        assert!(third["total"].is_null());
        assert_eq!(titles(&third), vec!["ÉLODIE".to_owned()]);
        assert!(next_cursor(&third).is_none());
    }

    /// Enrichissements batch (auteur membre, favori, artwork, miniature) =
    /// mêmes champs que l'ancien chemin N+1, pour chaque item de la page.
    #[tokio::test]
    async fn board_list_keeps_author_favorite_artwork_and_thumbnail_fields() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client, ids) = seeded_board(dir.path()).await;
        let author = member(Some("4242"));
        let member_id = author.id;
        db.guild_members().create(&author).await.expect("membre");
        db.media_board()
            .set_creator_member(ids[0], member_id)
            .await
            .expect("auteur");
        db.media_board()
            .set_favorite(member_id, ids[0], true, fixed_now())
            .await
            .expect("favori");

        let cover = insert_asset(&db, dir.path(), "cover.png", MediaKind::Image).await;
        db.media_assets()
            .set_cover(
                /* vidéo alpha = ids[0] */
                {
                    let body = list(&state, &client, None, query(None, None, None)).await;
                    let asset = body["items"][2]["media"]["id"].as_str().expect("media id");
                    MediaAssetId::parse(asset).expect("asset id")
                },
                Some(cover.id),
            )
            .await
            .expect("pochette");
        // L'artwork doit être prêt ; la pochette non prête doit être ignorée.
        db.media_assets()
            .update_status(cover.id, MediaStatus::Ready, None)
            .await
            .expect("cover ready");

        let body = list(
            &state,
            &client,
            Some(author.clone()),
            query(None, None, None),
        )
        .await;
        let alpha = &body["items"][2];
        assert_eq!(alpha["createdByName"], "Alice");
        assert_eq!(alpha["createdByMemberId"], json!(member_id.to_canonical()));
        assert_eq!(
            alpha["createdByAuthorId"],
            json!(format!("member:{}", member_id.to_canonical()))
        );
        assert_eq!(alpha["canEdit"], json!(true));
        assert_eq!(alpha["favorite"], json!(true));
        assert!(alpha["thumbnail"].is_object(), "{alpha}");
        assert_eq!(alpha["thumbnail"]["width"], json!(cover.width));
        assert_eq!(body["items"][1]["favorite"], json!(false));
        assert!(body["items"][1]["thumbnail"].is_null());

        // The card-size copy of what the card shows: the thumbnail of this
        // video, on the `/card` route with the thumbnail's own signature.
        let thumbnail_url = alpha["thumbnail"]["url"].as_str().expect("url miniature");
        let (thumbnail_path, signed_query) = thumbnail_url.split_once('?').expect("URL signée");
        assert_eq!(
            alpha["card"]["url"],
            json!(format!("{thumbnail_path}/card?{signed_query}")),
            "{alpha}"
        );
        assert!(thumbnail_path.ends_with(&cover.id.to_canonical()));
        assert_eq!(alpha["card"]["version"], alpha["thumbnail"]["version"]);
        assert_eq!(alpha["card"]["version"], json!(cover.size_bytes));
        // A video without a picture has no card picture either: the overlay
        // keeps its own fallback.
        assert!(body["items"][1]["card"].is_null(), "{}", body["items"][1]);
    }

    /// An image is its own card picture; an audio has one only with a picture.
    #[tokio::test]
    async fn board_list_gives_the_card_picture_of_an_image_and_of_an_audio_artwork() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;
        let image = insert_asset(&db, dir.path(), "photo.png", MediaKind::Image).await;
        let audio = insert_asset(&db, dir.path(), "son.mp3", MediaKind::Audio).await;
        let bare_audio = insert_asset(&db, dir.path(), "nu.mp3", MediaKind::Audio).await;
        let artwork = insert_asset(&db, dir.path(), "pochette.png", MediaKind::Image).await;
        for asset in [&image, &audio, &bare_audio, &artwork] {
            db.media_assets()
                .update_status(asset.id, MediaStatus::Ready, None)
                .await
                .expect("asset prêt");
        }
        insert_item(&db, &image, Some("image"), None, None, fixed_now()).await;
        let with_artwork = insert_item(
            &db,
            &audio,
            Some("audio"),
            None,
            None,
            fixed_now() - TimeDuration::minutes(1),
        )
        .await;
        insert_item(
            &db,
            &bare_audio,
            Some("audio nu"),
            None,
            None,
            fixed_now() - TimeDuration::minutes(2),
        )
        .await;
        db.media_board()
            .set_artwork(with_artwork, Some(artwork.id))
            .await
            .expect("pochette");

        let body = list(&state, &client, None, query(None, None, None)).await;
        assert_eq!(
            titles(&body),
            vec![
                "image".to_owned(),
                "audio".to_owned(),
                "audio nu".to_owned()
            ]
        );
        let card_path = |index: usize| {
            body["items"][index]["card"]["url"]
                .as_str()
                .map(|url| url.split('?').next().unwrap_or_default().to_owned())
        };
        let expected = |asset: &MediaAsset| {
            Some(format!(
                "http://127.0.0.1:8099/overlay/media-board/media/{}/card",
                asset.id.to_canonical()
            ))
        };
        // The image itself, not a cover.
        assert_eq!(card_path(0), expected(&image), "{}", body["items"][0]);
        assert_eq!(body["items"][0]["card"]["version"], json!(image.size_bytes));
        // The audio's picture, never the audio file.
        assert_eq!(card_path(1), expected(&artwork), "{}", body["items"][1]);
        assert!(body["items"][2]["card"].is_null(), "{}", body["items"][2]);
        // Signed like the media URL of the same asset: same query string.
        let image_media = body["items"][0]["mediaUrl"].as_str().expect("mediaUrl");
        let image_card = body["items"][0]["card"]["url"].as_str().expect("card url");
        assert_eq!(image_card.split('?').nth(1), image_media.split('?').nth(1));
    }

    /// The exact object of every kind of media, field by field: the overlay,
    /// the extension, the Android app and the admin console all read it.
    #[tokio::test]
    async fn board_list_keeps_the_exact_json_of_every_kind_of_media() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;
        let picture = insert_asset(&db, dir.path(), "picture.png", MediaKind::Image).await;
        let mut expected = Vec::new();
        for (index, kind) in [
            MediaKind::Video,
            MediaKind::Audio,
            MediaKind::Image,
            MediaKind::Live,
        ]
        .into_iter()
        .enumerate()
        {
            let asset = insert_asset(&db, dir.path(), &format!("media-{index}"), kind).await;
            sqlx::query(
                "UPDATE media_assets SET width = 640, height = 360, is_vertical = 1, \
                 cover_asset_id = ?, live_status = 'ONLINE' WHERE id = ?",
            )
            .bind(picture.id.to_canonical())
            .bind(asset.id.to_canonical())
            .execute(db.pool())
            .await
            .expect("dimensions");
            let item = insert_item(
                &db,
                &asset,
                Some("Titre \"é\""),
                None,
                Some("Alice"),
                fixed_now() - TimeDuration::minutes(i64::try_from(index).expect("index")),
            )
            .await;
            db.media_board()
                .set_artwork(item, Some(picture.id))
                .await
                .expect("illustration");
            sqlx::query(
                "UPDATE media_board_items SET artwork_on_overlay = 1, display_duration_sec = 7, \
                 display_scale_percent = 150, start_offset_cs = ? WHERE id = ?",
            )
            .bind([125_i64, 200][index % 2])
            .bind(item.to_canonical())
            .execute(db.pool())
            .await
            .expect("réglages");

            let expires_at =
                crate::media_url::board_url_expiry(fixed_now().unix_timestamp().unsigned_abs());
            let url = |id: MediaAssetId, suffix: &str| {
                let (id, client_id) = (id.to_canonical(), client.id.to_canonical());
                let signature = crate::media_url::sign_board(
                    b"secret-de-test-overlay",
                    &id,
                    &client_id,
                    expires_at,
                )
                .expect("signature");
                format!("http://127.0.0.1:8099/overlay/media-board/media/{id}{suffix}?clientId={client_id}&exp={expires_at}&sig={signature}")
            };
            let created_at = [
                "2026-11-10T12:00:00.000Z",
                "2026-11-10T11:59:00.000Z",
                "2026-11-10T11:58:00.000Z",
                "2026-11-10T11:57:00.000Z",
            ][index];
            let is_live = kind == MediaKind::Live;
            let card = match kind {
                MediaKind::Video | MediaKind::Audio => Some(picture.id),
                MediaKind::Image => Some(asset.id),
                MediaKind::Live => None,
            };
            expected.push(json!({
                "id": item.to_canonical(),
                "guildId": guild().as_str(),
                "mediaAssetId": asset.id.to_canonical(),
                "title": "Titre \"é\"",
                "message": null,
                "createdByName": "Alice",
                "createdByMemberId": null,
                "createdByAuthorId": "name:Alice",
                "createdAt": created_at,
                "displayDurationSec": 7,
                "displayScalePercent": 150,
                "startOffsetSec": if index % 2 == 0 { json!(1.25) } else { json!(2) },
                "media": {
                    "id": asset.id.to_canonical(),
                    "kind": kind.as_wire_str(),
                    "mime": "video/mp4",
                    "durationSec": 30,
                    "width": 640,
                    "height": 360,
                    "isVertical": true,
                    "sizeBytes": 5,
                    "sourceUrl": format!("https://example.test/media-{index}"),
                    "edited": false,
                },
                "mediaUrl": (!is_live).then(|| url(asset.id, "")),
                "mediaUrlExpiresAt": expires_at * 1000,
                "processing": false,
                "failed": false,
                "canEdit": false,
                "artwork": {"url": url(picture.id, ""), "width": null, "height": null},
                "thumbnail": (kind == MediaKind::Video).then(|| json!({
                    "url": url(picture.id, ""), "width": null, "height": null, "version": 5,
                })),
                "card": card.map(|id| json!({"url": url(id, "/card"), "version": 5})),
                "artworkOnOverlay": true,
                "favorite": false,
                "liveStatus": is_live.then_some("online"),
            }));
        }

        let body = list(&state, &client, None, query(None, None, None)).await;
        assert_eq!(
            body,
            json!({"items": expected, "nextCursor": null, "total": 4, "limit": 50})
        );
    }

    /// A picture still in progress, or that failed, is never announced: the
    /// overlay would load a file that does not exist.
    #[tokio::test]
    async fn board_list_announces_no_picture_that_is_not_ready() {
        for status in [MediaStatus::Processing, MediaStatus::Failed] {
            let dir = TempDir::new().expect("tempdir");
            let (state, db, client) = harness(dir.path()).await;
            let picture = insert_asset(&db, dir.path(), "picture.png", MediaKind::Image).await;
            for (index, kind) in [MediaKind::Video, MediaKind::Audio, MediaKind::Image]
                .into_iter()
                .enumerate()
            {
                let asset = insert_asset(&db, dir.path(), &format!("media-{index}"), kind).await;
                db.media_assets()
                    .set_cover(asset.id, Some(picture.id))
                    .await
                    .expect("couverture");
                let item = insert_item(&db, &asset, None, None, None, fixed_now()).await;
                db.media_board()
                    .set_artwork(item, Some(picture.id))
                    .await
                    .expect("illustration");
                if kind == MediaKind::Image {
                    db.media_assets()
                        .update_status(asset.id, status, None)
                        .await
                        .expect("statut");
                }
            }
            db.media_assets()
                .update_status(picture.id, status, None)
                .await
                .expect("statut");

            let body = list(&state, &client, None, query(None, None, None)).await;
            let items = body["items"].as_array().expect("items");
            assert_eq!(items.len(), 3);
            for item in items {
                for field in ["artwork", "thumbnail", "card"] {
                    assert_eq!(
                        item.get(field),
                        Some(&json!(null)),
                        "{status:?} {field}: {item}"
                    );
                }
            }
        }
    }

    /// What a media does not have is sent as `null`, never left out.
    #[tokio::test]
    async fn board_list_sends_null_for_everything_a_media_lacks() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;
        let first = insert_asset(&db, dir.path(), "first.mp3", MediaKind::Audio).await;
        insert_item(&db, &first, None, None, None, fixed_now()).await;
        let bare = insert_asset(&db, dir.path(), "bare.mp3", MediaKind::Audio).await;
        sqlx::query("UPDATE media_assets SET duration_sec = NULL, duration_cs = NULL WHERE id = ?")
            .bind(bare.id.to_canonical())
            .execute(db.pool())
            .await
            .expect("durée");
        let earlier = fixed_now() - TimeDuration::minutes(1);
        let item = insert_item(&db, &bare, None, None, None, earlier).await;

        let cursor = next_cursor(&list(&state, &client, None, query(None, Some("1"), None)).await);
        let body = list(
            &state,
            &client,
            None,
            query(None, Some("1"), cursor.as_deref()),
        )
        .await;
        let entry = &body["items"][0];
        assert_eq!(
            body,
            json!({
                "items": [{
                    "id": item.to_canonical(),
                    "guildId": guild().as_str(),
                    "mediaAssetId": bare.id.to_canonical(),
                    "title": null,
                    "message": null,
                    "createdByName": null,
                    "createdByMemberId": null,
                    "createdByAuthorId": null,
                    "createdAt": "2026-11-10T11:59:00.000Z",
                    "displayDurationSec": null,
                    "displayScalePercent": null,
                    "startOffsetSec": null,
                    "media": {
                        "id": bare.id.to_canonical(),
                        "kind": "audio",
                        "mime": "video/mp4",
                        "durationSec": null,
                        "width": null,
                        "height": null,
                        "isVertical": false,
                        "sizeBytes": 5,
                        "sourceUrl": "https://example.test/bare.mp3",
                        "edited": false,
                    },
                    // Signed values: their content is checked above.
                    "mediaUrl": entry["mediaUrl"].as_str().expect("mediaUrl"),
                    "mediaUrlExpiresAt": entry["mediaUrlExpiresAt"].as_u64().expect("expiration"),
                    "processing": false,
                    "failed": false,
                    "canEdit": false,
                    "artwork": null,
                    "thumbnail": null,
                    "card": null,
                    "artworkOnOverlay": false,
                    "favorite": false,
                    "liveStatus": null,
                }],
                "nextCursor": null,
                // Only the first page counts.
                "total": null,
                "limit": 1,
            })
        );
    }

    /// Applique une matrice de droits connue au serveur de test.
    fn grant_rights(state: &AppState, cells: &[(Action, RightsRole, bool)]) {
        let mut table = RightsTable::new();
        for (action, role, allowed) in cells {
            table.set_override(Surface::Overlay, *action, *role, *allowed);
        }
        state.rights.replace(table);
    }

    /// Le propriétaire d'un média le modifie même quand « Modifier tous les
    /// médias » est refusé : « modifier ses propres médias » le couvre.
    #[tokio::test]
    async fn the_creator_can_edit_its_own_media() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client, ids) = seeded_board(dir.path()).await;
        let alice = member(Some("4242"));
        db.media_board()
            .set_creator_member(ids[0], alice.id)
            .await
            .expect("auteur");
        grant_rights(&state, &[(Action::EditAnyMedia, RightsRole::Member, false)]);

        let body = list(
            &state,
            &client,
            Some(alice.clone()),
            query(None, None, None),
        )
        .await;
        let alpha = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .find(|item| item["title"] == json!("100% Alpha"))
            .expect("alpha");
        assert_eq!(alpha["canEdit"], json!(true), "{alpha}");

        let actor = ActorInfo::from_auth(&state, &auth(&client, Some(alice)));
        let payload = update_item_payload(
            &state,
            &actor,
            &ids[0].to_canonical(),
            json!({ "title": "Mon média" }),
        )
        .await
        .expect("le propriétaire modifie son média");
        assert_eq!(payload["item"]["title"], json!("Mon média"), "{payload}");
    }

    /// Un média sans auteur n'appartient à personne : « modifier ses propres
    /// médias » ne doit pas l'ouvrir à tous les membres.
    #[tokio::test]
    async fn a_media_without_a_creator_is_not_editable_under_own_media() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client, ids) = seeded_board(dir.path()).await;
        let alice = member(Some("4242"));
        grant_rights(&state, &[(Action::EditAnyMedia, RightsRole::Member, false)]);

        let body = list(
            &state,
            &client,
            Some(alice.clone()),
            query(None, None, None),
        )
        .await;
        let alpha = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .find(|item| item["title"] == json!("100% Alpha"))
            .expect("alpha");
        assert_eq!(alpha["canEdit"], json!(false), "{alpha}");

        let actor = ActorInfo::from_auth(&state, &auth(&client, Some(alice)));
        let refused = update_item_payload(
            &state,
            &actor,
            &ids[0].to_canonical(),
            json!({ "title": "Tentative" }),
        )
        .await
        .expect_err("PATCH refusé");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let refused = delete_item_payload(&state, &actor, &ids[0].to_canonical())
            .await
            .expect_err("DELETE refusé");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(
            db.media_board()
                .get(ids[0])
                .await
                .expect("lecture du média")
                .is_some(),
            "le média est conservé"
        );
    }

    /// Le média d'un autre membre reste protégé sans « modifier tous les
    /// médias », même quand on peut modifier les siens.
    #[tokio::test]
    async fn another_members_media_is_not_editable_under_own_media() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client, ids) = seeded_board(dir.path()).await;
        let alice = member(Some("4242"));
        let bob = member(Some("4343"));
        db.media_board()
            .set_creator_member(ids[1], bob.id)
            .await
            .expect("auteur");
        grant_rights(&state, &[(Action::EditAnyMedia, RightsRole::Member, false)]);

        let actor = ActorInfo::from_auth(&state, &auth(&client, Some(alice.clone())));
        let refused = update_item_payload(
            &state,
            &actor,
            &ids[1].to_canonical(),
            json!({ "title": "Tentative" }),
        )
        .await
        .expect_err("PATCH refusé");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let refused = delete_item_payload(&state, &actor, &ids[1].to_canonical())
            .await
            .expect_err("DELETE refusé");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);

        let body = list(&state, &client, Some(alice), query(None, None, None)).await;
        let beta = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .find(|item| item["title"] == json!("Beta"))
            .expect("beta");
        assert_eq!(beta["canEdit"], json!(false), "{beta}");
    }

    /// « Modifier tous les médias » accordé aux membres couvre le média d'un
    /// autre membre, y compris la suppression.
    #[tokio::test]
    async fn edit_any_media_allows_moderating_someone_elses_media() {
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client, ids) = seeded_board(dir.path()).await;
        let alice = member(Some("4242"));
        let bob = member(Some("4343"));
        db.media_board()
            .set_creator_member(ids[1], bob.id)
            .await
            .expect("auteur");
        grant_rights(&state, &[(Action::EditAnyMedia, RightsRole::Member, true)]);

        let actor = ActorInfo::from_auth(&state, &auth(&client, Some(alice)));
        let payload = delete_item_payload(&state, &actor, &ids[1].to_canonical())
            .await
            .expect("modération autorisée");
        assert_eq!(payload["deleted"], json!(true), "{payload}");
        assert!(db
            .media_board()
            .get(ids[1])
            .await
            .expect("lecture")
            .is_none());
    }

    /// Un overlay sans membre rattaché n'a pas de médias « à lui » : sans
    /// « modifier tous les médias », il ne peut modifier aucun média.
    #[tokio::test]
    async fn an_overlay_without_a_member_cannot_edit_under_own_media() {
        let dir = TempDir::new().expect("tempdir");
        let (state, _db, client, ids) = seeded_board(dir.path()).await;
        grant_rights(&state, &[(Action::EditAnyMedia, RightsRole::Member, false)]);

        let body = list(&state, &client, None, query(None, None, None)).await;
        let alpha = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .find(|item| item["title"] == json!("100% Alpha"))
            .expect("alpha");
        assert_eq!(alpha["canEdit"], json!(false), "{alpha}");

        let actor = ActorInfo::from_auth(&state, &auth(&client, None));
        let refused = delete_item_payload(&state, &actor, &ids[0].to_canonical())
            .await
            .expect_err("DELETE refusé");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    }

    /// Insert 200 assets/items en une seule écriture groupée : le montage ne
    /// doit pas dominer les mesures de perf ou de nombre de requêtes.
    async fn seed_200(db: &lc_db::Db, _media_dir: &std::path::Path) {
        const ITEMS: usize = 200;
        let mut assets = String::from("INSERT INTO media_assets (id, source_hash, source_url, source_title, kind, mime, duration_sec, width, height, is_vertical, storage_path, size_bytes, status, error, last_accessed_at, expires_at, created_at) VALUES ");
        let mut items = String::from("INSERT INTO media_board_items (id, guild_id, media_asset_id, title, message, created_by_discord_user_id, created_by_name, created_at, created_by_member_id, artwork_asset_id, artwork_on_overlay, display_duration_sec, display_scale_percent) VALUES ");
        let now_ms = lc_domain::time::datetime_to_ms(fixed_now());
        for index in 0..ITEMS {
            if index > 0 {
                assets.push_str(", ");
                items.push_str(", ");
            }
            let asset_id = MediaAssetId::new_v4().to_canonical();
            assets.push_str(&format!(
                "('{asset_id}', 'hash-{index}', 'https://example.test/media-{index}', 'Source {index}', 'VIDEO', 'video/mp4', 30, 64, 64, 0, 'media-{index}', 5, 'READY', NULL, {now_ms}, {now_ms}, {now_ms})"
            ));
            items.push_str(&format!(
                "('{}', '{}', '{asset_id}', 'Item {index}', 'message {index}', NULL, 'Auteur', {}, NULL, NULL, 0, NULL, NULL)",
                MediaBoardItemId::new_v4().to_canonical(),
                guild().as_str(),
                now_ms - i64::try_from(index).expect("index i64"),
            ));
        }
        let mut connection = db.pool().acquire().await.expect("connexion");
        sqlx::query(&assets)
            .execute(&mut *connection)
            .await
            .expect("insertion assets");
        sqlx::query(&items)
            .execute(&mut *connection)
            .await
            .expect("insertion items");
    }

    /// B-03 : une page de 200 items ne doit déclencher aucune recherche
    /// d'asset par item (le N+1 du code legacy : ~2 `get(asset_id)`/item).
    #[tokio::test]
    async fn board_list_page_of_200_uses_a_constant_number_of_queries() {
        const ITEMS: usize = 200;

        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;
        seed_200(&db, dir.path()).await;
        // La sonde ne voit que la connexion de cette base : le SQL des tests
        // voisins ne compte pas, la borne peut donc être exacte.
        let probe = SqlProbe::attach(&db).await;

        probe.reset();
        let small = list(&state, &client, None, query(None, Some("2"), None)).await;
        let (small_lookups, small_statements) = (probe.asset_lookups(), probe.statements());

        probe.reset();
        let big = list(&state, &client, None, query(None, Some("200"), None)).await;
        let (big_lookups, big_statements) = (probe.asset_lookups(), probe.statements());
        eprintln!(
            "board SQL: 2 items = {small_statements} statements ({small_lookups} asset lookups), 200 items = {big_statements} statements ({big_lookups} asset lookups)"
        );
        assert!(
            small_statements > 0 && big_statements > 0,
            "la sonde SQL n'a rien compté (instrumentation cassée)"
        );
        assert_eq!(small["total"], ITEMS);
        assert_eq!(small["items"].as_array().expect("items").len(), 2);
        assert_eq!(big["total"], ITEMS);
        assert_eq!(big["items"].as_array().expect("items").len(), ITEMS);
        assert_eq!(
            (small_lookups, big_lookups),
            (0, 0),
            "per-item asset lookups on the board page (legacy N+1 ~2 par item)"
        );
        assert_eq!(
            big_statements, small_statements,
            "board page200 issued {big_statements} SQL statements, page2 {small_statements} : le nombre de requêtes dépend de la taille de la page"
        );
    }

    /// Posé par le test de budget quand il se relance lui-même dans un
    /// processus à part (voir `board_list_page_of_200_stays_under_250ms_p95`).
    const BOARD_P95_ISOLATED_ENV: &str = "LC_BOARD_P95_ISOLATED";
    const BOARD_P95_TEST: &str =
        "http::overlay::media_board::tests::board_list_page_of_200_stays_under_250ms_p95";
    const BOARD_P95_REPORT: &str = "board page200 p95 =";

    /// Budget B-03 : p95 ≤ 250 ms sur une page de 200 items. Le test échoue
    /// dès que le budget est dépassé (assert explicite, pas un simple log).
    ///
    /// La mesure tourne dans un processus à part. `cargo test` lance tous les
    /// tests dans un seul processus, où des dizaines de bases SQLite en mémoire
    /// se disputent les verrous globaux de SQLite : la même page y prend
    /// ~1 s au lieu de ~50 ms, alors que le calcul pur n'est pas ralenti
    /// (mesuré : SQL ×50, CPU ×1). Le serveur réel n'a qu'une base par
    /// processus ; c'est ce cas que le budget protège.
    #[tokio::test]
    async fn board_list_page_of_200_stays_under_250ms_p95() {
        if std::env::var_os(BOARD_P95_ISOLATED_ENV).is_none() {
            let exe = std::env::current_exe().expect("binaire de test");
            let output = std::process::Command::new(exe)
                .args(["--exact", BOARD_P95_TEST, "--nocapture", "--test-threads=1"])
                .env(BOARD_P95_ISOLATED_ENV, "1")
                .output()
                .expect("lancement de la mesure isolée");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            eprintln!("{stderr}");
            assert!(
                output.status.success(),
                "mesure isolée en échec ({}):
{stdout}
{stderr}",
                output.status
            );
            // Un filtre qui ne trouve plus le test sortirait 0 sans rien mesurer.
            assert!(
                stderr.contains(BOARD_P95_REPORT),
                "la mesure isolée n'a pas tourné:
{stdout}
{stderr}"
            );
            return;
        }

        const ITEMS: usize = 200;
        const RUNS: usize = 20;
        const BUDGET_MS: u128 = 250;
        let dir = TempDir::new().expect("tempdir");
        let (state, db, client) = harness(dir.path()).await;

        seed_200(&db, dir.path()).await;

        // Échauffement : la première requête paie la préparation du plan.
        drop(list(&state, &client, None, query(None, Some("200"), None)).await);

        let mut samples = Vec::with_capacity(RUNS);
        for _ in 0..RUNS {
            let started = std::time::Instant::now();
            let body = list(&state, &client, None, query(None, Some("200"), None)).await;
            samples.push(started.elapsed().as_millis());
            assert_eq!(body["total"], ITEMS);
            assert_eq!(body["items"].as_array().expect("items").len(), ITEMS);
        }
        samples.sort_unstable();
        // nearest-rank, même convention que `xtask/src/loadtest.rs:percentile`.
        let rank = (samples.len() * 95).div_ceil(100);
        let p95 = samples[rank - 1];
        eprintln!("{BOARD_P95_REPORT} {p95} ms (samples: {samples:?})");
        assert!(
            p95 <= BUDGET_MS,
            "board p95 {p95} ms > {BUDGET_MS} ms (samples: {samples:?})"
        );
    }

    #[test]
    fn page_limits_are_normalized_like_legacy() {
        assert_eq!(normalize_limit(None), 50);
        assert_eq!(normalize_limit(Some("0")), 1);
        assert_eq!(normalize_limit(Some("999")), 200);
        assert_eq!(normalize_limit(Some("abc")), 50);
    }
}
