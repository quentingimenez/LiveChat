//! `POST /overlay/media-board/compose` — render a multi-clip montage from
//! media already stored on the caller's board.
//!
//! ## Request
//!
//! ```json
//! {
//!   "title": "Montage",
//!   "sources": ["<itemId>", "<itemId>"],
//!   "recipe": {
//!     "clips": [
//!       { "source": 0, "track": "video", "startSec": 0, "inSec": 0, "outSec": 4 },
//!       { "source": 1, "track": "audio", "startSec": 0, "inSec": 2, "outSec": 9 }
//!     ],
//!     "normalize": true
//!   }
//! }
//! ```
//!
//! - `sources`: board items of the caller's guild, in the order used by the
//!   clips' `source` index. A board item may be referenced several times. A
//!   source may also be `upload:<sourceId>`, returned by an upload opened with
//!   `purpose: "montage"`: such a file is temporary, belongs to this request
//!   only, is never added to the board, and can be referenced once per request
//!   (the editor deduplicates its uploads by source id);
//! - `recipe`: a [`lc_media::compose::ComposeRecipe`], validated once against
//!   the stored durations here and again against the probed files by the
//!   ingestion task. Its optional `normalize` (default `false`) levels the
//!   whole mix to the configured loudness during the render; the editor sends
//!   it when several lanes are mixed;
//! - `title` (≤ 240 characters): title of the new item; by default
//!   « Montage » followed by the first source's title.
//!
//! A montage always creates a new board item: replacing an item goes through
//! `POST /overlay/media-board/items/{id}/edit`, which keeps the item's own
//! identity.
//!
//! ## Response
//!
//! `202 {"ingestionId": "..."}`. The render runs in the detached ingestion task
//! shared with the link, upload and edit routes: its result arrives as
//! `media.ingestion` (`created:true`, `itemId`) and `board.changed` (`added`),
//! and stays readable through `GET /overlay/media-board/ingestions`.
//!
//! ## Guards, in order
//!
//! 1. `403 read_only_session` (guest session);
//! 2. `400 invalid_payload` + `message` for a malformed body or a recipe that
//!    does not fit the sources;
//! 3. `403 forbidden` without the right to add media;
//! 4. `404 item_not_found` when a source is not on the caller's board;
//! 5. `404 media_not_found` / `media_not_found_on_disk` when a source file is
//!    gone;
//! 6. `429 too_many_ingestions`.

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::Json;
use lc_domain::{MediaBoardItemId, Permission};
use lc_media::compose::{ComposeRecipe, ComposeSource, MAX_CLIPS};
use lc_media::edit::{project_clip_onto_render, EditSource};
use lc_media::MediaKind;

use crate::app::AppState;
use crate::ingestions::{IngestionSource, StartIngestionError};

use super::auth::AuthedOverlayClient;
use super::media_board::{
    ensure_writable, json_rejection_error, too_many_ingestions, truncate_chars,
};
use super::media_edit::{filename_stem, invalid_payload};
use super::media_ingestion::{spawn_ingestion, BoardTarget, IngestionInput};
use super::media_upload::TempMontageSources;
use super::{db, db_failure, error, json_response, now, ActorInfo};

/// Longest title of a board item.
const TITLE_MAX_CHARS: usize = 240;
/// Default title of a montage whose first source has no title.
const COMPOSE_DEFAULT_TITLE: &str = "Montage";
/// Prefix of the default title when the first source has one.
const COMPOSE_TITLE_PREFIX: &str = "Montage – ";

/// Duration assumed for an asset stored without one; the real duration is
/// checked again once the files have been probed.
const UNKNOWN_DURATION_SEC: f64 = 86_400.0;
/// Picture size assumed for a video whose size is not known yet (an upload,
/// an asset stored without one), like [`UNKNOWN_DURATION_SEC`]: the render
/// probes the file and refuses one without a video stream then.
const UNKNOWN_VIDEO_SIZE: (u32, u32) = (1280, 720);

