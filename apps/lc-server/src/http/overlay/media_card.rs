//! `GET`/`HEAD /overlay/media-board/media/{assetId}/card` — the card-size copy
//! of a board picture.
//!
//! A board card is a few hundred pixels wide, and the picture it shows is the
//! media itself or a video's cover, up to 1800 px a side. The overlay keeps
//! every picture it draws at its own size, so a board of a few hundred cards
//! held hundreds of megabytes of textures. This route sends the same picture
//! reduced to a card (`lc_media::card_picture`: `CARD_WIDTH` x
//! `CARD_HEIGHT`, filled and cropped around its centre, the first frame of
//! an animated picture). The board payload gives its URL as `card.url`
//! (see [`super::media_board`]).
//!
//! Authentication and access are those of `GET …/media/{assetId}`
//! ([`authorize_board_media`]): the same signed URL (`clientId`, `exp`, `sig`
//! over `board:{assetId}`). Then:
//!
//! - **a picture** with more pixels than a card: its copy, `image/jpeg` for a
//!   JPEG and `image/png` for anything else (transparency is kept). The copy
//!   is made by ffmpeg at the first request and kept in
//!   `<MEDIA_STORAGE_DIR>/cards/`, named after the asset and the size and date
//!   of its file: a picture replaced in place gets a new copy. Served like the
//!   media (`Range`, `HEAD`, kept by the client until the URL expires);
//! - **a picture no larger than a card** (or whose copy cannot be made: ffmpeg
//!   missing, unreadable file): the picture itself, exactly like the media
//!   route. A card never stays empty because its copy failed;
//! - **a video, an audio, a live**: `404 media_not_found`. Their card shows
//!   their cover, which is a picture with its own asset.
//!
//! At most [`CARD_RUNS`] copies are made at once: a board opened for the first
//! time asks for all of its cards together. The purge removes the copies not
//! rewritten for `lc_media::card_picture::CARD_CACHE_MAX_AGE`.
//!
//! `crate::app` exempts the path from the request timeout (prefix
//! `/overlay/media-board/media/`), and the rate limiter counts it in the media
//! bucket: a board asks for one card per item.

use std::path::{Path as FsPath, PathBuf};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use lc_domain::MediaKind;
use lc_media::card_picture::{
    card_cache_path, is_larger_than_card, make_card, modified_ms, CardFormat,
};
use tokio::sync::Semaphore;
use tracing::warn;

use crate::app::AppState;
use crate::media::settings::media_config_for_state;

use super::media::media_not_found;
use super::media_board::{
    authorize_board_media, serve_board_file, serve_board_file_as, BoardMedia, BoardMediaQuery,
};

/// Most ffmpeg runs making a card picture at the same time.
const CARD_RUNS: usize = 4;

/// Slots of the runs making a card picture, for the whole process.
static CARD_RUN_SLOTS: Semaphore = Semaphore::const_new(CARD_RUNS);

/// Handler `GET`/`HEAD /overlay/media-board/media/{assetId}/card`.
pub async fn get_media_card(
    State(state): State<AppState>,
    Path(asset_id_raw): Path<String>,
    Query(query): Query<BoardMediaQuery>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let media = match authorize_board_media(&state, &asset_id_raw, query).await {
        Ok(media) => media,
        Err(response) => return response,
    };
    if media.asset.kind != MediaKind::Image {
        warn!(
            asset_id = %media.asset.id.to_canonical(),
            kind = ?media.asset.kind,
            "image de carte demandée pour un média qui n'est pas une image : refus"
        );
        return media_not_found();
    }
    // A size the database cannot give as a `u32` is an unknown size.
    let side = |value: Option<i64>| value.and_then(|value| u32::try_from(value).ok());
    if !is_larger_than_card(side(media.asset.width), side(media.asset.height)) {
        return serve_board_file(&media, method, &headers).await;
    }
    let format = CardFormat::for_mime(&media.asset.mime);
    match card_file(&state, &media, format).await {
        Some(card) => serve_board_file_as(&media, &card, format.mime(), method, &headers).await,
        None => serve_board_file(&media, method, &headers).await,
    }
}

/// The card picture of `media`, made now when it is not kept yet. `None` when
/// it cannot be made: the caller serves the picture itself.
async fn card_file(state: &AppState, media: &BoardMedia, format: CardFormat) -> Option<PathBuf> {
    let card = card_path(state, media, format).await?;
    if is_file(&card).await {
        return Some(card);
    }
    // A closed semaphore cannot happen (it is never closed); the picture is
    // then served whole like any other failure.
    let _slot = CARD_RUN_SLOTS.acquire().await.ok()?;
    // Another request may have made it while this one waited for its slot.
    if is_file(&card).await {
        return Some(card);
    }
    let ffmpeg = media_config_for_state(state).tools.ffmpeg;
    match make_card(&ffmpeg, &media.file_path, &card, format).await {
        Ok(_size) => Some(card),
        Err(error) => {
            warn!(
                asset_id = %media.asset.id.to_canonical(),
                path = %media.file_path.display(),
                error = %error.summary(),
                "image de carte impossible à faire : image servie entière"
            );
            None
        }
    }
}

/// Where the card picture of `media` is kept, from the size and date of its
/// file. `None` when the file or the storage root cannot be read.
async fn card_path(state: &AppState, media: &BoardMedia, format: CardFormat) -> Option<PathBuf> {
    let metadata = tokio::fs::metadata(&media.file_path).await.ok()?;
    let root = tokio::fs::canonicalize(&state.config.media_storage_dir)
        .await
        .ok()?;
    Some(card_cache_path(
        &root,
        &media.asset.id.to_canonical(),
        metadata.len(),
        modified_ms(&metadata)?,
        format,
    ))
}

async fn is_file(path: &FsPath) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file())
}
