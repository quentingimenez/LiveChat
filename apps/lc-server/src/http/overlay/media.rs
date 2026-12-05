//! `GET /overlay/media/{assetId}` — stream d'un média protégé par URL signée HMAC.
//!
//! Remplace `server/src/components/overlay/overlayRoutes.ts:317-374`, mais la
//! vérification n'est plus un couple Bearer + contrôle de playback job :
//! le protocole v2 authentifie l'URL elle-même (cf. `docs/rust/protocol-v2.md`
//! §8 et `apps/lc-server/src/media_url.rs`) :
//!
//! ```text
//! /overlay/media/{assetId}?clientId={clientId}&exp={unixSecs}&sig={hex}
//! sig = HMAC-SHA256(MEDIA_URL_SECRET, "assetId|clientId|exp")
//! ```
//!
//! `clientId` est signé : une URL volée ne sert à rien sans être réutilisée
//! avec le même identifiant client, lui-même contrôlé actif en base. Le TTL est
//! calculé par le hub (Phase 4b) et n'est jamais prolongé ici.
//!
//! ## Ordre des contrôles
//!
//! 1. paramètres présents et bien formés → sinon `403 media_url_invalid` ;
//! 2. signature HMAC (constant-time) → sinon `403 media_url_invalid` ;
//! 3. expiration (`now >= exp`) → `403 media_url_expired` ;
//! 4. client existant et non révoqué → sinon `403 media_url_invalid` ;
//! 5. asset existant, `READY` et non expiré → sinon `404 media_not_found` ;
//! 6. fichier présent et confiné dans `MEDIA_STORAGE_DIR` → sinon
//!    `404 media_not_found_on_disk` ;
//! 7. stream avec support `HEAD`/`Range` (206, 416) via
//!    `tower_http::services::ServeFile`, en-têtes `Cache-Control: no-store`,
//!    `Accept-Ranges: bytes` et `Content-Type: <mime>` ;
//! 8. `startCs` (audio/vidéo) : fenêtre démarrant exactement à cette position
//!    (`ProgressiveSource::window`, ou réencodage NVENC du fichier `READY`),
//!    avec `400 media_bad_position`, `416 media_position_out_of_range` et
//!    `503 media_window_unavailable` (+ `Retry-After: 1`).
//!
//! ## Écarts assumés avec le legacy
//!
//! - plus de contrôle « un playback job existe pour ce couple
//!   (guilde, media) » : `lc-db` n'expose pas cette requête et le hub est la
//!   seule source d'URL signées ; l'écart est documenté dans
//!   `docs/rust/server-overlay.md` ;
//! - le fichier est cherché sous `MEDIA_STORAGE_DIR` (canonicalisation +
//!   confinement) et non plus via un `storagePath` brut.
//!
//! ## Compression
//!
//! `tower-http` ne compresse **jamais** une réponse portant `Content-Range` :
//! les réponses `206` (Range) sont donc sûres par construction. En revanche le
//! prédicat par défaut de `CompressionLayer` n'exclut pas `video/*` ni
//! `audio/*` : une réponse `200` complète (média > 32 octets, requête avec
//! `Accept-Encoding`) pourrait être compressée par le layer global de
//! `crate::app`, ce qui casserait le streaming et le `Accept-Ranges`. La
//! correction relève de `crate::app` (prédicat excluant `/overlay/media` ou les
//! types vidéo/audio) et est signalée au Lead ; ce module ne peut pas
//! l'empêcher seul sans modifier le routeur parent.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use lc_domain::{GuildId, MediaAsset, MediaAssetId, MediaKind, OverlayClientId};
use lc_media::fragmented::{
    build_fragmented_args, plan_video_treatment, window_video_treatment, FragmentedJob, InputFeed,
    OutputInputs,
};
use lc_media::probe::probe;
use lc_media::transcode::AudioLevel;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tower::ServiceExt as _;
use tower_http::services::ServeFile;
use tracing::warn;

use crate::app::AppState;
use crate::media::normalizing::{is_nvenc_encode, nvenc_is_available};
use crate::media::progressive::ProgressiveSource;
use crate::media::settings::media_config_for_state;
use crate::media_url;

use super::{db, db_failure, error, internal_error, now};

/// Paramètres de l'URL signée. `startOffsetSec` et `#t=` restent ignorés (non
/// signés, ils ne changent que le lecteur) ; `startCs` est lu par la route pour
/// ouvrir une fenêtre du média.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SignedMediaQuery {
    /// Identifiant du client overlay auquel l'URL est liée.
    #[serde(default)]
    client_id: Option<String>,
    /// Expiration en secondes UNIX.
    #[serde(default)]
    exp: Option<String>,
    /// Signature HMAC-SHA256 hexadécimale minuscule.
    #[serde(default)]
    sig: Option<String>,
    /// Position de départ demandée, en centièmes de seconde. Elle ne fait pas
    /// partie de la signature : elle choisit une fenêtre du même média, pas un
    /// accès différent.
    #[serde(default, rename = "startCs")]
    start_cs: Option<String>,
}

