//! Detached background ingestion used by the media-board write routes (link,
//! upload, edit).
//!
//! The handlers validate the request and register an ingestion in
//! [`crate::ingestions::IngestionRegistry`]; this module owns the Tokio task that
//! performs the download/transcode, inserts the item through
//! [`super::media_board::complete_board_item`], updates the registry and notifies
//! the requesting overlay client (`media.ingestion`) plus the guild
//! (`board.changed`).
//!
//! The task holds no reference to the HTTP connection: dropping the client
//! request (proxy timeout, closed tab) never cancels the work.
//!
//! A `playOnce` ingestion ([`BoardTarget::PlayOnce`]) skips the board entirely:
//! the ready asset becomes a playback job for the guild's overlays (the same
//! creation as `http/ingest/submit.rs` without `saveToBoard`), the registry
//! keeps the `jobId` and only the requesting client is notified — no
//! `board.changed`, since no item was added.
//!
//! An upload may already play when its ingestion starts: see
//! [`super::media_upload_stream`].

use std::path::{Path, PathBuf};

use lc_domain::entities::{MediaAsset, PlaybackJob};
use lc_domain::enums::JobSource;
use lc_domain::{GuildId, MediaAssetId, MediaBoardItemId, MediaKind};
use lc_media::acquire::BorrowedFile;
use lc_media::compose::ComposeRecipe;
use lc_media::edit::EditRecipe;
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::source::{is_upload_url, MediaSource};
use lc_protocol::{
    BoardChange, BoardChangedPayload, MediaIngestionError, MediaIngestionPayload, ServerMessage,
    MAX_MEDIA_TEXT_CHARS,
};

use tokio::task::JoinHandle;

use crate::app::AppState;
use crate::media::assets;
use crate::media::errors::MediaServiceError;
use crate::media::hook;
use crate::media::jobs::{self, JobSpec};
use crate::media::normalizing::NormalizedOutcome;
use crate::media::progressive::{
    FinalizeInputs, ProgressiveSource, ProgressiveStart, ProgressiveWaiter, WaitingItem,
};
use crate::media::quotas;
use crate::media::service::MediaService;

use super::auth::AuthedOverlayClient;
use super::media_board::{
    complete_board_item_with_offset, delete_item_and_release, media_service_failure,
    released_expiry, replace_board_item_media, CompletedBoardItem, IngestionFailure, ItemTitle,
};
use super::media_upload::upload_service_failure;
use super::media_upload_stream::{
    ingest_upload, settle_sent_play, upload_play, UploadPlay, UploadedFile,
};

/// Where an ingested media goes on the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BoardTarget {
    /// A new board item (or the existing one already holding this media).
    NewItem,
    /// The media of this existing item is replaced; the item keeps its id,
    /// title, message, author, date, favorites and picture.
    Replace(MediaBoardItemId),
    /// No board item: the media is played once on the guild's overlays.
    /// `display_duration_sec` is the display time requested with the play
    /// (1..=600 s); it is ignored unless the ready asset is an image.
    PlayOnce { display_duration_sec: Option<i64> },
}

/// The ingestion sources accepted by the board.
pub(super) enum IngestionInput {
    /// Remote source from `POST /overlay/media-board/items`.
    Link {
        /// Source URL confirmed by the synchronous validation.
        url: String,
        /// Ignore the media cache and ingest again.
        force_refresh: bool,
    },
    /// Raw file fully received through `/overlay/media-board/uploads`.
    Upload {
        /// The received file.
        file: UploadedFile,
        /// Watcher that may already play it.
        watcher: Option<JoinHandle<UploadPlay>>,
    },
    /// An upload already known to the guild: no bytes are received, the cached
    /// asset is attached to the target.
    Cached {
        /// Upload cache key (`upload:sha256:<hex>`) proven by the lookup.
        source_hash: String,
    },
    /// Edit of a stored media from `POST /overlay/media-board/items/{id}/edit`.
    Edit {
        /// Stored file of the edited asset (already confined to the storage).
        source_path: PathBuf,
        /// Kind of the edited asset.
        kind: MediaKind,
        /// Recipe, already validated against the asset's stored duration.
        recipe: Box<EditRecipe>,
        /// Name of the result, without extension (shown as its source).
        filename_stem: String,
    },
    /// Montage from `POST /overlay/media-board/compose`: several stored files
    /// of the guild placed on a video and an audio track.
    Compose {
        /// Stored files of the referenced items, already confined to the
        /// storage, in the order of the recipe's source indices.
        inputs: Vec<(PathBuf, MediaKind)>,
        /// Montage recipe, validated again against the probed files.
        recipe: Box<ComposeRecipe>,
        /// Name of the result, without extension.
        filename_stem: String,
        /// Temporary files used only by this montage, deleted after the render
        /// or when the ingestion never starts.
        cleanup: super::media_upload::TempMontageSources,
    },
}

