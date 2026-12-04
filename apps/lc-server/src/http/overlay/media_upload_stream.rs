//! Uploads that play while they are received.
//!
//! Opening an upload of a video or a sound also starts a watcher
//! ([`spawn_upload_play`]). It reads the duration in the first bytes, waits for
//! the rule of [`UploadPace`], opens the same normalized stream as a link on the
//! growing file, checks the rule again and sends the play: a board card, or a
//! play-once job. Nothing is opened before the rule passes, so a slow upload
//! never takes the place of a link.
//!
//! The stream runs under a temporary key: the content of the file is only known
//! at `complete`, which gives it its real key ([`settle_sent_play`]). When the
//! file turns out to be known already, the card moves to the known media, or
//! goes away if the board shows that media; what plays is not touched.
//!
//! When nothing was sent, `complete` streams the whole file if it can be read
//! from its start, and takes the ordinary path otherwise ([`ingest_upload`]).
//! Any failure of the stream leaves the uploaded file to the ordinary path.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use lc_domain::{MediaAsset, MediaAssetId, MediaBoardItem, MediaStatus};
use lc_media::acquire::BorrowedFile;
use lc_media::growing::GrowingFile;
use lc_media::source::MediaSource;
use lc_media::upload_pace::UploadPace;
use lc_protocol::BoardChange;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uuid::Uuid;

use crate::app::AppState;
use crate::media::progressive::{ProgressiveStart, WaitingItem};
use crate::media::service::MediaService;

use super::auth::AuthedOverlayClient;
use super::media_board::{replace_board_item_media, CompletedBoardItem, IngestionFailure};
use super::media_ingestion::{
    abandon_progressive, announce_board_item, deliver, follow_stream, notify_board, remove_card,
    BoardTarget, CompletedIngestion, Delivery, Ingested, RunningStream,
};
use super::media_upload::{upload_service_failure, UploadTempDir};

/// Delay between two looks at an upload.
const POLL: Duration = Duration::from_millis(250);

/// An upload to play as soon as possible.
pub(super) struct UploadToPlay {
    pub(super) upload_id: Uuid,
    pub(super) filename: String,
    /// Declared size.
    pub(super) size: u64,
    pub(super) file: GrowingFile,
    pub(super) temp: Arc<UploadTempDir>,
    pub(super) target: BoardTarget,
    pub(super) title: Option<String>,
    /// Caption of a play-once.
    pub(super) play_text: Option<String>,
}

/// What the watcher of an upload did.
pub(super) enum UploadPlay {
    /// The play was sent: the overlays may already show it.
    Sent(Box<SentPlay>),
    /// Nothing was sent; a `streamable` file can still be streamed once it is
    /// complete.
    NotSent { streamable: bool },
}

/// The ordinary path: nothing was sent, and no stream is worth trying.
const ORDINARY: UploadPlay = UploadPlay::NotSent { streamable: false };

/// A play sent before the end of its upload.
pub(super) struct SentPlay {
    asset_id: MediaAssetId,
    completed: CompletedIngestion,
}

impl SentPlay {
    /// Whether the stream still runs, or ended well. A failed one removed its
    /// card: the upload starts over on the ordinary path.
    pub(super) async fn is_alive(&self, service: &MediaService) -> bool {
        match service.db().media_assets().get(self.asset_id).await {
            Ok(Some(asset)) => asset.status != MediaStatus::Failed,
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(error = %error, asset_id = %self.asset_id, "flux d'upload illisible");
                true
            }
        }
    }
}

/// A completely received upload.
pub(super) struct UploadedFile {
    /// Temporary directory, removed with the last reader of the file.
    pub(super) temp: Arc<UploadTempDir>,
    pub(super) file: GrowingFile,
    /// Original filename (already validated).
    pub(super) filename: String,
    /// Content type hint sent by the client, if any.
    pub(super) content_type: Option<String>,
    /// SHA-256 of the received bytes.
    pub(super) content_sha256: String,
    /// Re-run the pipeline instead of reusing the cached asset.
    pub(super) force_refresh: bool,
}

impl UploadedFile {
    fn source(&self) -> MediaSource {
        MediaSource::from_upload(self.filename.as_str(), &self.content_sha256)
    }