impl SignedMediaQuery {
    /// `clientId`, `exp` and `sig`, when all three are present.
    pub(super) fn parts(&self) -> Option<(&str, &str, &str)> {
        Some((
            self.client_id.as_deref()?,
            self.exp.as_deref()?,
            self.sig.as_deref()?,
        ))
    }
}

/// Handler `GET /overlay/media/{assetId}`.
pub async fn get_media(
    State(state): State<AppState>,
    Path(asset_id_raw): Path<String>,
    Query(query): Query<SignedMediaQuery>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    // Chaque refus ci-dessous est muet côté client : l'overlay n'affiche qu'un
    // glyphe, le lecteur reste gris. La trace serveur est donc le seul moyen de
    // savoir pourquoi une carte de board reste vide, d'où un `warn!` par motif.
    let (client_id_raw, exp_raw, sig, start_cs_raw) =
        match (query.client_id, query.exp, query.sig, query.start_cs) {
            (Some(client_id), Some(exp), Some(sig), start_cs) => (client_id, exp, sig, start_cs),
            _ => {
                warn!(
                    asset_id = asset_id_raw,
                    "média signé demandé sans signature : refus"
                );
                return media_url_invalid();
            }
        };

    let Ok(asset_id) = MediaAssetId::parse(asset_id_raw.trim()) else {
        warn!(
            asset_id = asset_id_raw,
            "identifiant de média illisible : refus"
        );
        return media_not_found();
    };
    let Ok(client_id) = OverlayClientId::parse(client_id_raw.trim()) else {
        warn!(
            client_id = client_id_raw,
            "client overlay illisible : média refusé"
        );
        return media_url_invalid();
    };
    let Ok(exp_sec) = exp_raw.trim().parse::<u64>() else {
        warn!(exp = exp_raw, "expiration illisible : média refusé");
        return media_url_invalid();
    };
    if sig.len() != 64 || !sig.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        warn!(
            asset_id = %asset_id.to_canonical(),
            sig_len = sig.len(),
            "signature mal formée : média refusé"
        );
        return media_url_invalid();
    }

    let secret = state.config.media_url_secret.expose_secret();
    if secret.is_empty() {
        warn!("MEDIA_URL_SECRET absent : média signé refusé");
        return media_url_invalid();
    }
    let asset_key = asset_id.to_canonical();
    let client_key = client_id.to_canonical();
    if !media_url::verify(secret.as_bytes(), &asset_key, &client_key, exp_sec, &sig) {
        warn!(
            asset_id = %asset_key,
            client_id = %client_key,
            exp_sec,
            "signature d'URL média invalide : refus"
        );
        return media_url_invalid();
    }

    let timestamp = now(&state);
    let now_sec = u64::try_from(timestamp.unix_timestamp()).unwrap_or(0);
    // AUD-A2-002 : une URL signée ne peut pas porter une expiration au-delà de
    // la politique serveur (défense contre un `exp` forgé/prolongé).
    if !media_url::is_expiry_within_max(exp_sec, now_sec) {
        warn!(
            asset_id = %asset_key,
            exp_sec,
            now_sec,
            max_ttl_sec = lc_protocol::MEDIA_URL_TTL_MAX_SEC,
            "URL média signée au-delà du plafond d'expiration : refus"
        );
        return media_url_invalid();
    }
    if media_url::is_expired(exp_sec, now_sec) {
        warn!(
            asset_id = %asset_key,
            client_id = %client_key,
            exp_sec,
            now_sec,
            "URL média expirée : refus"
        );
        return media_url_expired();
    }

    let db = match db(&state) {
        Ok(db) => db,
        Err(response) => return response,
    };
    let client = match db.overlay_clients().get(client_id).await {
        Ok(Some(client)) => client,
        Ok(None) => {
            warn!(client_id = %client_key, "client overlay inconnu : média refusé");
            return media_url_invalid();
        }
        Err(db_error) => return db_failure("overlay_media.client_lookup", &db_error),
    };
    if !client.is_active() {
        warn!(client_id = %client_key, "client overlay inactif : média refusé");
        return media_url_invalid();
    }

    // AUD-A2-004 : parité legacy — un média signé n'est servi que si un job de
    // lecture de la guilde du client y fait référence. Sans ce contrôle, une URL
    // signée (client valide d'une guilde) permettait de lire le média d'une
    // autre guilde ; le legacy répond `403 forbidden` dans ce cas.
    let asset = match db.media_assets().get(asset_id).await {
        Ok(Some(asset)) => asset,
        Ok(None) => {
            warn!(asset_id = %asset_key, "média inconnu : refus");
            return media_not_found();
        }
        Err(db_error) => return db_failure("overlay_media.asset_lookup", &db_error),
    };
    // Un flux progressif sert l'asset encore `PROCESSING` : ses octets arrivent
    // déjà. Sans cette exception, ni le `playOnce` progressif ni l'item de board
    // ajouté avant la fin de l'ingestion ne pourraient être lus.
    // Une fois l'asset `READY`, une nouvelle requête lit le fichier final, qui
    // accepte les seeks ; les corps déjà ouverts gardent leur flux.
    let progressive = if asset.is_ready() {
        None
    } else {
        state.progressive.source(&asset.id).await
    };
    if progressive.is_none() && (!asset.is_ready() || asset.is_expired_at(timestamp)) {
        warn!(
            asset_id = %asset_key,
            status = ?asset.status,
            expires_at = ?asset.expires_at,
            "média indisponible ou expiré : refus"
        );
        return media_not_found();
    }

    match playback_access_exists(db, asset_id, &client.guild_id).await {
        Ok(true) => {}
        Ok(false) => {
            warn!(
                asset_id = %asset_key,
                client_id = %client_key,
                guild_id = client.guild_id.as_str(),
                "aucun job de la guilde ne référence ce média : refus"
            );
            return forbidden();
        }
        Err(db_error) => return db_failure("overlay_media.playback_binding", &db_error),
    }

    // A position in the signed URL selects a window of the same source. A
    // growing progressive output has no known size, so byte ranges cannot seek
    // into it: the server starts a new output at this position instead.
    // `startCs` is ignored for an asset that has no timeline (image).
    let start_cs = if matches!(asset.kind, MediaKind::Audio | MediaKind::Video) {
        match parse_start_cs(start_cs_raw.as_deref()) {
            Ok(start_cs) => start_cs,
            Err(response) => return response,
        }
    } else {
        None
    };
    let range = headers.get(header::RANGE).cloned();

    // Le flux se lit depuis son spool, octets par octets : chaque lecture attend
    // la suite du téléchargement au lieu de fermer la connexion.
    if let Some(source) = progressive {
        touch_asset(&state, &asset, timestamp).await;
        if let Some(start_cs) = start_cs {
            if start_cs_is_past_end(
                start_cs,
                source
                    .head()
                    .duration_cs
                    .and_then(|duration| u64::try_from(duration).ok()),
            ) {
                warn!(
                    asset_id = %asset_key,
                    start_cs,
                    duration_cs = ?source.head().duration_cs,
                    "position de départ au-delà du flux progressif : refus"
                );
                return media_position_out_of_range();
            }
            if start_cs > 0 {
                // HEAD only advertises the headers: opening a window would
                // start an output (and an NVENC encode) for a response nobody
                // reads. The headers are the source's, and no byte range is
                // advertised on a growing stream.
                if method == Method::HEAD {
                    return serve_progressive_head(source.as_ref());
                }
                return match source.window(start_cs).await {
                    Ok(window) => serve_progressive(window, &asset, method, range),
                    Err(error) => {
                        warn!(
                            asset_id = %asset_key,
                            start_cs,
                            error = %error,
                            "fenêtre progressive indisponible : le client peut réessayer"
                        );
                        media_window_unavailable()
                    }
                };
            }
        }
        return serve_progressive(source, &asset, method, range);
    }

    let file_path = match resolve_media_file(&state, &asset).await {
        Ok(path) => path,
        Err(response) => return response,
    };

    touch_asset(&state, &asset, timestamp).await;

    if let Some(start_cs) = start_cs.filter(|start_cs| *start_cs > 0) {
        let duration_cs = known_duration_cs(&asset);
        if start_cs_is_past_end(start_cs, duration_cs) {
            warn!(
                asset_id = %asset_key,
                start_cs,
                duration_cs = ?duration_cs,
                "position de départ au-delà du média : refus"
            );
            return media_position_out_of_range();
        }
        return serve_ready_window(&state, &asset, &file_path, start_cs, method).await;
    }

    serve_file(
        &asset,
        &file_path,
        method,
        range.as_ref(),
        MediaCache::NoStore,
    )
    .await
}