/// The size the early plan uses for a source of `kind`: the stored one, or
/// [`UNKNOWN_VIDEO_SIZE`] for a video missing either side.
fn early_size(
    kind: MediaKind,
    width: Option<u32>,
    height: Option<u32>,
) -> (Option<u32>, Option<u32>) {
    if kind == MediaKind::Video && (width.is_none() || height.is_none()) {
        (Some(UNKNOWN_VIDEO_SIZE.0), Some(UNKNOWN_VIDEO_SIZE.1))
    } else {
        (width, height)
    }
}

/// Largest body accepted on this route (99 MB, decimal).
///
/// A montage carries one recipe per clip, and each recipe may include a base64
/// PNG annotation overlay (the `/edit` route allows 8 MiB per recipe), so the
/// body of [`MAX_CLIPS`] clips can exceed the global 1 MiB limit by far. The
/// cap stays under the 100 MB request body Cloudflare lets through in front of
/// the server, so a body accepted here is never cut by the proxy.
pub const MAX_COMPOSE_BODY_BYTES: usize = 99 * 1000 * 1000;

/// Parsed request body.
struct ComposeRequest {
    title: Option<String>,
    sources: Vec<String>,
    recipe: ComposeRecipe,
}

/// Projects every edited clip onto the file its edit will render, so the early
/// plan measures the same lengths the render will use.
///
/// A source without a stored duration (an upload, an old asset) is planned on
/// [`UNKNOWN_DURATION_SEC`], like the early sources: the projection of an
/// in-range clip does not depend on it. Its planning errors are left to the
/// render, which probes the file; with a known duration they are the answer.
/// A source missing from `sources` is left for `ComposeRecipe::plan` to report.
///
/// The projection appends one input per edited clip, while `ingest_compose`
/// renders one file per distinct (source, recipe) pair and deduplicates
/// identical edits (`media::service` edit renders). The projected indices in
/// `projected` therefore need not match the render's inputs: they only have to
/// reach a source with the metrics the render will produce. Validation is
/// unaffected, because `ComposeRecipe::plan` measures each clip against the
/// source its own index reaches, not against the other indices.
fn project_edited_clips(
    recipe: &ComposeRecipe,
    sources: &[ComposeSource],
    edit_sources: &[EarlyEditSource],
) -> Result<(ComposeRecipe, Vec<ComposeSource>), String> {
    let mut projected = recipe.clone();
    let mut planned_sources = sources.to_vec();
    for clip in &mut projected.clips {
        let Some(edit) = clip.edit.clone() else {
            continue;
        };
        let Some(early) = edit_sources.get(clip.source).copied() else {
            continue;
        };
        let Some(source) = sources.get(clip.source) else {
            continue;
        };
        let edit_source = early.source;
        let plan = match edit.plan(&edit_source) {
            Ok(plan) => plan,
            Err(message) if early.known_duration => return Err(message),
            Err(_) => {
                // The duration is unknown: the render will probe the file and
                // plan this edit itself. The clip keeps its original source and
                // is validated against it below; a following edited clip still
                // gets its own input slot from `planned_sources.len()`.
                continue;
            }
        };
        let input = planned_sources.len();
        project_clip_onto_render(clip, input, &plan);
        planned_sources.push(ComposeSource {
            path: source.path.clone(),
            kind: plan.output_kind(),
            duration_sec: plan.output_duration_sec,
            width: edit_source.width,
            height: edit_source.height,
            has_audio: plan.with_audio,
        });
    }
    Ok((projected, planned_sources))
}

/// What the early check knows of a source to plan the edit of one of its clips.
#[derive(Clone, Copy)]
struct EarlyEditSource {
    source: EditSource,
    /// `false` when the duration is [`UNKNOWN_DURATION_SEC`], not a stored one.
    known_duration: bool,
}