    fn input(&self) -> BorrowedFile {
        BorrowedFile {
            file: self.file.clone(),
            owner: Arc::clone(&self.temp) as Arc<_>,
        }
    }
}

/// Starts watching an upload; the handle ends at the latest with its file.
pub(super) fn spawn_upload_play(
    state: AppState,
    auth: AuthedOverlayClient,
    upload: UploadToPlay,
) -> JoinHandle<UploadPlay> {
    tokio::spawn(play_upload(state, auth, upload))
}

/// Result of the watcher of an upload that has one.
pub(super) async fn upload_play(watcher: Option<JoinHandle<UploadPlay>>) -> UploadPlay {
    let Some(watcher) = watcher else {
        return ORDINARY;
    };
    match watcher.await {
        Ok(play) => play,
        Err(error) => {
            tracing::error!(error = %error, "surveillance d'un upload interrompue");
            ORDINARY
        }
    }
}

async fn play_upload(
    state: AppState,
    auth: AuthedOverlayClient,
    upload: UploadToPlay,
) -> UploadPlay {
    let Ok(service) = MediaService::for_state(&state) else {
        return ORDINARY;
    };
    let mut watch = UploadWatch::new(upload.file.clone(), upload.size);
    let probe = state
        .progressive
        .declared_duration(service.config(), &upload.file);
    let duration = tokio::select! {
        duration = watch.during(probe) => duration,
        () = failed(&upload.file) => return ORDINARY,
    };
    let duration_sec = match duration {
        Ok(Some(duration_sec)) => duration_sec,
        // Readable, but the rule needs a duration: played once complete.
        Ok(None) => return UploadPlay::NotSent { streamable: true },
        Err(error) => {
            tracing::debug!(error = %error, "upload illisible depuis son début");
            return ORDINARY;
        }
    };
    if watch.wait_start(duration_sec, None).await != Start::Now {
        return UploadPlay::NotSent { streamable: true };
    }

    let source =
        MediaSource::from_pending_upload(upload.filename.as_str(), &upload.upload_id.to_string());
    let input = BorrowedFile {
        file: upload.file.clone(),
        owner: Arc::clone(&upload.temp) as Arc<_>,
    };
    let opening =
        state
            .progressive
            .start_upload(&service, source, input, auth.guild_id(), state.clock.now());
    let asset = match watch.during(opening).await {
        Ok(ProgressiveStart::Streaming { asset, .. }) => asset,
        Ok(ProgressiveStart::Cached(_) | ProgressiveStart::Joined { .. }) => return ORDINARY,
        Err(error) => {
            tracing::debug!(error = %error, "flux d'upload indisponible");
            return ORDINARY;
        }
    };
    let asset_id = asset.id;
    // Opening takes time, and the upload may have slowed down meanwhile.
    let silence = watch.longest_silence();
    match watch.wait_start(duration_sec, Some(silence)).await {
        Start::Now | Start::Whole => {}
        Start::Lost => {
            abandon_progressive(&state, asset_id).await;
            return UploadPlay::NotSent { streamable: true };
        }
    }
    let delivery = Delivery {
        target: upload.target,
        title: upload.title,
        message: upload.play_text,
        source_offset_cs: None,
    };
    let completed = match deliver(&state, &auth, &service, asset, delivery).await {
        Ok(completed) => completed,
        Err(failure) => {
            // The ordinary path meets the same refusal and reports it.
            tracing::debug!(code = failure.code, "lecture d'un upload refusée");
            abandon_progressive(&state, asset_id).await;
            return ORDINARY;
        }
    };
    if let CompletedIngestion::BoardItem(item) = &completed {
        announce_board_item(&state, &auth, item);
    }
    let stream = RunningStream {
        asset_id,
        owned: true,
    };
    follow_stream(&state, auth.guild_id(), stream, completed.waiting_item()).await;

    if watch.until_lost(silence).await {
        // The play ends before the overlays freeze. The upload may only be slow:
        // if it comes back, `complete` takes the ordinary path.
        tracing::warn!(upload_id = %upload.upload_id, "upload arrêté pendant sa lecture");
        abandon_progressive(&state, asset_id).await;
    }
    UploadPlay::Sent(Box::new(SentPlay {
        asset_id,
        completed,
    }))
}