/// Vérifie qu'un job de lecture de la guilde référence cet asset, ou que
/// l'asset est l'image affichée sur les overlays d'un élément de la board de
/// la guilde.
///
/// AUD-A2-004 : c'est la liaison manquante entre l'URL signée (asset + client)
/// et la lecture réelle (job de la guilde). Le legacy refuse avec `403
/// forbidden` quand aucun job de la guilde ne porte sur le média.
pub(super) async fn playback_access_exists(
    db: &lc_db::Db,
    asset_id: MediaAssetId,
    guild_id: &GuildId,
) -> lc_db::DbResult<bool> {
    let found = sqlx::query_scalar::<_, i64>(
        "SELECT EXISTS(\
             SELECT 1 FROM playback_jobs \
              WHERE media_asset_id = ? AND guild_id = ?\
         ) OR EXISTS(\
             SELECT 1 FROM media_board_items \
              WHERE artwork_asset_id = ? AND guild_id = ? AND artwork_on_overlay = 1\
         )",
    )
    .bind(asset_id.to_canonical())
    .bind(guild_id.as_str())
    .bind(asset_id.to_canonical())
    .bind(guild_id.as_str())
    .fetch_one(db.pool())
    .await
    .map_err(lc_db::DbError::from)?;
    Ok(found != 0)
}