/// Spawns the detached ingestion task.
///
/// `message` is the text carried by the ingestion: the caption of a
/// [`BoardTarget::PlayOnce`] play, or the hand-written board message copied by
/// an edit's new item ([`BoardTarget::NewItem`]). Uploads and links pass `None`
/// for a board add: a text sent with a media is never stored on the board.
///
/// The caller has already reserved an entry in `state.ingestions`; the task is
/// responsible for completing it in every path. A panic inside the task is
/// reported as `internal_error`: otherwise the entry would stay `processing`
/// and hold one of the client's slots until the server restarts.
pub(super) fn spawn_ingestion(
    state: AppState,
    auth: AuthedOverlayClient,
    ingestion_id: String,
    input: IngestionInput,
    target: BoardTarget,
    title: Option<String>,
    message: Option<String>,
) {
    let task = tokio::spawn(run_ingestion(
        state.clone(),
        auth.clone(),
        ingestion_id.clone(),
        input,
        target,
        title,
        message,
    ));
    tokio::spawn(async move {
        if let Err(join_error) = task.await {
            tracing::error!(
                error = %join_error,
                ingestion_id = %ingestion_id,
                "tâche d'ingestion média interrompue"
            );
            finish_failure(
                &state,
                &auth,
                &ingestion_id,
                IngestionFailure {
                    code: "internal_error",
                    message: None,
                },
            );
        }
    });
}

/// Runs one ingestion and publishes its result.
/// Start offset carried by the submitted link (`?t=27`, `#t=1m30s`, …).
/// Uploads and cached edits have no URL and therefore no default offset.
fn source_offset_cs(input: &IngestionInput) -> Option<i64> {
    match input {
        IngestionInput::Link { url, .. } => {
            lc_discord::text::media_start_offset_cs(Some(url), None)
        }
        _ => None,
    }
}

async fn run_ingestion(
    state: AppState,
    auth: AuthedOverlayClient,
    ingestion_id: String,
    input: IngestionInput,
    target: BoardTarget,
    title: Option<String>,
    message: Option<String>,
) {
    let started = std::time::Instant::now();
    let target_label = match &target {
        BoardTarget::NewItem => "new_item",
        BoardTarget::Replace(_) => "replace",
        BoardTarget::PlayOnce { .. } => "play_once",
    };
    let service = match MediaService::for_state(&state) {
        Ok(service) => service,
        Err(service_error) => {
            finish_failure(
                &state,
                &auth,
                &ingestion_id,
                media_service_failure(&service_error),
            );
            return;
        }
    };

    let source_offset_cs = source_offset_cs(&input);
    // Temporary montage files stay alive until the whole ingestion succeeded:
    // a failed render (or a board insertion error) gives its sources back to the
    // registry so the client's retry of the same compose request finds them.
    let mut compose_cleanup: Option<super::media_upload::TempMontageSources> = None;

    // Un lien direct MP4 peut commencer à diffuser avant la fin du
    // téléchargement : l'item (ou le job play-once) est créé tout de suite et
    // l'overlay lit les octets au fil de l'eau (voir `media::progressive`).
    // Une source qui ne s'y prête pas retombe silencieusement sur l'ingestion
    // complète.
    let ingested = match input {
        IngestionInput::Link { url, force_refresh } => {
            let streamable = !force_refresh
                && matches!(target, BoardTarget::NewItem | BoardTarget::PlayOnce { .. });
            if streamable {
                match state
                    .progressive
                    .start(&service, &url, auth.guild_id(), state.clock.now())
                    .await
                {
                    Ok(start) => Ok(Ingested::from(start)),
                    Err(error) => {
                        tracing::debug!(
                            error = %error,
                            url = %url,
                            "flux progressif indisponible : ingestion classique"
                        );
                        service
                            .ingest(Some(&url), None, false)
                            .await
                            .map(Ingested::ready)
                            .map_err(|service_error| media_service_failure(&service_error))
                    }
                }
            } else {
                service
                    .ingest(Some(&url), None, force_refresh)
                    .await
                    .map(Ingested::ready)
                    .map_err(|service_error| media_service_failure(&service_error))
            }
        }
        IngestionInput::Upload { file, watcher } => {
            let streamable = match upload_play(watcher).await {
                UploadPlay::Sent(sent) if sent.is_alive(&service).await => {
                    let completed = settle_sent_play(&state, &auth, &service, file, *sent).await;
                    report_success(&state, &auth, &ingestion_id, &completed);
                    log_processed(&ingestion_id, target_label, started);
                    return;
                }
                UploadPlay::Sent(_) => false,
                UploadPlay::NotSent { streamable } => streamable,
            };
            ingest_upload(&state, &auth, &service, file, streamable).await
        }
        IngestionInput::Cached { source_hash } => match service.cached_upload(&source_hash).await {
            Ok(Some(asset)) => Ok(Ingested::ready(asset)),
            Ok(None) => Err(IngestionFailure {
                code: "cache_miss",
                message: None,
            }),
            Err(service_error) => Err(upload_service_failure(&service_error)),
        },
        IngestionInput::Edit {
            source_path,
            kind,
            recipe,
            filename_stem,
        } => service
            .ingest_edit(&source_path, kind, &recipe, &filename_stem)
            .await
            .map(Ingested::ready)
            .map_err(|service_error| media_service_failure(&service_error)),
        IngestionInput::Compose {
            inputs,
            recipe,
            filename_stem,
            cleanup,
        } => {
            compose_cleanup = Some(cleanup);
            service
                .ingest_compose(&inputs, &recipe, &filename_stem)
                .await
                .map(Ingested::ready)
                .map_err(|service_error| media_service_failure(&service_error))
        }
    };

    let stream = ingested.as_ref().ok().and_then(|ingested| ingested.stream);
    let completed = match ingested {
        Ok(ingested) => {
            let delivery = Delivery {
                target,
                title,
                message,
                source_offset_cs,
            };
            deliver(&state, &auth, &service, ingested.asset, delivery).await
        }
        Err(failure) => Err(failure),
    };

    // Un item créé par un flux progressif doit disparaître si la normalisation
    // échoue : son identifiant est retenu avant que `completed` soit consommé.
    let delivered = completed
        .as_ref()
        .ok()
        .map(CompletedIngestion::waiting_item);
    match completed {
        Ok(completed) => {
            // The media is where it goes: the temporary sources are no longer
            // needed.
            if let Some(cleanup) = compose_cleanup.take() {
                cleanup.finish();
            }
            report_success(&state, &auth, &ingestion_id, &completed);
            if let CompletedIngestion::BoardItem(item) = &completed {
                announce_board_item(&state, &auth, item);
            }
        }
        Err(failure) => {
            // Back in the registry before the failure is announced: the
            // client's retry of the same compose request must find them.
            drop(compose_cleanup);
            finish_failure(&state, &auth, &ingestion_id, failure);
        }
    }
    if let Some(stream) = stream {
        match delivered {
            Some(item) => follow_stream(&state, auth.guild_id(), stream, item).await,
            None => leave_stream(&state, stream).await,
        }
    }
    log_processed(&ingestion_id, target_label, started);
}