/// Waits until `file` fails; never returns for a file received whole.
async fn failed(file: &GrowingFile) {
    if file.wait_finished().await.is_ok() {
        std::future::pending::<()>().await;
    }
}

/// When a play may start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
    /// The rule passes.
    Now,
    /// The whole file is here.
    Whole,
    /// The file failed, or stopped for too long.
    Lost,
}

/// Progress of one upload, looked at every [`POLL`].
struct UploadWatch {
    file: GrowingFile,
    pace: UploadPace,
    opened: Instant,
}

impl UploadWatch {
    fn new(file: GrowingFile, size: u64) -> Self {
        Self {
            file,
            pace: UploadPace::new(size),
            opened: Instant::now(),
        }
    }

    /// Records what is here now; returns the time since the opening.
    fn look(&mut self) -> Duration {
        let elapsed = self.opened.elapsed();
        self.pace.observe(self.file.received(), elapsed);
        elapsed
    }

    /// Waits for the next look, or for the end of the file.
    async fn tick(&self) {
        tokio::select! {
            () = tokio::time::sleep(POLL) => {}
            _ended = self.file.wait_finished() => {}
        }
    }

    /// Runs `work` without losing sight of the upload.
    async fn during<F: Future>(&mut self, work: F) -> F::Output {
        tokio::pin!(work);
        loop {
            tokio::select! {
                output = &mut work => return output,
                () = tokio::time::sleep(POLL) => {
                    self.look();
                }
            }
        }
    }

    fn longest_silence(&self) -> Duration {
        self.pace.longest_silence(self.opened.elapsed())
    }

    /// Waits until the play may start. With the `silence` seen before the
    /// opening, an upload that stopped is lost.
    async fn wait_start(&mut self, duration_sec: f64, silence: Option<Duration>) -> Start {
        loop {
            let elapsed = self.look();
            if self.file.is_finished() {
                return match self.file.failure() {
                    None => Start::Whole,
                    Some(_) => Start::Lost,
                };
            }
            if self.pace.may_start(duration_sec, elapsed) {
                return Start::Now;
            }
            if silence.is_some_and(|silence| self.pace.stalled(silence, elapsed)) {
                return Start::Lost;
            }
            self.tick().await;
        }
    }

    /// Waits for the end of the file; returns whether it stopped before.
    async fn until_lost(&mut self, silence: Duration) -> bool {
        while !self.file.is_finished() {
            let elapsed = self.look();
            if self.pace.stalled(silence, elapsed) {
                return true;
            }
            self.tick().await;
        }
        false
    }
}

/// Ingests a complete upload: as a stream if it can be one, else in full.
pub(super) async fn ingest_upload(
    state: &AppState,
    auth: &AuthedOverlayClient,
    service: &MediaService,
    upload: UploadedFile,
    streamable: bool,
) -> Result<Ingested, IngestionFailure> {
    let source = upload.source();
    let key = source.source_hash.clone();
    let stream = if streamable {
        state
            .progressive
            .start_upload(
                service,
                source,
                upload.input(),
                auth.guild_id(),
                state.clock.now(),
            )
            .await
            .inspect_err(|error| tracing::debug!(error = %error, "flux d'upload indisponible"))
            .ok()
    } else {
        None
    };
    let ingested = match stream {
        Some(start) => Ingested::from(start),
        None => {
            let path = upload.temp.file_path();
            let asset = service
                .ingest_file_with_cache(
                    &path,
                    &upload.filename,
                    upload.content_type.as_deref(),
                    &upload.content_sha256,
                    upload.force_refresh,
                )
                .await
                .map_err(|error| upload_service_failure(&error))?;
            Ingested::ready(asset)
        }
    };
    record_import(state, auth, service, &key).await;
    Ok(ingested)
}

/// Lets the guild import the same content later without sending its bytes.
///
/// Best effort: the media is already here.
async fn record_import(
    state: &AppState,
    auth: &AuthedOverlayClient,
    service: &MediaService,
    key: &str,
) {
    let recorded = service
        .db()
        .guild_upload_cache()
        .record(auth.guild_id(), key, state.clock.now())
        .await;
    if let Err(error) = recorded {
        tracing::warn!(
            error = %error,
            source_hash = %key,
            "enregistrement de l'empreinte d'upload impossible"
        );
    }
}