/// Réponse `403 {"error":"forbidden"}` (accès média hors job de la guilde).
pub(super) fn forbidden() -> Response {
    error(StatusCode::FORBIDDEN, "forbidden")
}

/// Réponse `403 {"error":"media_url_invalid"}`.
pub(super) fn media_url_invalid() -> Response {
    error(StatusCode::FORBIDDEN, "media_url_invalid")
}

/// Réponse `403 {"error":"media_url_expired"}`.
pub(super) fn media_url_expired() -> Response {
    error(StatusCode::FORBIDDEN, "media_url_expired")
}

/// Réponse `404 {"error":"media_not_found"}`.
pub(super) fn media_not_found() -> Response {
    error(StatusCode::NOT_FOUND, "media_not_found")
}

/// Réponse `404 {"error":"media_not_found_on_disk"}`.
pub(super) fn media_not_found_on_disk() -> Response {
    error(StatusCode::NOT_FOUND, "media_not_found_on_disk")
}

/// Réponse `400 {"error":"media_bad_position"}` (`startCs` illisible).
pub(super) fn media_bad_position() -> Response {
    error(StatusCode::BAD_REQUEST, "media_bad_position")
}

/// Réponse `416 {"error":"media_position_out_of_range"}` (`startCs` après la
/// fin connue du média).
pub(super) fn media_position_out_of_range() -> Response {
    error(
        StatusCode::RANGE_NOT_SATISFIABLE,
        "media_position_out_of_range",
    )
}

/// Réponse `503 {"error":"media_window_unavailable"}` avec `Retry-After: 1`.
///
/// Une fenêtre progressive peut être refusée momentanément (aucun slot NVENC
/// libre, par exemple) ; l'overlay retente plutôt que d'abandonner le média.
pub(super) fn media_window_unavailable() -> Response {
    let mut response = error(StatusCode::SERVICE_UNAVAILABLE, "media_window_unavailable");
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// Lit le paramètre `startCs` optionnel d'un média audio/vidéo.
///
/// Absent : aucun seek demandé. Présent et illisible : `400 media_bad_position`
/// (un `u64` est attendu, sans unité ni suffixe).
pub(super) fn parse_start_cs(raw: Option<&str>) -> Result<Option<u64>, Response> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    match raw.trim().parse::<u64>() {
        Ok(start_cs) => Ok(Some(start_cs)),
        Err(_) => {
            warn!(start_cs = raw, "position de départ illisible : refus");
            Err(media_bad_position())
        }
    }
}

/// Duration of a media, in hundredths; `None` when its row has none.
pub(super) fn known_duration_cs(asset: &MediaAsset) -> Option<u64> {
    let seconds = asset
        .duration_sec
        .and_then(|seconds| seconds.checked_mul(100));
    [asset.duration_cs, seconds]
        .into_iter()
        .flatten()
        .find_map(|duration| u64::try_from(duration).ok().filter(|cs| *cs > 0))
}

/// Vrai quand `start_cs` atteint ou dépasse une durée connue (en centièmes).
pub(super) fn start_cs_is_past_end(start_cs: u64, duration_cs: Option<u64>) -> bool {
    duration_cs
        .filter(|duration| *duration > 0)
        .is_some_and(|duration| start_cs >= duration)
}

/// Construit une URL média signée au format protocole v2.
///
/// Fonction pure réutilisable par le hub WebSocket (Phase 4b, protocole v2 §8)
/// pour ne pas dupliquer la logique de signature : l'appelant fournit le secret,
/// la base d'API et l'instant d'expiration (calculé via
/// `crate::media_url::expiry_for`). Le format produit est exactement :
///
/// ```text
/// {apiUrl}/overlay/media/{assetId}?clientId={clientId}&exp={expSecs}&sig={hex}
/// ```
///
/// Cette même forme est celle vérifiée par [`get_media`], ce qui garantit un
/// aller-retour signé/vérifié identique côté hub et côté REST.
pub fn sign_media_url(
    secret: &[u8],
    api_url: &str,
    asset_id: &MediaAssetId,
    client_id: &OverlayClientId,
    exp_sec: u64,
) -> Result<String, crate::media_url::MediaUrlError> {
    let asset_key = asset_id.to_canonical();
    let client_key = client_id.to_canonical();
    let signature = media_url::sign(secret, &asset_key, &client_key, exp_sec)?;
    Ok(format!(
        "{}/overlay/media/{}?clientId={}&exp={}&sig={}",
        api_url.trim_end_matches('/'),
        asset_key,
        client_key,
        exp_sec,
        signature
    ))
}

