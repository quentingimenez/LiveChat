//! Personal soundboard of the calling member.
//!
//! Each member has one soundboard: every media of their guild's board that has
//! a sound (an audio, a video with an audio track), sorted into categories,
//! each with a volume and an optional global shortcut. A sound the member never
//! set has the defaults and comes after the others, in the board's order, and a
//! media added to the board shows up by itself. The overlay plays them locally
//! (microphone and headset), never through the guild queue, so no new right
//! exists: whoever may view the board (`viewBoard`) has a soundboard. What the
//! member set is stored here so it follows them on every device, like
//! favorites.
//!
//! | Method | Route | Body | Answer |
//! |---|---|---|---|
//! | `GET` | `/overlay/soundboard` | — | `{guildId, categories, entries, limits}` |
//! | `PUT` | `/overlay/soundboard/entries/{itemId}` | `{categoryId?, volume?, accelerator?}` | `{entry}` |
//! | `POST` | `/overlay/soundboard/categories` | `{name, randomAccelerator?}` | `201 {category}` |
//! | `PATCH` | `/overlay/soundboard/categories/{categoryId}` | `{name?, randomAccelerator?}` | `{category}` |
//! | `DELETE` | `/overlay/soundboard/categories/{categoryId}` | — | `{categoryId, deleted: true}` |
//! | `PUT` | `/overlay/soundboard/order` | `{categories: [id], entries: [itemId]}` | `{updated: true}` |
//!
//! `PUT …/entries/{itemId}` writes the whole settings of a sound: a missing
//! field takes its default (no category, volume 100 %, no shortcut). A sound
//! stays where it is listed, the ones before it too; only `PUT …/order` moves
//! it. The order lists must name exactly the member's categories and the sounds
//! listed by `GET`, each once. In `PATCH`, a missing field is kept and
//! `randomAccelerator: null` clears the shortcut. A sound never leaves the
//! soundboard (to put it back in no category, write it with no `categoryId`);
//! only its board item's removal takes it.
//!
//! Each listed sound carries a summary of its board item, with a media URL
//! signed for the calling device exactly like the board list
//! (`mediaUrl`, `mediaUrlExpiresAt`), and `audioUrl`: the same signed URL on
//! `GET /overlay/media-board/media/{assetId}/audio` (same `exp` and `sig`),
//! which streams the sound alone — the MP3 of an audio as it is, the AAC track
//! of a video as ADTS, without its picture (see [`super::media_audio`]). The
//! overlay plays a sound from `audioUrl` when its shortcut is pressed. A media
//! is offered once its file is ready and has a sound (`media_assets.has_audio`):
//! a picture, a silent video and a live are not.
//!
//! Errors, in the order they are checked: `401 unauthorized`,
//! `403 read_only_session` (writes of a guest session, before anything else),
//! `403 member_required` (device without member, or guest reading),
//! `403 forbidden` (`viewBoard` refused), `404 item_not_found`,
//! `404 category_not_found`, `400 invalid_payload`, `422 not_audible` (the
//! item has no sound: a picture, a silent video, a live), `409 accelerator_taken`,
//! `409 category_name_taken`, `409 order_mismatch`,
//! `409 soundboard_categories_full` (50 categories).
//!
//! Every accepted write sends `soundboard.changed` to the member's active
//! devices, and to no one else; a category delete that removed nothing sends
//! nothing. A media that joins or leaves the board changes every soundboard of
//! the guild with no `soundboard.changed`: `board.changed` is the cue.

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use lc_db::{CategoryEdit, Db, EntrySettings, SoundboardEntryView, SoundboardRefusal};
use lc_domain::soundboard::{
    normalize_accelerator, normalize_category_name, SOUNDBOARD_MAX_CATEGORIES,
    SOUNDBOARD_VOLUME_DEFAULT, SOUNDBOARD_VOLUME_MAX,
};
use lc_domain::{
    GuildId, GuildMemberId, GuildRole, MediaBoardItemId, MediaStatus, SoundboardCategory,
    SoundboardCategoryId, SoundboardEntry,
};
use lc_protocol::{ServerMessage, SoundboardChangedPayload};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};