/// Ce que protège ce log : la latence perçue est celle de la requête complète
/// (résolution, téléchargement, normalisation, écriture du board ou du job,
/// envoi du message), pas seulement celle du pipeline média.
fn log_processed(ingestion_id: &str, target: &'static str, started: std::time::Instant) {
    tracing::info!(
        ingestion_id = %ingestion_id,
        target,
        elapsed_ms = crate::media::service::elapsed_ms(started),
        "ingestion : requête traitée"
    );
}

/// A media to put where it goes, and its stream if it is still running.
pub(crate) struct Ingested {
    pub(crate) asset: MediaAsset,
    pub(crate) stream: Option<RunningStream>,
}

impl Ingested {
    /// A media completely ingested.
    pub(super) fn ready(asset: MediaAsset) -> Self {
        Self {
            asset,
            stream: None,
        }
    }
}

impl From<ProgressiveStart> for Ingested {
    fn from(start: ProgressiveStart) -> Self {
        let (asset, owned) = match start {
            ProgressiveStart::Cached(asset) => return Self::ready(asset),
            ProgressiveStart::Streaming { asset, .. } => (asset, true),
            ProgressiveStart::Joined { asset } => (asset, false),
        };
        let stream = RunningStream {
            asset_id: asset.id,
            owned,
        };
        Self {
            asset,
            stream: Some(stream),
        }
    }
}

/// A stream that an ingestion started or joined.
#[derive(Clone, Copy)]
pub(crate) struct RunningStream {
    pub(super) asset_id: MediaAssetId,
    /// Seul le `start` qui a ouvert le flux doit lancer sa tâche de fin : un
    /// second ajout rejoint le même flux et se contente d'y accrocher son item.
    pub(super) owned: bool,
}

/// Makes `item` wait for the end of a stream, and starts that end once the
/// owner of the stream put its media where it goes.
///
/// Le flux se termine hors de la requête : l'overlay joue déjà, la
/// normalisation complète suit et mettra l'asset `READY`. Chaque item créé (y
/// compris sur un flux déjà ouvert par un autre ajout) rejoint les waiters avant
/// le lancement de la fin.
pub(crate) async fn follow_stream(
    state: &AppState,
    guild_id: &GuildId,
    stream: RunningStream,
    item: Option<WaitingItem>,
) {
    let registered = state
        .progressive
        .register_waiter(&stream.asset_id, guild_id, item)
        .await;
    if !registered {
        // Le flux a fini entre le `start` et l'item : son statut dit s'il faut
        // rafraîchir la carte ou la retirer.
        settle_without_stream(state, guild_id, stream.asset_id, item).await;
    } else if stream.owned {
        spawn_progressive_finish(state.clone(), stream.asset_id);
    }
}

/// Nothing was created by this ingestion. Others may have joined its stream:
/// the download is fine, their cards live.
pub(crate) async fn leave_stream(state: &AppState, stream: RunningStream) {
    if !stream.owned {
        return;
    }
    if state.progressive.give_up_if_alone(&stream.asset_id).await {
        abandon_progressive(state, stream.asset_id).await;
    } else {
        spawn_progressive_finish(state.clone(), stream.asset_id);
    }
}

/// Where an ingested media goes, and with what.
pub(super) struct Delivery {
    pub(super) target: BoardTarget,
    pub(super) title: Option<String>,
    /// See [`spawn_ingestion`].
    pub(super) message: Option<String>,
    pub(super) source_offset_cs: Option<i64>,
}