/// Résout le fichier d'un asset sous `MEDIA_STORAGE_DIR`.
///
/// Le chemin stocké peut être absolu (pipeline média) ou relatif au répertoire
/// courant du serveur ; dans les deux cas on canonicalise puis on vérifie le
/// confinement sous `MEDIA_STORAGE_DIR` pour empêcher toute traversée.
pub(super) async fn resolve_media_file(
    state: &AppState,
    asset: &MediaAsset,
) -> Result<PathBuf, Response> {
    if asset.storage_path.trim().is_empty() {
        return Err(media_not_found_on_disk());
    }
    let raw = PathBuf::from(&asset.storage_path);
    let candidate = if raw.is_absolute() {
        raw
    } else {
        let Ok(cwd) = std::env::current_dir() else {
            return Err(media_not_found_on_disk());
        };
        cwd.join(raw)
    };
    let canonical = match tokio::fs::canonicalize(&candidate).await {
        Ok(path) => path,
        Err(error) => {
            warn!(path = %candidate.display(), error = %error, "fichier média introuvable");
            return Err(media_not_found_on_disk());
        }
    };
    match tokio::fs::canonicalize(&state.config.media_storage_dir).await {
        Ok(base) => {
            if !canonical.starts_with(&base) {
                warn!(
                    path = %canonical.display(),
                    base = %base.display(),
                    "fichier média hors du répertoire autorisé"
                );
                return Err(media_not_found_on_disk());
            }
        }
        Err(error) => {
            warn!(
                base = %state.config.media_storage_dir.display(),
                error = %error,
                "racine média non canonicalisable : confinement non vérifiable, accès refusé"
            );
            return Err(media_not_found_on_disk());
        }
    }
    Ok(canonical)
}

/// Plage `Range` d'une requête de flux progressif.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProgressiveRange {
    /// Plage servie en `206`.
    Partial { start: u64, end: u64 },
    /// Plage au-delà de la taille annoncée : `416`.
    Unsatisfiable,
}

/// En-têtes d'un `HEAD` sur une fenêtre progressive, sans ouvrir la fenêtre.
///
/// La taille d'un flux grandissant n'est pas connue : `Accept-Ranges: none`
/// évite qu'un seek soit cru honoré. Aucune réponse n'est mise en cache.
fn serve_progressive_head(source: &dyn ProgressiveSource) -> Response {
    let head = source.head();
    let mut response = Response::new(Body::empty());
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&head.content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(total) = head.total_bytes {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(total));
    }
    response
}

/// Sert les octets déjà reçus d'un flux progressif, en attendant les suivants.
///
/// `Range` n'est honoré que lorsque la taille totale est connue : sinon la
/// longueur annoncée serait un mensonge et WebView2 pourrait tronquer la
/// lecture. Dans ce cas la réponse annonce `Accept-Ranges: none` pour qu'un
/// seek du navigateur ne soit pas interprété comme honoré. Le corps est un
/// flux qui bloque sur chaque lecture tant que le téléchargement n'a pas
/// produit la suite ; une erreur coupe le corps (les en-têtes sont déjà partis,
/// l'échec ne peut plus se dire qu'en log).
fn serve_progressive(
    source: Arc<dyn ProgressiveSource>,
    asset: &MediaAsset,
    method: Method,
    range: Option<HeaderValue>,
) -> Response {
    let head = source.head().clone();
    let total = head.total_bytes;
    let mime = if head.content_type.is_empty() {
        asset.mime.as_str()
    } else {
        head.content_type.as_str()
    };

    let parsed = range
        .as_ref()
        .and_then(|value| parse_progressive_range(value, total));
    let (status, start, end) = match parsed {
        Some(ProgressiveRange::Unsatisfiable) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            if let Some(total) = total {
                if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, value);
                }
            }
            return response;
        }
        Some(ProgressiveRange::Partial { start, end }) => (StatusCode::PARTIAL_CONTENT, start, end),
        None => (StatusCode::OK, 0, u64::MAX),
    };
    let known_total = total.is_some();
    // Une réponse complète annonce la taille totale ; une réponse partielle
    // annonce la longueur de la plage demandée.
    let content_length = if status == StatusCode::PARTIAL_CONTENT {
        Some(end.saturating_sub(start).saturating_add(1))
    } else {
        total
    };

    let mut response = if method == Method::HEAD {
        Response::new(Body::empty())
    } else {
        let body_source = Arc::clone(&source);
        let body = Body::from_stream(futures_util::stream::unfold(
            (body_source, start, end, known_total),
            |(source, position, end, known_total)| async move {
                if known_total && position > end {
                    return None;
                }
                let remaining = if known_total {
                    end.saturating_sub(position).saturating_add(1)
                } else {
                    64 * 1024
                };
                let ask = usize::try_from(remaining.min(64 * 1024)).unwrap_or(64 * 1024);
                match source.read_at(position, ask).await {
                    Ok(bytes) if bytes.is_empty() => None,
                    Ok(bytes) => {
                        let next = position.saturating_add(bytes.len() as u64);
                        Some((
                            Ok::<_, std::io::Error>(axum::body::Bytes::from(bytes)),
                            (source, next, end, known_total),
                        ))
                    }
                    Err(error) => {
                        warn!(error = %error, "lecture d'un flux progressif en échec");
                        None
                    }
                }
            },
        ));
        Response::new(body)
    };
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    // Une taille inconnue interdit `Range` : annoncer `bytes` ferait croire au
    // navigateur qu'un seek est honoré, alors que la réponse repart de zéro.
    let accept_ranges = if total.is_some() { "bytes" } else { "none" };
    headers.insert(
        header::ACCEPT_RANGES,
        HeaderValue::from_static(accept_ranges),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(length) = content_length {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    if status == StatusCode::PARTIAL_CONTENT {
        let total = total.map_or_else(|| "*".to_owned(), |total| total.to_string());
        if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
            headers.insert(header::CONTENT_RANGE, value);
        }
    }
    response
}