use crate::app::AppState;

use super::auth::AuthedOverlayClient;
use super::media_board::{ensure_board_visible_for, ensure_writable};
use super::{db, db_failure, error, internal_error, json_response, now};

/// Body of `PUT /overlay/soundboard/entries/{itemId}`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryBody {
    #[serde(default)]
    category_id: Option<String>,
    #[serde(default)]
    volume: Option<i64>,
    #[serde(default)]
    accelerator: Option<String>,
}

/// Body of `POST /overlay/soundboard/categories`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewCategoryBody {
    name: String,
    #[serde(default)]
    random_accelerator: Option<String>,
}

/// Body of `PATCH /overlay/soundboard/categories/{categoryId}`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryPatchBody {
    #[serde(default)]
    name: Option<String>,
    /// Absent keeps the shortcut, `null` clears it.
    #[serde(default, deserialize_with = "double_option")]
    random_accelerator: Option<Option<String>>,
}

/// Body of `PUT /overlay/soundboard/order`.
#[derive(Debug, Deserialize)]
pub struct OrderBody {
    categories: Vec<String>,
    entries: Vec<String>,
}

/// Tells an absent field (`None`) from a `null` one (`Some(None)`).
fn double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

/// Handler `GET /overlay/soundboard`.
pub async fn get_soundboard(State(state): State<AppState>, auth: AuthedOverlayClient) -> Response {
    let (db, member_id) = match reader(&state, &auth).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let secret = state.config.media_url_secret.expose_secret();
    if secret.is_empty() {
        tracing::warn!("MEDIA_URL_SECRET absent : URLs de la soundboard non signables");
        return internal_error();
    }
    let categories = match db.soundboard().categories(member_id).await {
        Ok(categories) => categories,
        Err(db_error) => return db_failure("overlay_soundboard.categories", &db_error),
    };
    let views = match db.soundboard().entries(member_id).await {
        Ok(views) => views,
        Err(db_error) => return db_failure("overlay_soundboard.entries", &db_error),
    };
    let signer = Signer {
        secret: secret.as_bytes(),
        api_origin: state.config.api_origin(),
        client_id: auth.client.id.to_canonical(),
        expires_at_sec: crate::media_url::board_url_expiry(
            u64::try_from(now(&state).unix_timestamp()).unwrap_or(0),
        ),
    };
    let mut entries = Vec::with_capacity(views.len());
    for view in &views {
        match entry_view_json(view, &signer) {
            Some(entry) => entries.push(entry),
            None => return internal_error(),
        }
    }
    json_response(
        StatusCode::OK,
        json!({
            "guildId": auth.guild_id().as_str(),
            "categories": categories.iter().map(category_json).collect::<Vec<_>>(),
            "entries": entries,
            "limits": { "categories": SOUNDBOARD_MAX_CATEGORIES },
        }),
    )
}