/// Settles a play sent during the upload, now that its content is known.
pub(super) async fn settle_sent_play(
    state: &AppState,
    auth: &AuthedOverlayClient,
    service: &MediaService,
    upload: UploadedFile,
    sent: SentPlay,
) -> CompletedIngestion {
    let SentPlay {
        asset_id,
        completed,
    } = sent;
    let key = upload.source().source_hash;
    record_import(state, auth, service, &key).await;
    let rekeyed = state
        .progressive
        .rekey_upload(service, asset_id, &key, state.clock.now())
        .await;
    match (rekeyed, completed) {
        (Ok(false), CompletedIngestion::BoardItem(card)) => CompletedIngestion::BoardItem(
            move_card(state, auth, service, upload, asset_id, card).await,
        ),
        // A play-once has no card to move: it just goes on.
        (Ok(_), completed) => completed,
        (Err(error), completed) => {
            tracing::warn!(error = %error, asset_id = %asset_id, "empreinte d'upload non enregistrée");
            completed
        }
    }
}

/// Gives the card of a streamed upload the media its content already has.
async fn move_card(
    state: &AppState,
    auth: &AuthedOverlayClient,
    service: &MediaService,
    upload: UploadedFile,
    streamed: MediaAssetId,
    card: CompletedBoardItem,
) -> CompletedBoardItem {
    let known = match ingest_upload(state, auth, service, upload, true).await {
        Ok(known) => known,
        Err(failure) => {
            tracing::warn!(code = failure.code, "média connu d'un upload indisponible");
            return card;
        }
    };
    let stream = known.stream;
    let moved = match shown_media(auth, service, &known.asset).await {
        Some(older) => Ok(give_card_back(state, auth, service, streamed, card.item, older).await),
        None => take_media(state, auth, service, known.asset, card).await,
    };
    let (card, item) = match moved {
        Ok(card) => {
            let item = card.waiting_item();
            (card, Some(item))
        }
        // The card keeps the media it plays.
        Err(card) => (card, None),
    };
    if let Some(stream) = stream {
        follow_stream(state, auth.guild_id(), stream, item).await;
    }
    card
}

/// Card of this board that already shows `media`.
async fn shown_media(
    auth: &AuthedOverlayClient,
    service: &MediaService,
    media: &MediaAsset,
) -> Option<MediaBoardItem> {
    let boards = service.db().media_board();
    match boards
        .get_by_guild_and_asset(auth.guild_id(), media.id)
        .await
    {
        Ok(item) => item,
        Err(error) => {
            tracing::warn!(error = %error, "board illisible à la fin d'un upload");
            None
        }
    }
}

/// Removes the new `card` of a media that `older` already shows.
async fn give_card_back(
    state: &AppState,
    auth: &AuthedOverlayClient,
    service: &MediaService,
    streamed: MediaAssetId,
    card: MediaBoardItem,
    older: MediaBoardItem,
) -> CompletedBoardItem {
    remove_card(
        state,
        service.db(),
        auth.guild_id(),
        card.id,
        streamed,
        card.artwork_asset_id,
    )
    .await;
    CompletedBoardItem {
        created: false,
        replaced: false,
        item: older,
    }
}

/// Puts `media` on the new `card`; gives the card back when it cannot.
async fn take_media(
    state: &AppState,
    auth: &AuthedOverlayClient,
    service: &MediaService,
    media: MediaAsset,
    card: CompletedBoardItem,
) -> Result<CompletedBoardItem, CompletedBoardItem> {
    let now = state.clock.now();
    match replace_board_item_media(state, auth, service.db(), card.item.id, media, now).await {
        Ok(moved) => {
            notify_board(state, auth.guild_id(), BoardChange::Updated, moved.item.id);
            Ok(CompletedBoardItem {
                created: true,
                replaced: false,
                item: moved.item,
            })
        }
        Err(failure) => {
            tracing::warn!(
                code = failure.code,
                "carte d'upload non déplacée vers son média connu"
            );
            Err(card)
        }
    }
}

impl CompletedBoardItem {
    /// The card, as a stream waits for it.
    pub(super) fn waiting_item(&self) -> WaitingItem {
        WaitingItem {
            id: self.item.id,
            created: self.created,
        }
    }
}