/// Puts an ingested media where it goes.
pub(super) async fn deliver(
    state: &AppState,
    auth: &AuthedOverlayClient,
    service: &MediaService,
    asset: MediaAsset,
    delivery: Delivery,
) -> Result<CompletedIngestion, IngestionFailure> {
    let db = service.db();
    // The item is dated when it reaches the board, not when it was requested:
    // a long conversion must not land below the media added in the meantime.
    let now = state.clock.now();
    match delivery.target {
        BoardTarget::NewItem => complete_board_item_with_offset(
            state,
            auth,
            db,
            asset,
            // An empty title falls back to the asset's source title.
            ItemTitle::Requested(delivery.title),
            delivery.message,
            delivery.source_offset_cs,
            now,
        )
        .await
        .map(CompletedIngestion::BoardItem),
        BoardTarget::Replace(item_id) => {
            replace_board_item_media(state, auth, db, item_id, asset, now)
                .await
                .map(CompletedIngestion::BoardItem)
        }
        BoardTarget::PlayOnce {
            display_duration_sec,
        } => complete_play_once(
            state,
            auth,
            db,
            asset,
            delivery.message,
            display_duration_sec,
            delivery.source_offset_cs,
            now,
        )
        .await
        .map(CompletedIngestion::PlaybackJob),
    }
}

/// Business outcome of a completed ingestion.
#[derive(Debug)]
pub(super) enum CompletedIngestion {
    /// The media reached the board (new, deduplicated or replaced item).
    BoardItem(CompletedBoardItem),
    /// The media became a playback job without any board item (play once).
    PlaybackJob(PlaybackJob),
}

impl CompletedIngestion {
    /// The card that waits for the end of a stream, if there is one.
    pub(super) fn waiting_item(&self) -> Option<WaitingItem> {
        match self {
            Self::BoardItem(completed) => Some(completed.waiting_item()),
            Self::PlaybackJob(_) => None,
        }
    }
}

/// Author shown with a play-once job: the overlay member's live profile, else
/// the client's default author (same rule as a board playback request).
fn play_once_author(auth: &AuthedOverlayClient) -> (Option<String>, Option<String>) {
    match &auth.member {
        Some(member) => (Some(member.display_name.clone()), member.avatar.clone()),
        None => (
            auth.client.default_author_name.clone(),
            auth.client.default_author_image.clone(),
        ),
    }
}

/// Creates the playback job of a play-once ingestion (no board item).
///
/// Mirrors `http/ingest/submit.rs` when `saveToBoard` is false: the ready asset
/// becomes a `PENDING` job for the guild — no quota check, no pinning — the
/// message is shown with it, the overlay member is the author, and the realtime
/// hook is notified so the playback engine picks the job up at once.
///
/// `display_duration_sec` is the display time chosen with the play. It only
/// applies to an image: a video or an audio keeps its own length (and
/// [`jobs::resolve_duration`] ignores it for them anyway).
async fn complete_play_once(
    state: &AppState,
    auth: &AuthedOverlayClient,
    db: &lc_db::Db,
    asset: MediaAsset,
    message: Option<String>,
    display_duration_sec: Option<i64>,
    start_offset_cs: Option<i64>,
    now: time::UtcDateTime,
) -> Result<PlaybackJob, IngestionFailure> {
    let (author_name, author_image) = play_once_author(auth);
    let text = message
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.chars().take(MAX_MEDIA_TEXT_CHARS).collect::<String>());
    let duration_sec = display_duration_sec.filter(|_| asset.kind == MediaKind::Image);
    let spec = JobSpec {
        guild_id: auth.guild_id().clone(),
        media: Some(&asset),
        text: text.as_deref(),
        show_text: text.is_some(),
        author_name: author_name.as_deref(),
        author_image: author_image.as_deref(),
        duration_sec,
        start_offset_cs: start_offset_cs
            .filter(|centiseconds| *centiseconds > 0 && asset.kind != MediaKind::Image),
        source: JobSource::Overlay,
        source_label: Some("overlay"),
    };
    match jobs::create_for_ingest(db, state.runtime().default_duration(), spec, now).await {
        Ok(job) => {
            hook::notify_ingested(&job).await;
            Ok(job)
        }
        Err(service_error) => Err(media_service_failure(&service_error)),
    }
}

/// Reports a successful ingestion to the client that asked for it.
fn report_success(
    state: &AppState,
    auth: &AuthedOverlayClient,
    ingestion_id: &str,
    completed: &CompletedIngestion,
) {
    match completed {
        CompletedIngestion::BoardItem(item) => report_board_item(state, auth, ingestion_id, item),
        CompletedIngestion::PlaybackJob(job) => report_play_once(state, auth, ingestion_id, job),
    }
}

/// Updates the registry and sends `media.ingestion` with the board item.
fn report_board_item(
    state: &AppState,
    auth: &AuthedOverlayClient,
    ingestion_id: &str,
    completed: &CompletedBoardItem,
) {
    let item_id = completed.item.id.to_canonical();
    state.ingestions.complete_success(
        ingestion_id,
        completed.created,
        item_id.clone(),
        state.clock.now(),
    );

    let payload = MediaIngestionPayload {
        ingestion_id: ingestion_id.to_owned(),
        ok: true,
        created: Some(completed.created),
        item_id: Some(item_id),
        job_id: None,
        error: None,
    };
    state.admin_hub.send_to_client(
        &auth.client.id.as_uuid(),
        ServerMessage::MediaIngestion(payload),
    );
}