/// Handler `PUT /overlay/soundboard/entries/{itemId}`.
pub async fn put_entry(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    Path(item_id_raw): Path<String>,
    body: Result<Json<EntryBody>, JsonRejection>,
) -> Response {
    let (db, member_id) = match writer(&state, &auth).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Ok(item_id) = item_id_raw.trim().parse::<MediaBoardItemId>() else {
        return error(StatusCode::NOT_FOUND, "item_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_payload();
    };
    let Some(settings) = ValidEntry::parse(body) else {
        return invalid_payload();
    };
    let written = db
        .soundboard()
        .put_entry(member_id, item_id, settings.as_settings(), now(&state))
        .await;
    match written {
        Ok(Ok(entry)) => {
            push_changed(&state, db, auth.guild_id(), member_id).await;
            json_response(StatusCode::OK, json!({ "entry": entry_json(&entry) }))
        }
        Ok(Err(refusal)) => refused(refusal),
        Err(db_error) => db_failure("overlay_soundboard.put_entry", &db_error),
    }
}

/// Handler `POST /overlay/soundboard/categories`.
pub async fn create_category(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    body: Result<Json<NewCategoryBody>, JsonRejection>,
) -> Response {
    let (db, member_id) = match writer(&state, &auth).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Ok(Json(body)) = body else {
        return invalid_payload();
    };
    let Some(name) = normalize_category_name(&body.name) else {
        return invalid_payload();
    };
    let Ok(random_accelerator) = optional_accelerator(body.random_accelerator.as_deref()) else {
        return invalid_payload();
    };
    let created = db
        .soundboard()
        .create_category(member_id, &name, random_accelerator.as_deref(), now(&state))
        .await;
    match created {
        Ok(Ok(category)) => {
            push_changed(&state, db, auth.guild_id(), member_id).await;
            json_response(
                StatusCode::CREATED,
                json!({ "category": category_json(&category) }),
            )
        }
        Ok(Err(refusal)) => refused(refusal),
        Err(db_error) => db_failure("overlay_soundboard.create_category", &db_error),
    }
}

/// Handler `PATCH /overlay/soundboard/categories/{categoryId}`.
pub async fn update_category(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    Path(category_id_raw): Path<String>,
    body: Result<Json<CategoryPatchBody>, JsonRejection>,
) -> Response {
    let (db, member_id) = match writer(&state, &auth).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Ok(category_id) = category_id_raw.trim().parse::<SoundboardCategoryId>() else {
        return category_not_found();
    };
    let Ok(Json(body)) = body else {
        return invalid_payload();
    };
    let name = match body.name.as_deref() {
        Some(raw) => match normalize_category_name(raw) {
            Some(name) => Some(name),
            None => return invalid_payload(),
        },
        None => None,
    };
    let random_accelerator = match body.random_accelerator {
        Some(raw) => match optional_accelerator(raw.as_deref()) {
            Ok(accelerator) => Some(accelerator),
            Err(()) => return invalid_payload(),
        },
        None => None,
    };
    let edit = CategoryEdit {
        name: name.as_deref(),
        random_accelerator: random_accelerator.as_ref().map(Option::as_deref),
    };
    match db
        .soundboard()
        .update_category(member_id, category_id, edit)
        .await
    {
        Ok(Ok(category)) => {
            push_changed(&state, db, auth.guild_id(), member_id).await;
            json_response(
                StatusCode::OK,
                json!({ "category": category_json(&category) }),
            )
        }
        Ok(Err(refusal)) => refused(refusal),
        Err(db_error) => db_failure("overlay_soundboard.update_category", &db_error),
    }
}

/// Handler `DELETE /overlay/soundboard/categories/{categoryId}`.
pub async fn delete_category(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    Path(category_id_raw): Path<String>,
) -> Response {
    let (db, member_id) = match writer(&state, &auth).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Ok(category_id) = category_id_raw.trim().parse::<SoundboardCategoryId>() else {
        return category_not_found();
    };
    match db
        .soundboard()
        .delete_category(member_id, category_id)
        .await
    {
        Ok(true) => {
            push_changed(&state, db, auth.guild_id(), member_id).await;
            json_response(
                StatusCode::OK,
                json!({ "categoryId": category_id.to_canonical(), "deleted": true }),
            )
        }
        Ok(false) => category_not_found(),
        Err(db_error) => db_failure("overlay_soundboard.delete_category", &db_error),
    }
}

/// Handler `PUT /overlay/soundboard/order`.
pub async fn put_order(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    body: Result<Json<OrderBody>, JsonRejection>,
) -> Response {
    let (db, member_id) = match writer(&state, &auth).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Ok(Json(body)) = body else {
        return invalid_payload();
    };
    let Some(categories) = parse_ids::<SoundboardCategoryId>(&body.categories) else {
        return invalid_payload();
    };
    let Some(items) = parse_ids::<MediaBoardItemId>(&body.entries) else {
        return invalid_payload();
    };
    match db
        .soundboard()
        .reorder(member_id, &categories, &items, now(&state))
        .await
    {
        Ok(Ok(())) => {
            push_changed(&state, db, auth.guild_id(), member_id).await;
            json_response(StatusCode::OK, json!({ "updated": true }))
        }
        Ok(Err(refusal)) => refused(refusal),
        Err(db_error) => db_failure("overlay_soundboard.reorder", &db_error),
    }
}

/// Guards of a read: a member (not a guest) who may view the board.
async fn reader<'a>(
    state: &'a AppState,
    auth: &AuthedOverlayClient,
) -> Result<(&'a Db, GuildMemberId), Response> {
    let member_id = auth
        .member_id()
        .filter(|_| auth.role() != GuildRole::Guest)
        .ok_or_else(|| error(StatusCode::FORBIDDEN, "member_required"))?;
    let db = db(state)?;
    ensure_board_visible_for(state, db, auth.guild_id(), auth.role()).await?;
    Ok((db, member_id))
}

