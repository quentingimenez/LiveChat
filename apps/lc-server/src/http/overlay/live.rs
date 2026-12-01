//! `GET /overlay/live/{jobId}`: the stream of a live being played.
//!
//! The URL is signed for one overlay client and one job (`live:{jobId}`, see
//! [`crate::media_url::sign_live_url`]) and lasts as long as the live may
//! play. It is served only while that job of the client's guild is
//! `PLAYING` a live; the response is the relay's fragmented MP4 (see
//! [`crate::media::live`]), never cached, read from where the live is now.

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use futures_util::stream;
use lc_domain::{JobStatus, MediaKind, OverlayClientId, PlaybackJobId};
use tracing::warn;

use crate::app::AppState;
use crate::media::live::LiveTarget;
use crate::media_url;

use super::media::{media_url_expired, media_url_invalid, SignedMediaQuery};
use super::{db, db_failure, error, now};

/// `404 {"error":"live_not_playing"}`: the job is over or is not a live.
fn live_not_playing() -> Response {
    error(StatusCode::NOT_FOUND, "live_not_playing")
}

/// `503 {"error":"live_unavailable"}`: the relay produced nothing in time.
fn live_unavailable() -> Response {
    error(StatusCode::SERVICE_UNAVAILABLE, "live_unavailable")
}

/// Handler `GET /overlay/live/{jobId}`.
pub async fn get_live(
    State(state): State<AppState>,
    Path(job_id_raw): Path<String>,
    Query(query): Query<SignedMediaQuery>,
) -> Response {
    let Some((client_id_raw, exp_raw, sig)) = query.parts() else {
        warn!(job = job_id_raw, "direct demandé sans signature : refus");
        return media_url_invalid();
    };
    let Ok(job_id) = PlaybackJobId::parse(job_id_raw.trim()) else {
        return live_not_playing();
    };
    let Ok(client_id) = OverlayClientId::parse(client_id_raw.trim()) else {
        return media_url_invalid();
    };
    let Ok(exp_sec) = exp_raw.trim().parse::<u64>() else {
        return media_url_invalid();
    };
    if sig.len() != 64 || !sig.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return media_url_invalid();
    }
    let secret = state.config.media_url_secret.expose_secret();
    if secret.is_empty() {
        warn!("MEDIA_URL_SECRET absent : direct refusé");
        return media_url_invalid();
    }
    let job_key = job_id.to_canonical();
    let client_key = client_id.to_canonical();
    if !media_url::verify_live(secret.as_bytes(), &job_key, &client_key, exp_sec, sig) {
        warn!(job = %job_key, client_id = %client_key, "signature d'URL de direct invalide : refus");
        return media_url_invalid();
    }
    let now_sec = u64::try_from(now(&state).unix_timestamp()).unwrap_or(0);
    if !media_url::is_live_expiry_within_max(exp_sec, now_sec) {
        warn!(job = %job_key, exp_sec, now_sec, "URL de direct au-delà du plafond : refus");
        return media_url_invalid();
    }
    if media_url::is_expired(exp_sec, now_sec) {
        return media_url_expired();
    }

    let db = match db(&state) {
        Ok(db) => db,
        Err(response) => return response,
    };
    let client = match db.overlay_clients().get(client_id).await {
        Ok(Some(client)) if client.is_active() => client,
        Ok(_) => {
            warn!(client_id = %client_key, "client overlay inconnu ou inactif : direct refusé");
            return media_url_invalid();
        }
        Err(db_error) => return db_failure("overlay_live.client_lookup", &db_error),
    };
    let job = match db.playback_jobs().get(job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return live_not_playing(),
        Err(db_error) => return db_failure("overlay_live.job_lookup", &db_error),
    };
    if job.guild_id != client.guild_id || job.status != JobStatus::Playing {
        return live_not_playing();
    }
    let Some(asset_id) = job.media_asset_id else {
        return live_not_playing();
    };
    let asset = match db.media_assets().get(asset_id).await {
        Ok(Some(asset)) if asset.kind == MediaKind::Live => asset,
        Ok(_) => return live_not_playing(),
        Err(db_error) => return db_failure("overlay_live.asset_lookup", &db_error),
    };

    // The relay normally started with the job; after a server restart or a
    // quiet spell it starts again here.
    let relay = state.live.ensure(LiveTarget {
        guild_id: job.guild_id,
        job_id,
        asset_id,
        source_url: asset.source_url,
    });
    let Some(reader) = relay.subscribe().await else {
        return live_unavailable();
    };
    let body = Body::from_stream(stream::unfold(reader, |mut reader| async move {
        reader
            .next()
            .await
            .map(|bytes| (Ok::<_, std::io::Error>(bytes), reader))
    }));
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    *response.status_mut() = StatusCode::OK;
    response
}