/// Tells the guild about a board item: `added` for a new item, `updated` for a
/// replaced media, nothing for an item that was already there.
pub(super) fn announce_board_item(
    state: &AppState,
    auth: &AuthedOverlayClient,
    completed: &CompletedBoardItem,
) {
    let change = if completed.created {
        BoardChange::Added
    } else if completed.replaced {
        BoardChange::Updated
    } else {
        return;
    };
    notify_board(state, auth.guild_id(), change, completed.item.id);
}

/// Broadcasts `board.changed` to a guild.
pub(super) fn notify_board(
    state: &AppState,
    guild_id: &GuildId,
    change: BoardChange,
    item_id: MediaBoardItemId,
) {
    state.admin_hub.broadcast_to_guild(
        guild_id,
        ServerMessage::BoardChanged(BoardChangedPayload {
            change,
            item_id: item_id.to_canonical(),
        }),
    );
}

/// Updates the registry and sends the `media.ingestion` payload of a
/// play-once, carrying the created job instead of a board item.
///
/// Nothing was added to the board, so no `board.changed` is broadcast.
fn report_play_once(
    state: &AppState,
    auth: &AuthedOverlayClient,
    ingestion_id: &str,
    job: &PlaybackJob,
) {
    let job_id = job.id.to_canonical();
    state
        .ingestions
        .complete_job(ingestion_id, job_id.clone(), state.clock.now());

    let payload = MediaIngestionPayload {
        ingestion_id: ingestion_id.to_owned(),
        ok: true,
        created: Some(false),
        item_id: None,
        job_id: Some(job_id),
        error: None,
    };
    state.admin_hub.send_to_client(
        &auth.client.id.as_uuid(),
        ServerMessage::MediaIngestion(payload),
    );
}

/// Updates the registry and sends the failed `media.ingestion` payload.
fn finish_failure(
    state: &AppState,
    auth: &AuthedOverlayClient,
    ingestion_id: &str,
    failure: IngestionFailure,
) {
    state.ingestions.complete_failure(
        ingestion_id,
        crate::ingestions::IngestionErrorInfo {
            code: failure.code.to_owned(),
            message: failure.message.clone(),
            media_code: None,
        },
        state.clock.now(),
    );

    let payload = MediaIngestionPayload {
        ingestion_id: ingestion_id.to_owned(),
        ok: false,
        created: None,
        item_id: None,
        job_id: None,
        error: Some(MediaIngestionError {
            code: failure.code.to_owned(),
            message: failure.message,
        }),
    };
    state.admin_hub.send_to_client(
        &auth.client.id.as_uuid(),
        ServerMessage::MediaIngestion(payload),
    );
}

/// Where the end of a progressive stream is finalized.
pub(super) enum FinalizeRoute {
    /// The stream produced its own normalized output: store it as is.
    Normalized {
        /// Paths the finalization needs (normalized output and acquisitions).
        inputs: FinalizeInputs,
        /// How the stream decided its level.
        outcome: NormalizedOutcome,
    },
    /// No finalization inputs: normalize the whole spool as before.
    FullIngestion,
}

/// Chooses the end of a stream from what its source exposes.
///
/// Only a source that knows both how its level was decided and which files to
/// finalize takes the no-re-normalization path; a test fake without those
/// inputs takes the full ingestion.
pub(super) fn finalize_route(source: &dyn ProgressiveSource) -> FinalizeRoute {
    match (source.finalize_inputs(), source.outcome()) {
        (Some(inputs), Some(outcome)) => FinalizeRoute::Normalized { inputs, outcome },
        _ => FinalizeRoute::FullIngestion,
    }
}