/// Guards of a write: a writable session first, then those of a read.
async fn writer<'a>(
    state: &'a AppState,
    auth: &AuthedOverlayClient,
) -> Result<(&'a Db, GuildMemberId), Response> {
    ensure_writable(auth)?;
    reader(state, auth).await
}

/// Sends `soundboard.changed` to the member's active devices.
///
/// The devices are read now, not cached: one paired or revoked a moment ago
/// is counted as it is.
async fn push_changed(state: &AppState, db: &Db, guild_id: &GuildId, member_id: GuildMemberId) {
    let clients = match db.overlay_clients().list_active_by_member(member_id).await {
        Ok(clients) => clients,
        Err(db_error) => {
            tracing::warn!(error = %db_error, "appareils du membre illisibles : soundboard.changed non envoyé");
            return;
        }
    };
    let client_ids: Vec<uuid::Uuid> = clients.iter().map(|client| client.id.as_uuid()).collect();
    state.admin_hub.send_to_overlay_clients(
        guild_id,
        &client_ids,
        ServerMessage::SoundboardChanged(SoundboardChangedPayload {
            guild_id: guild_id.as_str().to_owned(),
        }),
    );
}

/// Validated settings of `PUT …/entries/{itemId}`.
struct ValidEntry {
    category_id: Option<SoundboardCategoryId>,
    volume_percent: u16,
    accelerator: Option<String>,
}

impl ValidEntry {
    /// `None` when a field is out of its bounds.
    fn parse(body: EntryBody) -> Option<Self> {
        let category_id = match body.category_id.as_deref() {
            Some(raw) => Some(raw.trim().parse::<SoundboardCategoryId>().ok()?),
            None => None,
        };
        let volume = body.volume.unwrap_or(i64::from(SOUNDBOARD_VOLUME_DEFAULT));
        let volume_percent = u16::try_from(volume)
            .ok()
            .filter(|volume| *volume <= SOUNDBOARD_VOLUME_MAX)?;
        let accelerator = optional_accelerator(body.accelerator.as_deref()).ok()?;
        Some(Self {
            category_id,
            volume_percent,
            accelerator,
        })
    }

    fn as_settings(&self) -> EntrySettings<'_> {
        EntrySettings {
            category_id: self.category_id,
            volume_percent: self.volume_percent,
            accelerator: self.accelerator.as_deref(),
        }
    }
}

/// A shortcut field: `None` stays `None`, text must normalize.
fn optional_accelerator(raw: Option<&str>) -> Result<Option<String>, ()> {
    match raw {
        Some(raw) => normalize_accelerator(raw).map(Some).ok_or(()),
        None => Ok(None),
    }
}

/// Every id of `raw`, or `None` when one is malformed.
fn parse_ids<T: std::str::FromStr>(raw: &[String]) -> Option<Vec<T>> {
    raw.iter().map(|value| value.trim().parse().ok()).collect()
}