/// Bytes of ffmpeg's stderr kept for a failed ready-window process.
const READY_WINDOW_STDERR_TAIL: usize = 4 * 1024;

/// Drains ffmpeg's stderr and returns its last [`READY_WINDOW_STDERR_TAIL`]
/// bytes, so a failure can be logged without blocking the process on a full
/// pipe or keeping an unbounded log.
pub(super) async fn read_ready_window_stderr(mut stderr: impl AsyncRead + Unpin) -> String {
    let mut tail = Vec::new();
    let mut buffer = [0u8; 4 * 1024];
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                tail.extend_from_slice(&buffer[..read]);
                if tail.len() > READY_WINDOW_STDERR_TAIL {
                    let excess = tail.len() - READY_WINDOW_STDERR_TAIL;
                    tail.drain(..excess);
                }
            }
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

/// Serves a window of a complete file, re-encoded by ffmpeg when it starts
/// inside a video.
///
/// A `READY` asset has no progressive stream. Copying a window would start on
/// the previous keyframe (file input) or on an undecodable frame (piped seek),
/// so a video window is re-encoded with NVENC from the keyframe, which gives
/// the exact requested start. Audio-only windows stay exact with an MP3
/// re-encode. The `Child`, its stderr drain and the NVENC permit all live in
/// the body state: dropping the response kills the process (`kill_on_drop`)
/// and releases the permit.
///
/// `HEAD` answers the headers without probing or running anything. `Range` is
/// ignored: the response is always a `200` of a complete window.
async fn serve_ready_window(
    state: &AppState,
    asset: &MediaAsset,
    file: &std::path::Path,
    start_cs: u64,
    method: Method,
) -> Response {
    let mut response = Response::new(Body::empty());
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&asset.mime)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if method == Method::HEAD {
        return response;
    }

    let config = media_config_for_state(state);
    let probed = match probe(&config.tools.ffprobe, file, config.download.timeout).await {
        Ok(probed) => probed,
        Err(error) => {
            warn!(
                path = %file.display(),
                error = %error,
                "sonde impossible pour une fenêtre de média prêt"
            );
            return internal_error();
        }
    };
    let nvenc = nvenc_is_available(&config).await;
    let planned = plan_video_treatment(&probed, &config, nvenc);
    let treatment = match window_video_treatment(&planned, &probed, &config, nvenc) {
        Ok(treatment) => treatment,
        Err(error) => {
            warn!(
                path = %file.display(),
                error = %error,
                "fenêtre de média prêt sans NVENC : refus"
            );
            return media_window_unavailable();
        }
    };
    let permit: Option<tokio::sync::OwnedSemaphorePermit> = if is_nvenc_encode(&treatment) {
        match state.progressive.limits().nvenc.try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                warn!(
                    path = %file.display(),
                    start_cs,
                    "aucun slot NVENC libre pour une fenêtre de média prêt"
                );
                return media_window_unavailable();
            }
        }
    } else {
        None
    };

    let job = FragmentedJob {
        inputs: OutputInputs::Single {
            from: InputFeed::File(file.to_path_buf()),
        },
        start_cs,
        video: treatment,
        level: AudioLevel::Keep,
        card: None,
    };
    let mut command = tokio::process::Command::new(&config.tools.ffmpeg);
    command
        .args(build_fragmented_args(&job))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            warn!(
                path = %file.display(),
                error = %error,
                "ffmpeg introuvable pour une fenêtre de média prêt"
            );
            return internal_error();
        }
    };
    let Some(stdout) = child.stdout.take() else {
        warn!(
            path = %file.display(),
            "sortie ffmpeg indisponible pour une fenêtre de média prêt"
        );
        return internal_error();
    };
    let Some(stderr) = child.stderr.take() else {
        warn!(
            path = %file.display(),
            "sortie d'erreur ffmpeg indisponible pour une fenêtre de média prêt"
        );
        return internal_error();
    };
    let stderr_tail = tokio::spawn(read_ready_window_stderr(stderr));
    let display_path = file.display().to_string();

    let body = Body::from_stream(futures_util::stream::unfold(
        (child, stdout, stderr_tail, permit),
        move |(mut child, mut stdout, stderr_tail, permit)| {
            let display_path = display_path.clone();
            async move {
                let mut buffer = vec![0u8; 64 * 1024];
                match stdout.read(&mut buffer).await {
                    Ok(0) => {
                        let status = child.wait().await;
                        let tail = stderr_tail.await.unwrap_or_default();
                        if !status.as_ref().is_ok_and(|status| status.success()) {
                            warn!(
                                path = %display_path,
                                status = ?status,
                                stderr = %tail,
                                "ffmpeg a terminé une fenêtre de média prêt en échec"
                            );
                        }
                        None
                    }
                    Ok(read) => {
                        buffer.truncate(read);
                        Some((
                            Ok::<_, std::io::Error>(axum::body::Bytes::from(buffer)),
                            (child, stdout, stderr_tail, permit),
                        ))
                    }
                    Err(error) => {
                        warn!(error = %error, "lecture d'une fenêtre ffmpeg en échec");
                        None
                    }
                }
            }
        },
    ));
    *response.body_mut() = body;
    response
}