/// Finishes a progressive stream outside the add request.
///
/// The normalized output is finalized into the cache without a second
/// normalization: a `faststart` remux for an exact level, or the audio
/// re-rendered at the exact level measured over the whole track for an
/// estimated one. Once finalized the asset becomes `READY`, every item waiting
/// on this stream receives `board.changed updated` (cover and cache), unless it
/// puts its board over quota; on failure the asset becomes `FAILED` and the
/// items are removed so no dead card remains.
///
/// A normalized stream (source
/// [`NormalizingSource`](crate::media::normalizing::NormalizingSource)) is not
/// run through the full pipeline again: [`MediaService::finalize_progressive`]
/// stores its files as they are. A source that exposes no finalization inputs
/// (a test fake) keeps the full spool normalization through
/// [`MediaService::finish_progressive`].
///
/// The stream stays in the registry during and after finalization: the bodies
/// already open keep the same spool bytes (a new request reads the final file),
/// and the entry goes after the idle delay (see
/// [`retire_when_idle`](crate::media::progressive::ProgressiveRegistry::retire_when_idle)).
fn spawn_progressive_finish(state: AppState, asset_id: MediaAssetId) {
    tokio::spawn(async move {
        let Some(source) = state.progressive.source(&asset_id).await else {
            return;
        };
        let spool = source.spool_path().to_path_buf();
        let content_type = source.head().content_type.clone();
        // The title is found while the media plays: it never delays the stream.
        let title_task = tokio::spawn(title_progressive_stream(state.clone(), asset_id));
        let finished = source.finish().await;
        // Read the finalization inputs while the clone still exists: the
        // registry keeps the source, so its spool survives, but the paths are
        // only exposed by the source itself.
        let route = match &finished {
            Ok(_) => finalize_route(source.as_ref()),
            Err(_) => FinalizeRoute::FullIngestion,
        };
        // A failed stream of an upload received whole can still convert its file.
        let upload = source.whole_upload();
        // Le clone du registre doit être le dernier avant l'attente de retrait :
        // sans ce drop, `retire_when_idle` ne verrait jamais `strong_count == 1`.
        drop(source);

        let finalized =
            match finalize_stream(&state, asset_id, finished, route, &spool, &content_type).await {
                Err(error) => convert_upload(&state, asset_id, upload, &content_type, error).await,
                finalized => finalized,
            };
        match finalized {
            Ok((service, asset)) => {
                tracing::info!(asset_id = %asset.id, "ingestion : flux progressif prêt");
                let waiters = state.progressive.finish_waiters(&asset_id).await;
                let kept = settle_ready_items(&state, &service, &asset, waiters).await;
                // A title found after the end of the stream, whose waiting list
                // is closed.
                let late_title = async {
                    if let Ok(Some(title)) = title_task.await {
                        let titled =
                            title_waiting_items(service.db(), asset_id, &kept, &title).await;
                        notify_progressive_ready(&state, &titled);
                    }
                };
                // B1 : le spool n'est libéré qu'une fois plus aucun lecteur ne
                // le tient et que le délai d'inactivité est passé.
                let retired = state.progressive.retire_when_idle(
                    &asset_id,
                    crate::media::progressive::PROGRESSIVE_DRAIN_IDLE,
                    crate::media::progressive::PROGRESSIVE_DRAIN_POLL,
                );
                tokio::join!(late_title, retired);
            }
            Err(failure) => fail_progressive_stream(&state, asset_id, &failure).await,
        }
    });
}

/// Ends a stream: its output goes into the cache, or the error says why not.
async fn finalize_stream(
    state: &AppState,
    asset_id: MediaAssetId,
    finished: MediaResult<u64>,
    route: FinalizeRoute,
    spool: &Path,
    content_type: &str,
) -> Result<(MediaService, MediaAsset), MediaError> {
    if let Err(error) = finished {
        tracing::warn!(error = %error, asset_id = %asset_id, "flux progressif interrompu");
        return Err(error);
    }
    let service = service_after_stream(state, asset_id)?;
    let finalized = match route {
        FinalizeRoute::Normalized { inputs, outcome } => {
            let has_video = content_type.starts_with("video/");
            service
                .finalize_progressive(asset_id, &inputs, &outcome, has_video)
                .await
        }
        FinalizeRoute::FullIngestion => {
            service
                .finish_progressive(asset_id, spool, Some(content_type))
                .await
        }
    };
    match finalized {
        Ok(asset) => Ok((service, asset)),
        Err(error) => Err(stream_failure(
            asset_id,
            &error,
            "normalisation du flux progressif en échec",
        )),
    }
}

/// Converts the upload of a failed stream the ordinary way, into the same row:
/// the cards that show it stay. Gives `error` back when there is no file
/// received whole, or when the stream was ended on purpose (cancelled, stalled,
/// refused): it then left the registry, and its upload goes its own way.
async fn convert_upload(
    state: &AppState,
    asset_id: MediaAssetId,
    upload: Option<BorrowedFile>,
    content_type: &str,
    error: MediaError,
) -> Result<(MediaService, MediaAsset), MediaError> {
    let Some(upload) = upload else {
        return Err(error);
    };
    if !state.progressive.is_active(&asset_id).await {
        return Err(error);
    }
    tracing::warn!(
        error = %error,
        asset_id = %asset_id,
        "flux d'upload en échec : conversion ordinaire du fichier reçu"
    );
    let service = service_after_stream(state, asset_id)?;
    match service
        .finish_progressive(asset_id, upload.file.path(), Some(content_type))
        .await
    {
        Ok(asset) => Ok((service, asset)),
        Err(error) => Err(stream_failure(
            asset_id,
            &error,
            "conversion du fichier d'un flux d'upload en échec",
        )),
    }
}

fn service_after_stream(
    state: &AppState,
    asset_id: MediaAssetId,
) -> Result<MediaService, MediaError> {
    MediaService::for_state(state).map_err(|error| {
        tracing::warn!(
            error = %error,
            asset_id = %asset_id,
            "service média indisponible après le flux"
        );
        MediaError::new(
            MediaErrorCode::TranscodeFailed,
            format!("service média indisponible après le flux : {error}"),
        )
    })
}

/// Logs why the end of a stream failed and gives the error the items get.
fn stream_failure(
    asset_id: MediaAssetId,
    error: &MediaServiceError,
    what: &'static str,
) -> MediaError {
    tracing::warn!(error = %error, asset_id = %asset_id, "{what}");
    error
        .media_error()
        .cloned()
        .unwrap_or_else(|| MediaError::new(MediaErrorCode::TranscodeFailed, error.to_string()))
}