/// Signs the board URLs of one answer for the calling device.
struct Signer<'a> {
    secret: &'a [u8],
    api_origin: String,
    client_id: String,
    expires_at_sec: u64,
}

impl Signer<'_> {
    fn sign(&self, asset_id: &str) -> Option<String> {
        Self::signed(crate::media_url::sign_board_url(
            self.secret,
            &self.api_origin,
            asset_id,
            &self.client_id,
            self.expires_at_sec,
        ))
    }

    /// URL of the sound alone (`…/media/{assetId}/audio`), same signature.
    fn sign_audio(&self, asset_id: &str) -> Option<String> {
        Self::signed(crate::media_url::sign_board_audio_url(
            self.secret,
            &self.api_origin,
            asset_id,
            &self.client_id,
            self.expires_at_sec,
        ))
    }

    fn signed(url: Result<String, crate::media_url::MediaUrlError>) -> Option<String> {
        match url {
            Ok(url) => Some(url),
            Err(sign_error) => {
                tracing::warn!(%sign_error, "signature d'une URL de la soundboard impossible");
                None
            }
        }
    }
}

/// A listed sound with its item summary; `None` when its media URL cannot
/// be signed.
fn entry_view_json(view: &SoundboardEntryView, signer: &Signer<'_>) -> Option<Value> {
    let media_url = signer.sign(&view.asset_id.to_canonical())?;
    let audio_url = signer.sign_audio(&view.asset_id.to_canonical())?;
    let artwork = view.artwork.and_then(|artwork| {
        signer
            .sign(&artwork.asset_id.to_canonical())
            .map(|url| json!({ "url": url, "width": artwork.width, "height": artwork.height }))
    });
    let mut entry = entry_json(&view.entry);
    if let Some(object) = entry.as_object_mut() {
        object.insert(
            "item".to_owned(),
            json!({
                "title": view.title,
                "kind": view.kind.as_wire_str(),
                "assetId": view.asset_id.to_canonical(),
                "durationSec": view.duration_sec,
                "processing": view.status == MediaStatus::Processing,
                "failed": view.status == MediaStatus::Failed,
                "mediaUrl": media_url,
                "mediaUrlExpiresAt": signer.expires_at_sec.saturating_mul(1000),
                "audioUrl": audio_url,
                "artwork": artwork,
                "favorite": view.favorite,
            }),
        );
    }
    Some(entry)
}

fn entry_json(entry: &SoundboardEntry) -> Value {
    json!({
        "itemId": entry.item_id.to_canonical(),
        "categoryId": entry.category_id.map(SoundboardCategoryId::to_canonical),
        "position": entry.position,
        "volume": entry.volume_percent,
        "accelerator": entry.accelerator,
    })
}

fn category_json(category: &SoundboardCategory) -> Value {
    json!({
        "id": category.id.to_canonical(),
        "name": category.name,
        "position": category.position,
        "randomAccelerator": category.random_accelerator,
    })
}

/// Answer of a write the member's soundboard refused.
fn refused(refusal: SoundboardRefusal) -> Response {
    let (status, code) = match refusal {
        SoundboardRefusal::ItemNotFound => (StatusCode::NOT_FOUND, "item_not_found"),
        SoundboardRefusal::NotAudible => (StatusCode::UNPROCESSABLE_ENTITY, "not_audible"),
        SoundboardRefusal::CategoryNotFound => (StatusCode::NOT_FOUND, "category_not_found"),
        SoundboardRefusal::CategoryNameTaken => (StatusCode::CONFLICT, "category_name_taken"),
        SoundboardRefusal::AcceleratorTaken => (StatusCode::CONFLICT, "accelerator_taken"),
        SoundboardRefusal::CategoriesFull => (StatusCode::CONFLICT, "soundboard_categories_full"),
        SoundboardRefusal::OrderMismatch => (StatusCode::CONFLICT, "order_mismatch"),
    };
    error(status, code)
}

fn invalid_payload() -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_payload")
}

fn category_not_found() -> Response {
    error(StatusCode::NOT_FOUND, "category_not_found")
}