/// Lit une plage `bytes=` d'une requête de flux, sans support multi-plages.
pub(super) fn parse_progressive_range(
    value: &HeaderValue,
    total: Option<u64>,
) -> Option<ProgressiveRange> {
    let total = total?;
    let raw = value.to_str().ok()?.trim();
    let spec = raw.strip_prefix("bytes=")?;
    let (first, last) = spec.split_once('-')?;
    if first.trim().is_empty() {
        let length: u64 = last.trim().parse().ok()?;
        if length == 0 || total == 0 {
            return Some(ProgressiveRange::Unsatisfiable);
        }
        return Some(ProgressiveRange::Partial {
            start: total.saturating_sub(length),
            end: total - 1,
        });
    }
    let start: u64 = first.trim().parse().ok()?;
    if start >= total {
        return Some(ProgressiveRange::Unsatisfiable);
    }
    let end = if last.trim().is_empty() {
        total - 1
    } else {
        last.trim().parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return Some(ProgressiveRange::Unsatisfiable);
    }
    Some(ProgressiveRange::Partial { start, end })
}

/// How a browser may keep a served media.
#[derive(Debug, Clone, Copy)]
pub(super) enum MediaCache {
    /// Playback URLs (`/overlay/media/{id}`): never stored.
    NoStore,
    /// Board URLs: stored by the client only (`private`) until the signed URL
    /// expires. An asset's bytes never change and board URLs stay identical
    /// for a 15-minute window, so thumbnails and the detail preview are read
    /// from the cache instead of being downloaded again on every render.
    UntilExpiry { expires_at_sec: u64, now_sec: u64 },
}

impl MediaCache {
    fn header_value(self) -> HeaderValue {
        match self {
            Self::NoStore => HeaderValue::from_static("no-store"),
            Self::UntilExpiry {
                expires_at_sec,
                now_sec,
            } => {
                let max_age = expires_at_sec.saturating_sub(now_sec);
                HeaderValue::from_str(&format!("private, max-age={max_age}, immutable"))
                    .unwrap_or_else(|_| HeaderValue::from_static("no-store"))
            }
        }
    }
}

/// Sert un fichier média avec `Range`/`HEAD` (mise en forme legacy conservée).
///
/// Utilisé par la route média signée et par le média du board média (protégé
/// Bearer). Le corps de `ServeFile` est converti en `axum::body::Body`.
pub(super) async fn serve_file(
    asset: &MediaAsset,
    file_path: &std::path::Path,
    method: Method,
    range: Option<&HeaderValue>,
    cache: MediaCache,
) -> Response {
    let mut builder = axum::http::Request::builder().method(method).uri("/");
    if let Some(value) = range {
        builder = builder.header(header::RANGE, value.clone());
    }
    let serve_request = match builder.body(Body::empty()) {
        Ok(request) => request,
        Err(_) => return internal_error(),
    };

    let response = match ServeFile::new(file_path).oneshot(serve_request).await {
        Ok(response) => response,
        Err(_) => return internal_error(),
    };
    let (parts, body) = response.into_parts();
    let mut response = Response::from_parts(parts, Body::new(body));

    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&asset.mime)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(header::CACHE_CONTROL, cache.header_value());
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
}