/// Settles the items of a stream whose asset is now `READY`.
///
/// Its size is now known: an item that no longer fits in its board is removed.
/// The others take the title of the link and are announced as updated. Returns
/// them. The media is pinned if a card shows it, one of these or an older one (a
/// pin cannot apply to a `PROCESSING` row).
pub(super) async fn settle_ready_items(
    state: &AppState,
    service: &MediaService,
    asset: &MediaAsset,
    waiters: Vec<ProgressiveWaiter>,
) -> Vec<ProgressiveWaiter> {
    let db = service.db();
    let settling = state.progressive.settling().await;
    for (guild_id, item) in &waiters {
        let Some(item) = item.filter(|item| item.created) else {
            continue;
        };
        match quotas::board_is_over_limit(db, service.config(), guild_id).await {
            Ok(true) => {
                tracing::warn!(
                    asset_id = %asset.id,
                    size_bytes = asset.size_bytes,
                    "board plein à la fin du flux"
                );
                fail_progressive_item(state, guild_id, asset.id, Some(item)).await;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(error = %error, "quota du board illisible à la fin du flux");
            }
        }
    }
    drop(settling);
    if let Err(error) = assets::pin_if_on_board(db, asset.id, state.clock.now()).await {
        tracing::warn!(error = %error, asset_id = %asset.id, "épinglage du flux impossible");
    }
    // A play-once has no card, and a card may be gone: refused just now, or
    // deleted by a member, or given another media, while the stream played.
    let mut kept: Vec<ProgressiveWaiter> = Vec::new();
    for (guild_id, item) in waiters {
        let Some(item) = item else {
            continue;
        };
        match db.media_board().get(item.id).await {
            Ok(Some(shown)) if shown.media_asset_id != asset.id => continue,
            Ok(None) => continue,
            _ => kept.push((guild_id, Some(item))),
        }
    }
    if let Some(title) = asset.source_title.as_deref() {
        title_waiting_items(db, asset.id, &kept, title).await;
    }
    notify_progressive_ready(state, &kept);
    kept
}

/// Finds the title of a streamed link and gives it to its untitled items.
async fn title_progressive_stream(state: AppState, asset_id: MediaAssetId) -> Option<String> {
    let service = MediaService::for_state(&state).ok()?;
    let asset = service.db().media_assets().get(asset_id).await.ok()??;
    // An uploaded file has no page to read a title from.
    if is_upload_url(&asset.source_url) {
        return None;
    }
    let source = MediaSource::from_canonical(&asset.source_url, asset.source_url.clone());
    let title = state.progressive.title(service.config(), &source).await?;
    apply_progressive_title(&state, service.db(), asset_id, &title).await;
    Some(title)
}

/// Records the title of a streamed link and refreshes its untitled items.
pub(super) async fn apply_progressive_title(
    state: &AppState,
    db: &lc_db::Db,
    asset_id: MediaAssetId,
    title: &str,
) {
    if let Err(error) = assets::set_source_title(db, asset_id, title).await {
        tracing::warn!(error = %error, asset_id = %asset_id, "titre du flux non enregistré");
        return;
    }
    let waiters = state.progressive.waiters(&asset_id).await;
    let titled = title_waiting_items(db, asset_id, &waiters, title).await;
    notify_progressive_ready(state, &titled);
}

/// Titles the untitled items of `waiters` that show `asset_id`; returns the ones
/// that changed.
async fn title_waiting_items(
    db: &lc_db::Db,
    asset_id: MediaAssetId,
    waiters: &[ProgressiveWaiter],
    title: &str,
) -> Vec<ProgressiveWaiter> {
    let mut titled = Vec::new();
    for waiter in waiters {
        let Some(item) = waiter.1 else {
            continue;
        };
        match assets::title_untitled_item(db, item.id, asset_id, title).await {
            Ok(true) => titled.push(waiter.clone()),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(error = %error, item_id = %item.id, "titre de l'item non enregistré");
            }
        }
    }
    titled
}

/// Signale à chaque guilde l'item devenu lisible après la normalisation.
fn notify_progressive_ready(state: &AppState, waiters: &[ProgressiveWaiter]) {
    let mut seen: Vec<(String, String)> = Vec::new();
    for (guild_id, item) in waiters {
        let Some(item) = item else {
            // Une lecture unique n'a pas d'item de board à rafraîchir.
            continue;
        };
        let canonical = item.id.to_canonical();
        let key = (guild_id.as_str().to_owned(), canonical.clone());
        // Deux ajouts du même média peuvent retomber sur le même item dédupliqué.
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        state.admin_hub.broadcast_to_guild(
            guild_id,
            ServerMessage::BoardChanged(BoardChangedPayload {
                change: BoardChange::Updated,
                item_id: canonical,
            }),
        );
    }
}