/// Renders a montage and adds it to the board as a new item.
///
/// The request is fully validated (and refused for a read-only actor) before
/// the detached ingestion is registered; the response is the overlay
/// `202 {"ingestionId"}` body.
pub(crate) async fn start_compose(
    state: &AppState,
    actor: &ActorInfo,
    body: serde_json::Value,
) -> Response {
    if actor.is_read_only() {
        return error(StatusCode::FORBIDDEN, "read_only_session");
    }
    let request = match parse_request(body) {
        Ok(request) => request,
        Err(message) => return invalid_payload(message),
    };
    if !actor.can(Permission::AddMedia) {
        return error(StatusCode::FORBIDDEN, "forbidden");
    }

    let db = match db(state) {
        Ok(db) => db,
        Err(response) => return response,
    };

    let mut inputs = Vec::with_capacity(request.sources.len());
    let mut early_sources = Vec::with_capacity(request.sources.len());
    let mut edit_sources: Vec<EarlyEditSource> = Vec::with_capacity(request.sources.len());
    let mut temporary_paths = TempMontageSources::new();
    let mut first_title: Option<String> = None;
    for raw_id in &request.sources {
        // `upload:<uuid>` : média téléversé uniquement pour ce montage, jamais
        // ajouté au board. Tout le reste est l'identifiant d'un item.
        if let Some(upload_id) = raw_id.trim().strip_prefix("upload:") {
            let Some((source_path, kind)) = temporary_paths.take(upload_id, actor.guild_id())
            else {
                return error(StatusCode::NOT_FOUND, "montage_source_not_found");
            };
            let (width, height) = early_size(kind, None, None);
            early_sources.push(ComposeSource {
                path: source_path.clone(),
                kind,
                duration_sec: UNKNOWN_DURATION_SEC,
                width,
                height,
                has_audio: true,
            });
            // A temporary upload has no stored duration yet.
            edit_sources.push(EarlyEditSource {
                source: EditSource {
                    kind,
                    duration_sec: UNKNOWN_DURATION_SEC,
                    has_audio: true,
                    width,
                    height,
                },
                known_duration: false,
            });
            inputs.push((source_path, kind));
            continue;
        }
        let item = match raw_id.trim().parse::<MediaBoardItemId>() {
            Ok(item_id) => match db.media_board().get(item_id).await {
                Ok(Some(item)) if &item.guild_id == actor.guild_id() => item,
                Ok(_) => return error(StatusCode::NOT_FOUND, "item_not_found"),
                Err(db_error) => {
                    return db_failure("overlay_media_compose.item_lookup", &db_error);
                }
            },
            Err(_) => return error(StatusCode::NOT_FOUND, "item_not_found"),
        };
        if first_title.is_none() {
            first_title = item.title.clone();
        }
        let asset = match db.media_assets().get(item.media_asset_id).await {
            Ok(Some(asset)) if asset.is_ready() => asset,
            Ok(_) => return super::media::media_not_found(),
            Err(db_error) => {
                return db_failure("overlay_media_compose.asset_lookup", &db_error);
            }
        };
        let source_path = match super::media::resolve_media_file(state, &asset).await {
            Ok(path) => path,
            Err(response) => return response,
        };
        let stored_duration = asset.duration_sec.filter(|duration| *duration > 0);
        let (width, height) = early_size(
            asset.kind,
            asset.width.and_then(|width| u32::try_from(width).ok()),
            asset.height.and_then(|height| u32::try_from(height).ok()),
        );
        early_sources.push(ComposeSource {
            path: source_path.clone(),
            kind: asset.kind,
            duration_sec: stored_duration.map_or(UNKNOWN_DURATION_SEC, |duration| duration as f64),
            width,
            height,
            // Streams are unknown until the task probes the file: an audio
            // track on a video without sound is refused there.
            has_audio: true,
        });
        edit_sources.push(EarlyEditSource {
            source: EditSource {
                kind: asset.kind,
                duration_sec: stored_duration
                    .map_or(UNKNOWN_DURATION_SEC, |duration| duration as f64),
                has_audio: true,
                width,
                height,
            },
            known_duration: stored_duration.is_some(),
        });
        inputs.push((source_path, asset.kind));
    }
    let (planned_recipe, planned_sources) =
        match project_edited_clips(&request.recipe, &early_sources, &edit_sources) {
            Ok(projected) => projected,
            Err(message) => return invalid_payload(message),
        };
    if let Err(message) = planned_recipe.plan(&planned_sources, u32::MAX) {
        return invalid_payload(message);
    }

    let title = request
        .title
        .unwrap_or_else(|| default_title(first_title.as_deref()));
    let stem = filename_stem(&title);
    let ingested_at = now(state);
    let authed = actor.to_authed(ingested_at);
    let ingestion_id = match state.ingestions.start(
        actor.guild_id().clone(),
        actor.client.id.as_uuid(),
        IngestionSource::edit(&stem),
        ingested_at,
    ) {
        Ok(ingestion_id) => ingestion_id,
        Err(StartIngestionError::TooManyProcessing) => return too_many_ingestions(),
    };
    spawn_ingestion(
        state.clone(),
        authed,
        ingestion_id.clone(),
        IngestionInput::Compose {
            inputs,
            recipe: Box::new(request.recipe),
            filename_stem: stem,
            cleanup: temporary_paths,
        },
        BoardTarget::NewItem,
        Some(title),
        None,
    );

    json_response(
        StatusCode::ACCEPTED,
        serde_json::json!({ "ingestionId": ingestion_id }),
    )
}