/// Rafraîchit `last_accessed_at` **sans** prolonger `expires_at`.
///
/// AUD-A2-005 : le legacy ne prolonge pas la rétention cache à chaque lecture
/// d'un média servi ; prolonger l'échéance à chaque GET permettait à un client
/// de garder un asset indéfiniment (et cassait l'épinglage board, un asset
/// épinglé ne devant jamais expirer). Best-effort, jamais bloquant.
pub(super) async fn touch_asset(
    state: &AppState,
    asset: &MediaAsset,
    timestamp: time::UtcDateTime,
) {
    let Some(db) = state.db.as_ref() else {
        return;
    };
    if let Err(db_error) = sqlx::query("UPDATE media_assets SET last_accessed_at = ? WHERE id = ?")
        .bind(lc_domain::time::datetime_to_ms(timestamp))
        .bind(asset.id.to_canonical())
        .execute(db.pool())
        .await
        .map_err(lc_db::DbError::from)
    {
        warn!(asset_id = %asset.id, error = %db_error, "touch média impossible");
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use async_trait::async_trait;
    use lc_domain::{MediaAssetId, MediaKind, MediaStatus};
    use lc_media::error::MediaResult;
    use lc_media::progressive_head::ProgressiveHead;
    use time::macros::utc_datetime;

    use super::*;

    /// Source minimale : seul l'en-tête compte pour les en-têtes HTTP.
    struct HeadOnlySource {
        head: ProgressiveHead,
    }

    #[async_trait]
    impl ProgressiveSource for HeadOnlySource {
        fn head(&self) -> &ProgressiveHead {
            &self.head
        }

        fn spool_path(&self) -> &std::path::Path {
            std::path::Path::new("progressive-header-test.mp4")
        }

        fn received_bytes(&self) -> u64 {
            0
        }

        fn is_finished(&self) -> bool {
            true
        }

        async fn read_at(&self, _offset: u64, _max: usize) -> MediaResult<Vec<u8>> {
            Ok(Vec::new())
        }

        async fn finish(&self) -> MediaResult<u64> {
            Ok(0)
        }

        fn abort(&self) {}
    }

    fn source(total: Option<u64>) -> Arc<dyn ProgressiveSource> {
        Arc::new(HeadOnlySource {
            head: ProgressiveHead {
                content_type: "video/mp4".to_owned(),
                total_bytes: total,
                duration_cs: Some(1_000),
                width: Some(1_280),
                height: Some(720),
                crop: None,
            },
        })
    }

    fn asset() -> MediaAsset {
        let now = utc_datetime!(2026-11-10 12:00:00);
        MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: "hash-progressive-header-test".to_owned(),
            source_url: "https://example.test/header.mp4".to_owned(),
            source_title: None,
            kind: MediaKind::Video,
            mime: "video/mp4".to_owned(),
            duration_sec: Some(10),
            duration_cs: Some(1_000),
            width: Some(1_280),
            height: Some(720),
            is_vertical: false,
            crop: None,
            storage_path: String::new(),
            size_bytes: 10,
            status: MediaStatus::Processing,
            error: None,
            last_accessed_at: now,
            expires_at: now,
            created_at: now,
        }
    }

    fn accept_ranges(response: &Response) -> Option<&str> {
        response
            .headers()
            .get(header::ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok())
    }

    /// Une taille inconnue ne doit pas annoncer `bytes` : un navigateur qui
    /// cherche `bytes=2-5` recevrait sinon les octets depuis zéro.
    #[test]
    fn an_unknown_total_does_not_advertise_byte_ranges() {
        let response = serve_progressive(source(None), &asset(), Method::HEAD, None);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(accept_ranges(&response), Some("none"));

        let ranged = serve_progressive(
            source(None),
            &asset(),
            Method::HEAD,
            Some(HeaderValue::from_static("bytes=2-5")),
        );
        assert_eq!(
            ranged.status(),
            StatusCode::OK,
            "une taille inconnue doit ignorer Range"
        );
        assert_eq!(accept_ranges(&ranged), Some("none"));
    }

    /// Une taille connue garde `bytes` : la route honore alors `Range`.
    #[test]
    fn a_known_total_advertises_byte_ranges() {
        let response = serve_progressive(source(Some(10)), &asset(), Method::HEAD, None);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(accept_ranges(&response), Some("bytes"));

        let ranged = serve_progressive(
            source(Some(10)),
            &asset(),
            Method::HEAD,
            Some(HeaderValue::from_static("bytes=2-5")),
        );
        assert_eq!(ranged.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(accept_ranges(&ranged), Some("bytes"));
    }
}