/// Acte l'échec d'un flux : asset `FAILED`, items retirés, spool supprimé.
///
/// B6 : marquer la ligne `FAILED` avant de fermer évite qu'un job de lecture
/// déjà envoyé (l'engine accepte `PROCESSING` pendant le flux) ne soit dépêché
/// vers un média qui n'existe plus.
async fn fail_progressive_stream(state: &AppState, asset_id: MediaAssetId, error: &MediaError) {
    mark_progressive_failed(state, asset_id, error).await;
    let waiters = state.progressive.finish_waiters(&asset_id).await;
    for (guild_id, item) in waiters {
        fail_progressive_item(state, &guild_id, asset_id, item).await;
    }
    state.progressive.close(&asset_id).await;
}

/// Marque l'asset d'un flux en échec, au mieux (le retrait continue ensuite).
async fn mark_progressive_failed(state: &AppState, asset_id: MediaAssetId, error: &MediaError) {
    let service = match MediaService::for_state(state) {
        Ok(service) => service,
        Err(service_error) => {
            tracing::warn!(
                error = %service_error,
                asset_id = %asset_id,
                "service média indisponible : asset progressif laissé PROCESSING"
            );
            return;
        }
    };
    if let Err(db_error) =
        assets::mark_failed(service.db(), asset_id, error, state.clock.now()).await
    {
        tracing::warn!(
            error = %db_error,
            asset_id = %asset_id,
            "marquage FAILED de l'asset progressif impossible"
        );
    }
}

/// Le flux a disparu avant que son item soit enregistré : applique son statut.
async fn settle_without_stream(
    state: &AppState,
    guild_id: &GuildId,
    asset_id: MediaAssetId,
    item: Option<WaitingItem>,
) {
    let Some(item) = item else {
        return;
    };
    let service = match MediaService::for_state(state) {
        Ok(service) => service,
        Err(_) => {
            fail_progressive_item(state, guild_id, asset_id, Some(item)).await;
            return;
        }
    };
    match service.db().media_assets().get(asset_id).await {
        Ok(Some(asset)) if asset.is_ready() => {
            let waiters = vec![(guild_id.clone(), Some(item))];
            settle_ready_items(state, &service, &asset, waiters).await;
        }
        _ => fail_progressive_item(state, guild_id, asset_id, Some(item)).await,
    }
}

/// Abandonne un flux dont le propriétaire n'a pas pu créer son item.
pub(super) async fn abandon_progressive(state: &AppState, asset_id: MediaAssetId) {
    let failure = MediaError::new(
        MediaErrorCode::DownloadFailed,
        "ajout au board impossible après l'ouverture du flux progressif",
    );
    fail_progressive_stream(state, asset_id, &failure).await;
}

/// Retire de la board l'item créé pour un flux dont la fin a échoué.
///
/// A card deleted by a member, or that shows another media by now, is left alone.
async fn fail_progressive_item(
    state: &AppState,
    guild_id: &GuildId,
    asset_id: MediaAssetId,
    item: Option<WaitingItem>,
) {
    let Some(item) = item else {
        return;
    };
    let Ok(service) = MediaService::for_state(state) else {
        return;
    };
    let db = service.db();
    let artwork_asset_id = match db.media_board().get(item.id).await {
        Ok(Some(shown)) if shown.media_asset_id == asset_id => shown.artwork_asset_id,
        Ok(_) => return,
        // The deletion checks the media again.
        Err(error) => {
            tracing::warn!(error = %error, item_id = %item.id, "item d'un flux en échec illisible");
            None
        }
    };
    if !item.created {
        // An older card only shows what became of its media.
        notify_progressive_ready(state, &[(guild_id.clone(), Some(item))]);
        return;
    }
    remove_card(state, db, guild_id, item.id, asset_id, artwork_asset_id).await;
}

/// Removes a card that still shows `asset_id`, and tells its guild.
pub(super) async fn remove_card(
    state: &AppState,
    db: &lc_db::Db,
    guild_id: &GuildId,
    item_id: MediaBoardItemId,
    asset_id: MediaAssetId,
    artwork_asset_id: Option<MediaAssetId>,
) {
    let deleted = delete_item_and_release(
        db,
        item_id,
        guild_id,
        Some(asset_id),
        &[Some(asset_id), artwork_asset_id],
        released_expiry(state),
    )
    .await;
    match deleted {
        Ok(true) => notify_board(state, guild_id, BoardChange::Deleted, item_id),
        Ok(false) => {}
        Err(error) => tracing::warn!(
            error = %error,
            "retrait de l'item de board impossible après un flux"
        ),
    }
}

#[cfg(test)]
mod source_offset_tests {
    use super::*;

    #[test]
    fn link_offsets_are_read_from_the_url() {
        let input = IngestionInput::Link {
            url: "https://youtu.be/_Bmg1f_cS2Y?t=27".to_owned(),
            force_refresh: false,
        };
        assert_eq!(source_offset_cs(&input), Some(2_700));

        let input = IngestionInput::Link {
            url: "https://vimeo.com/76979871#t=1m30s".to_owned(),
            force_refresh: true,
        };
        assert_eq!(source_offset_cs(&input), Some(9_000));
    }

    #[test]
    fn uploads_and_cached_edits_have_no_default_offset() {
        let cached = IngestionInput::Cached {
            source_hash: "upload:sha256:abc".to_owned(),
        };
        assert_eq!(source_offset_cs(&cached), None);
    }
}