/// Handler for `POST /overlay/media-board/compose`.
pub async fn compose_items(
    State(state): State<AppState>,
    auth: AuthedOverlayClient,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    if let Err(response) = ensure_writable(&auth) {
        return response;
    }
    let body = match body {
        Ok(Json(value)) => value,
        Err(rejection) => {
            tracing::debug!(
                error = %rejection.body_text(),
                "corps JSON invalide sur POST /overlay/media-board/compose"
            );
            return json_rejection_error(rejection);
        }
    };
    let actor = ActorInfo::from_auth(&state, &auth);
    start_compose(&state, &actor, body).await
}

/// Handler for `DELETE /overlay/media-board/montage-sources/{sourceId}`.
///
/// The editor that uploaded the file calls this when it closes without
/// exporting; an unknown or foreign source answers 204 as well, so a retry
/// after a successful render is harmless.
pub async fn discard_montage_source(
    auth: AuthedOverlayClient,
    Path(source_id): Path<String>,
) -> Response {
    if let Err(response) = ensure_writable(&auth) {
        return response;
    }
    let guild_id = auth.guild_id().clone();
    // The deletion blocks: off the async worker, and after the global registry
    // lock was released by `discard_montage_source`.
    let discarded = tokio::task::spawn_blocking(move || {
        super::media_upload::discard_montage_source(&source_id, &guild_id)
    })
    .await;
    if discarded.is_err() {
        tracing::warn!("nettoyage manuel d'un média de montage interrompu");
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Title of a montage sent without one: « Montage – » and the first board
/// source's title, cut to fit [`TITLE_MAX_CHARS`], or « Montage ».
fn default_title(first_title: Option<&str>) -> String {
    match first_title.map(str::trim) {
        Some(original) if !original.is_empty() => {
            let room = TITLE_MAX_CHARS.saturating_sub(COMPOSE_TITLE_PREFIX.chars().count());
            format!("{COMPOSE_TITLE_PREFIX}{}", truncate_chars(original, room))
        }
        _ => COMPOSE_DEFAULT_TITLE.to_owned(),
    }
}

/// Reads `{title?, sources, recipe}`; the error is the `message` of the
/// `400 invalid_payload` response.
fn parse_request(body: serde_json::Value) -> Result<ComposeRequest, &'static str> {
    let serde_json::Value::Object(mut object) = body else {
        return Err("Un objet JSON est attendu.");
    };
    let title = match object.get("title") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(title)) => {
            Some(truncate_chars(title, TITLE_MAX_CHARS)).filter(|title| !title.is_empty())
        }
        Some(_) => return Err("Le titre doit être une chaîne de caractères."),
    };
    let sources = match object.remove("sources") {
        Some(serde_json::Value::Array(values)) => {
            if values.is_empty() {
                return Err("Le montage doit référencer au moins un média.");
            }
            if values.len() > MAX_CLIPS {
                return Err("Le montage référence trop de médias (50 au maximum).");
            }
            let mut sources = Vec::with_capacity(values.len());
            for value in values {
                let serde_json::Value::String(source) = value else {
                    return Err("Chaque source doit être l’identifiant d’un média.");
                };
                sources.push(source);
            }
            sources
        }
        Some(_) => return Err("Le paramètre sources doit être une liste."),
        None => return Err("Le paramètre sources est requis."),
    };
    let recipe = match object.remove("recipe") {
        Some(recipe @ serde_json::Value::Object(_)) => {
            match serde_json::from_value::<ComposeRecipe>(recipe) {
                Ok(recipe) => recipe,
                Err(error) => {
                    tracing::debug!(error = %error, "recette de montage invalide");
                    return Err("La recette de montage est invalide.");
                }
            }
        }
        Some(_) => return Err("La recette de montage doit être un objet."),
        None => return Err("La recette de montage est requise."),
    };
    Ok(ComposeRequest {
        title,
        sources,
        recipe,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::path::PathBuf;

    use lc_media::compose::{ComposeClip, ComposeTrack};
    use lc_media::edit::EditRecipe;
    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    /// One case of the JS/Rust montage contract, read by
    /// `apps/lc-overlay/dev/tests/montage-contract.test.mjs` too.
    const MONTAGE_CONTRACT: &str =
        include_str!("../../../../../crates/lc-media/tests/fixtures/montage-contract.json");

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct MontageContractCase {
        name: String,
        sources: Vec<MontageContractSource>,
        clips: Vec<MontageContractClip>,
        accepted: bool,
        /// Expected duration, only written for an accepted case.
        #[serde(default)]
        duration_sec: Option<f64>,
        /// Normalized mix asked by the editor (default `false`).
        #[serde(default)]
        normalize: bool,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct MontageContractSource {
        kind: MediaKind,
        duration_sec: f64,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct MontageContractClip {
        source: usize,
        track: ComposeTrack,
        layer: u32,
        start_sec: f64,
        in_sec: f64,
        out_sec: f64,
        #[serde(default = "normal_speed")]
        speed: f64,
        #[serde(default)]
        edit: Option<EditRecipe>,
    }

    fn normal_speed() -> f64 {
        1.0
    }

    impl MontageContractClip {
        fn to_clip(&self) -> ComposeClip {
            ComposeClip {
                source: self.source,
                track: self.track,
                layer: self.layer,
                start_sec: self.start_sec,
                in_sec: self.in_sec,
                out_sec: self.out_sec,
                speed: self.speed,
                edit: self.edit.clone(),
                ..ComposeClip::default()
            }
        }
    }

    #[test]
    fn an_unknown_video_size_is_assumed_until_the_probe() {
        let assumed = (Some(1280), Some(720));
        assert_eq!(early_size(MediaKind::Video, None, None), assumed);
        assert_eq!(early_size(MediaKind::Video, Some(640), None), assumed);
        assert_eq!(early_size(MediaKind::Video, None, Some(480)), assumed);
        assert_eq!(
            early_size(MediaKind::Video, Some(640), Some(480)),
            (Some(640), Some(480))
        );
        assert_eq!(early_size(MediaKind::Audio, None, None), (None, None));
        assert_eq!(
            early_size(MediaKind::Image, Some(64), None),
            (Some(64), None)
        );
    }

    /// A source the early check can only plan when the stored duration is known.
    fn early_video() -> ComposeSource {
        ComposeSource {
            path: PathBuf::from("source.mp4"),
            kind: MediaKind::Video,
            duration_sec: UNKNOWN_DURATION_SEC,
            width: Some(480),
            height: Some(360),
            has_audio: true,
        }
    }

    fn early_edit(source: &ComposeSource) -> EarlyEditSource {
        EarlyEditSource {
            source: EditSource {
                kind: source.kind,
                duration_sec: source.duration_sec,
                has_audio: source.has_audio,
                width: source.width,
                height: source.height,
            },
            known_duration: false,
        }
    }

    #[test]
    fn an_unplannable_edit_is_left_for_the_render_and_the_recipe_still_validates() {
        // The first edit is a GIF of a source whose duration is unknown: the
        // early plan refuses it (the unknown duration passes the 60 s limit) and
        // the render will decide. The recipe must still validate: the second
        // clip is measured against its own projected source. The projection
        // appends one input per edited clip while the render deduplicates
        // identical edits, so the projected indices may differ from the
        // render's; `plan` only measures each clip against its own source, so
        // validation is unaffected.
        let recipe: ComposeRecipe = serde_json::from_value(json!({
            "clips": [
                {"source": 0, "track": "video", "startSec": 0.0, "inSec": 0.0, "outSec": 2.0, "edit": {"output": "gif"}},
                {"source": 1, "track": "video", "startSec": 2.0, "inSec": 0.0, "outSec": 2.0, "edit": {"speed": 2.0}}
            ]
        }))
        .unwrap();
        let sources = [early_video(), early_video()];
        let edit_sources = [early_edit(&sources[0]), early_edit(&sources[1])];

        let (projected, planned_sources) =
            project_edited_clips(&recipe, &sources, &edit_sources).unwrap();

        assert_eq!(
            projected.clips[0].source, 0,
            "la modification impossible garde sa source d'origine"
        );
        // The second edit is planned and projected: it must point at its own
        // rendered source, whose duration is the whole unknown source at speed
        // 2 (86400 s / 2), and its own 2 s range must project to 1 s there.
        let following = &projected.clips[1];
        let following_source = planned_sources
            .get(following.source)
            .expect("l'indice projeté du second clip atteint une source");
        assert_eq!(
            following_source.duration_sec,
            UNKNOWN_DURATION_SEC / 2.0,
            "le second clip édité pointe sur la source rendue par sa recette"
        );
        assert!(
            (following.out_sec - following.in_sec - 1.0).abs() < 1e-9,
            "le second clip édité garde sa propre durée projetée (2 s à vitesse 2)"
        );
        let plan = projected.plan(&planned_sources, u32::MAX);
        assert!(
            plan.is_ok(),
            "la recette reste valide malgré la modification non planifiable : {plan:?}"
        );
    }

    #[test]
    fn a_recipe_with_sources_is_accepted() {
        let request = parse_request(json!({
            "title": "  Montage  ",
            "sources": ["0198a0d2-0000-7000-8000-000000000000"],
            "recipe": {"clips": [{"source": 0, "inSec": 0, "outSec": 2}]}
        }))
        .unwrap();
        assert_eq!(request.title.as_deref(), Some("Montage"));
        assert_eq!(request.sources.len(), 1);
        assert_eq!(request.recipe.clips.len(), 1);
        assert!(!request.recipe.normalize, "absent : pas de normalisation");
    }

    #[test]
    fn a_recipe_may_ask_for_a_normalized_mix_that_survives_the_edit_projection() {
        let request = parse_request(json!({
            "sources": ["0198a0d2-0000-7000-8000-000000000000"],
            "recipe": {
                "clips": [{"source": 0, "track": "audio", "outSec": 2, "edit": {"speed": 2.0}}],
                "normalize": true
            }
        }))
        .unwrap();
        assert!(request.recipe.normalize);
        let sources = [ComposeSource {
            path: PathBuf::from("micro.mp3"),
            kind: MediaKind::Audio,
            duration_sec: 10.0,
            width: None,
            height: None,
            has_audio: true,
        }];
        let edit_sources = [EarlyEditSource {
            source: EditSource {
                kind: MediaKind::Audio,
                duration_sec: 10.0,
                has_audio: true,
                width: None,
                height: None,
            },
            known_duration: true,
        }];
        let (projected, planned_sources) =
            project_edited_clips(&request.recipe, &sources, &edit_sources).expect("projection");
        assert!(projected.normalize, "la projection garde la demande");
        let plan = projected.plan(&planned_sources, 1080).expect("plan");
        assert!(plan.normalize);
    }

    #[test]
    fn sources_and_recipe_are_required() {
        for (body, message) in [
            (json!([]), "Un objet JSON est attendu."),
            (json!({"recipe": {}}), "Le paramètre sources est requis."),
            (
                json!({"sources": [], "recipe": {}}),
                "Le montage doit référencer au moins un média.",
            ),
            (
                json!({"sources": [3], "recipe": {}}),
                "Chaque source doit être l’identifiant d’un média.",
            ),
            (
                json!({"sources": "abc", "recipe": {}}),
                "Le paramètre sources doit être une liste.",
            ),
            (
                json!({"sources": ["x"]}),
                "La recette de montage est requise.",
            ),
            (
                json!({"sources": ["x"], "recipe": 3}),
                "La recette de montage doit être un objet.",
            ),
            (
                json!({"sources": ["x"], "recipe": {}, "title": 3}),
                "Le titre doit être une chaîne de caractères.",
            ),
            (
                json!({"sources": ["x"], "recipe": {"clips": "nope"}}),
                "La recette de montage est invalide.",
            ),
        ] {
            assert_eq!(parse_request(body).err().unwrap(), message);
        }
    }

    #[test]
    fn too_many_sources_are_refused() {
        let sources: Vec<String> = (0..=MAX_CLIPS)
            .map(|index| format!("item-{index}"))
            .collect();
        let error = parse_request(json!({"sources": sources, "recipe": {}}))
            .err()
            .unwrap();
        assert!(error.contains("trop de médias"));
    }

    #[test]
    fn a_blank_title_falls_back_to_the_default() {
        let request = parse_request(json!({
            "title": "   ",
            "sources": ["x"],
            "recipe": {}
        }))
        .unwrap();
        assert_eq!(request.title, None);
    }

    #[test]
    fn default_title_uses_the_first_source_title() {
        assert_eq!(default_title(None), "Montage");
        assert_eq!(default_title(Some("   ")), "Montage");
        assert_eq!(default_title(Some("  Chute  ")), "Montage – Chute");
        // A long title is cut to the room the prefix leaves.
        let title = default_title(Some(&"x".repeat(TITLE_MAX_CHARS)));
        assert_eq!(title.chars().count(), TITLE_MAX_CHARS);
        assert!(title.starts_with("Montage – x"));
    }

    #[test]
    fn the_montage_contract_fixture_matches_the_server_plan() {
        let cases: Vec<MontageContractCase> =
            serde_json::from_str(MONTAGE_CONTRACT).expect("contrat de montage");
        assert!(
            cases.len() >= 14,
            "le contrat doit couvrir au moins 14 cas, il en a {}",
            cases.len()
        );

        for case in cases {
            // The stored durations are known, like an item already on the
            // board: an edit that cannot be planned is an error, not a clip
            // left to the later probe.
            let sources: Vec<ComposeSource> = case
                .sources
                .iter()
                .enumerate()
                .map(|(index, source)| ComposeSource {
                    path: PathBuf::from(format!("contract-{index}.mp4")),
                    kind: source.kind,
                    duration_sec: source.duration_sec,
                    width: source.width,
                    height: source.height,
                    has_audio: true,
                })
                .collect();
            let edit_sources: Vec<EarlyEditSource> = sources
                .iter()
                .map(|source| EarlyEditSource {
                    source: EditSource {
                        kind: source.kind,
                        duration_sec: source.duration_sec,
                        has_audio: source.has_audio,
                        width: source.width,
                        height: source.height,
                    },
                    known_duration: true,
                })
                .collect();
            let recipe = ComposeRecipe {
                clips: case
                    .clips
                    .iter()
                    .map(MontageContractClip::to_clip)
                    .collect(),
                normalize: case.normalize,
            };
            // The edited clips go through the projection the real route uses,
            // then the plan checks what the render will measure.
            let planned = project_edited_clips(&recipe, &sources, &edit_sources)
                .and_then(|(projected, planned_sources)| projected.plan(&planned_sources, 1080));
            match (case.accepted, planned) {
                (true, Ok(plan)) => {
                    let expected = case
                        .duration_sec
                        .unwrap_or_else(|| panic!("cas « {} » sans durée attendue", case.name));
                    assert!(
                        (plan.duration_sec - expected).abs() <= 1e-3,
                        "cas « {} » : durée {} au lieu de {expected}",
                        case.name,
                        plan.duration_sec
                    );
                    // Every source has sound here: the mix is leveled exactly
                    // when the editor asked for it.
                    assert_eq!(plan.normalize, case.normalize, "cas « {} »", case.name);
                }
                (true, Err(message)) => {
                    panic!("cas « {} » refusé : {message}", case.name);
                }
                (false, Err(_)) => {}
                (false, Ok(plan)) => {
                    panic!(
                        "cas « {} » accepté avec une durée de {} s",
                        case.name, plan.duration_sec
                    );
                }
            }
        }
    }
}
