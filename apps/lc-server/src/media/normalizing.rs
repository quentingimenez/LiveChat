//! Progressive source whose output is already normalized.
//!
//! The pipeline chains the pieces of `lc-media`: acquisition into growing
//! files, a live loudness meter, the gain decision, then an ffmpeg process that
//! writes a normalized fragmented MP4 (or MP3) into a growing output file.
//! [`NormalizingSource::open`] returns once the first fragment exists, so the
//! overlay can play the link while the rest is still produced. A later
//! [`ProgressiveSource::window`] restarts the output at a position without
//! measuring the track again.
//!
//! Every failure before the first fragment aborts the meter, the output and the
//! acquisition files: the caller then falls back to the full ingestion. A
//! borrowed file (an upload) is never aborted: it belongs to its caller.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lc_domain::MediaKind;
use lc_media::acquire::{
    start_acquisition as start_acquire, AcquirePlan, Acquired, BorrowedFile, SourcePlan,
};
use lc_media::card_overlay::{CardOverlay, ProgressiveCard};
use lc_media::config::{MediaConfig, VideoEncoder};
use lc_media::crop::{CropDetector, CropVerdict};
use lc_media::declared_duration::declares_duration;
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::fragment_cut::{CutSearch, CutState, FragmentCut};
use lc_media::fragmented::{
    card_video_treatment, cut_video_treatment, plan_video_treatment, window_video_treatment,
    FragmentedJob, FragmentedOutput, InputFeed, OutputInputs, VideoTreatment,
};
use lc_media::growing::{growing_file, GrowingFile, GrowingWriter};
use lc_media::ingest::enforce_video_duration_limit;
use lc_media::loudness_live::{
    decide_gain, GainDecision, GainPolicy, LoudnessMeter, LoudnessProgress,
};
use lc_media::probe::{probe, ProbeInfo};
use lc_media::progressive_head::ProgressiveHead;
use lc_media::transcode::{has_nvenc, AudioLevel, AUDIO_MIME, NVENC_ENCODER, VIDEO_MIME};
use tokio::sync::{watch, OnceCell, OwnedSemaphorePermit, Semaphore};

use super::progressive::{FinalizeInputs, ProgressiveSource};

/// Bytes needed before the first probe of a growing source (2 MiB).
const PROBE_HEAD_BYTES: u64 = 2 * 1024 * 1024;
/// Bytes waited for before the second probe when the first one failed (8 MiB).
const PROBE_RETRY_BYTES: u64 = 8 * 1024 * 1024;
/// Delay between two readings while the gain decision waits.
const DECISION_POLL: Duration = Duration::from_millis(100);
/// Delay between two searches while a window waits for its position.
const CUT_POLL: Duration = Duration::from_millis(100);
/// Furthest from zero that a sound in its own file starts, next to a source that
/// is entered, microseconds.
const MAX_AUDIO_START_US: u64 = 30_000;
/// Longest wait for the crop reading once the first fragment exists: the play
/// starts with the whole picture rather than wait longer. The reading runs from
/// the first byte, next to the meter, and is mostly done by then.
pub const CROP_GRACE: Duration = Duration::from_millis(250);
/// Sequence of normalized output files, unique for the life of the process.
static NORMALIZED_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// How the level of a normalized progressive source was decided.
#[derive(Clone, Debug, PartialEq)]
pub enum NormalizedOutcome {
    /// The whole track was measured before the output started.
    Exact {
        /// Decided level.
        level: AudioLevel,
    },
    /// The level was estimated from a part of the track.
    Estimated {
        /// Decided level.
        level: AudioLevel,
    },
}

/// External processes the normalizing source needs, injectable for tests.
#[async_trait]
pub trait MediaProcesses: Send + Sync {
    /// Starts acquiring `plan` into growing files under `dir`.
    async fn start_acquisition(
        &self,
        plan: AcquirePlan,
        config: &MediaConfig,
        dir: &Path,
    ) -> MediaResult<Acquired>;
    /// Starts the live loudness meter of `input`.
    fn spawn_meter(
        &self,
        config: &MediaConfig,
        input: GrowingFile,
    ) -> MediaResult<Box<dyn LiveMeter>>;
    /// Probes a growing file, waiting for enough bytes to be written.
    async fn probe_growing(
        &self,
        config: &MediaConfig,
        file: &GrowingFile,
    ) -> MediaResult<ProbeInfo>;
    /// Starts writing `job` into `out`.
    fn spawn_fragmented(
        &self,
        config: &MediaConfig,
        job: FragmentedJob,
        out: GrowingWriter,
    ) -> MediaResult<Box<dyn LiveOutput>>;
    /// Whether this machine can really encode with NVENC.
    async fn nvenc_available(&self, config: &MediaConfig) -> bool;
    /// Advisory check: whether an NVENC encode could take its permit right now.
    ///
    /// The permit is still taken in [`MediaProcesses::spawn_fragmented`]; this
    /// only lets an opening refuse before the whole pipeline (acquisition,
    /// meter, decision) has run when no slot is free.
    fn encode_slot_available(&self) -> bool {
        true
    }
    /// Starts reading the black borders of the first seconds of `input`;
    /// `None` when no reading starts (the media then shows its whole picture).
    fn spawn_crop_detector(
        &self,
        _config: &MediaConfig,
        _input: GrowingFile,
    ) -> Option<Box<dyn LiveCrop>> {
        None
    }
}

/// A running reading of the black borders of a source.
#[async_trait]
pub trait LiveCrop: Send + Sync {
    /// Waits for the reading to end.
    async fn verdict(&self) -> CropVerdict;
}

/// A running loudness measurement.
pub trait LiveMeter: Send + Sync {
    /// Live reading of the measurement.
    fn progress(&self) -> watch::Receiver<LoudnessProgress>;
    /// Stops the measurement.
    fn abort(&self);
}

/// A running normalized output.
#[async_trait]
pub trait LiveOutput: Send + Sync {
    /// Resolves once the output holds its first fragment.
    async fn first_fragment(&self) -> MediaResult<()>;
    /// Stops the output.
    fn abort(&self);
}

/// Whether this server configuration can really encode with NVENC.
///
/// The capability test itself is cached by `lc_media::transcode::has_nvenc`
/// for the life of the process, so each caller reuses the same answer.
pub async fn nvenc_is_available(config: &MediaConfig) -> bool {
    if config.video.encoder == VideoEncoder::LibX264 {
        return false;
    }
    has_nvenc(&config.tools.ffmpeg, config.download.timeout).await
}

/// Real process set: `lc-media` acquisition, meter and fragmented output.
pub struct FfmpegProcesses {
    /// NVENC capability, probed once per process.
    nvenc: OnceCell<bool>,
}

impl Default for FfmpegProcesses {
    fn default() -> Self {
        Self {
            nvenc: OnceCell::new(),
        }
    }
}

/// [`LoudnessMeter`] seen through the test seam.
struct MeterHandle(LoudnessMeter);

impl LiveMeter for MeterHandle {
    fn progress(&self) -> watch::Receiver<LoudnessProgress> {
        self.0.progress()
    }

    fn abort(&self) {
        self.0.abort();
    }
}

/// [`CropDetector`] seen through the test seam.
struct CropHandle(CropDetector);

#[async_trait]
impl LiveCrop for CropHandle {
    async fn verdict(&self) -> CropVerdict {
        self.0.verdict().await
    }
}

/// [`FragmentedOutput`] seen through the test seam.
struct OutputHandle(FragmentedOutput);

#[async_trait]
impl LiveOutput for OutputHandle {
    async fn first_fragment(&self) -> MediaResult<()> {
        self.0.first_fragment().await
    }

    fn abort(&self) {
        self.0.abort();
    }
}

#[async_trait]
impl MediaProcesses for FfmpegProcesses {
    async fn start_acquisition(
        &self,
        plan: AcquirePlan,
        config: &MediaConfig,
        dir: &Path,
    ) -> MediaResult<Acquired> {
        start_acquire(plan, config, dir).await
    }

    fn spawn_meter(
        &self,
        config: &MediaConfig,
        input: GrowingFile,
    ) -> MediaResult<Box<dyn LiveMeter>> {
        Ok(Box::new(MeterHandle(LoudnessMeter::spawn(config, input)?)))
    }

    async fn probe_growing(
        &self,
        config: &MediaConfig,
        file: &GrowingFile,
    ) -> MediaResult<ProbeInfo> {
        wait_for_bytes_or_end(file, PROBE_HEAD_BYTES).await;
        let first = probe_received(config, file).await;
        if first.is_ok() || file.is_finished() {
            return first;
        }
        // An MP4 whose index sits at the end cannot be probed from its head:
        // waiting for more bytes lets the retry decide, or fail as wanted.
        wait_for_bytes_or_end(file, PROBE_RETRY_BYTES).await;
        probe_received(config, file).await
    }

    fn spawn_fragmented(
        &self,
        config: &MediaConfig,
        job: FragmentedJob,
        out: GrowingWriter,
    ) -> MediaResult<Box<dyn LiveOutput>> {
        Ok(Box::new(OutputHandle(FragmentedOutput::spawn(
            config, job, out,
        )?)))
    }

    async fn nvenc_available(&self, config: &MediaConfig) -> bool {
        let available = self.nvenc.get_or_init(|| nvenc_is_available(config)).await;
        *available
    }

    fn spawn_crop_detector(
        &self,
        config: &MediaConfig,
        input: GrowingFile,
    ) -> Option<Box<dyn LiveCrop>> {
        match CropDetector::spawn(config, input) {
            Ok(detector) => Some(Box::new(CropHandle(detector))),
            Err(error) => {
                tracing::warn!(error = %error.summary(), "progressive: no crop reading");
                None
            }
        }
    }
}

/// [`MediaProcesses`] that bounds NVENC encodes with a shared semaphore.
///
/// Every other process is delegated unchanged. An encode whose treatment is
/// [`VideoTreatment::Encode`] with [`NVENC_ENCODER`] takes a permit before the
/// process starts; it comes back when the encode ends or when the returned
/// [`LiveOutput`] is dropped, whichever comes first: a finished output is read
/// for the whole playback. Copy and audio-only outputs take none.
pub struct PermitProcesses {
    /// Processes that really run.
    inner: Arc<dyn MediaProcesses>,
    /// NVENC permits shared by every progressive pipeline.
    nvenc: Arc<Semaphore>,
}

impl PermitProcesses {
    /// Wraps `inner`, bounding its NVENC encodes with `nvenc`.
    #[must_use]
    pub fn new(inner: Arc<dyn MediaProcesses>, nvenc: Arc<Semaphore>) -> Self {
        Self { inner, nvenc }
    }
}

#[async_trait]
impl MediaProcesses for PermitProcesses {
    async fn start_acquisition(
        &self,
        plan: AcquirePlan,
        config: &MediaConfig,
        dir: &Path,
    ) -> MediaResult<Acquired> {
        self.inner.start_acquisition(plan, config, dir).await
    }

    fn spawn_meter(
        &self,
        config: &MediaConfig,
        input: GrowingFile,
    ) -> MediaResult<Box<dyn LiveMeter>> {
        self.inner.spawn_meter(config, input)
    }

    async fn probe_growing(
        &self,
        config: &MediaConfig,
        file: &GrowingFile,
    ) -> MediaResult<ProbeInfo> {
        self.inner.probe_growing(config, file).await
    }

    fn spawn_fragmented(
        &self,
        config: &MediaConfig,
        job: FragmentedJob,
        out: GrowingWriter,
    ) -> MediaResult<Box<dyn LiveOutput>> {
        if !is_nvenc_encode(&job.video) {
            return self.inner.spawn_fragmented(config, job, out);
        }
        let permit = self
            .nvenc
            .clone()
            .try_acquire_owned()
            .map_err(|_| unsupported("trop d'encodages NVENC simultanés"))?;
        let output = out.file();
        let live = self.inner.spawn_fragmented(config, job, out)?;
        let permit = Arc::new(Mutex::new(Some(permit)));
        let ended = Arc::clone(&permit);
        tokio::spawn(async move {
            let _ended = output.wait_finished().await;
            release_permit(&ended);
        });
        Ok(Box::new(PermitOutput {
            inner: live,
            permit,
        }))
    }

    async fn nvenc_available(&self, config: &MediaConfig) -> bool {
        self.inner.nvenc_available(config).await
    }

    fn encode_slot_available(&self) -> bool {
        self.nvenc.available_permits() > 0
    }

    fn spawn_crop_detector(
        &self,
        config: &MediaConfig,
        input: GrowingFile,
    ) -> Option<Box<dyn LiveCrop>> {
        self.inner.spawn_crop_detector(config, input)
    }
}

/// NVENC permit of an encode, taken out once when it is released.
type SharedPermit = Arc<Mutex<Option<OwnedSemaphorePermit>>>;

/// Gives an NVENC permit back; does nothing the second time.
fn release_permit(permit: &SharedPermit) {
    let _released = permit
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
}

/// A normalized output holding the NVENC permit of its encode.
struct PermitOutput {
    /// The output that really runs.
    inner: Box<dyn LiveOutput>,
    /// Released at the end of the encode, at the latest with this output.
    permit: SharedPermit,
}

impl Drop for PermitOutput {
    fn drop(&mut self) {
        release_permit(&self.permit);
    }
}

#[async_trait]
impl LiveOutput for PermitOutput {
    async fn first_fragment(&self) -> MediaResult<()> {
        self.inner.first_fragment().await
    }

    fn abort(&self) {
        self.inner.abort();
    }
}

/// Probes what was received of `file`.
///
/// A duration is only kept from a file that was whole, or that states it in its
/// header: `ffprobe` gives the length of the received part of the others.
async fn probe_received(config: &MediaConfig, file: &GrowingFile) -> MediaResult<ProbeInfo> {
    let whole = is_whole(file);
    let received = file.received();
    let mut probed = probe(&config.tools.ffprobe, file.path(), config.download.timeout).await?;
    if !whole && !header_declares_duration(file.path(), &probed, received).await {
        probed.duration_sec = None;
    }
    Ok(probed)
}

/// Whether the download of `file` reached its end.
pub(super) fn is_whole(file: &GrowingFile) -> bool {
    file.is_finished() && file.failure().is_none()
}

/// See [`declares_duration`]; an unreadable file states nothing.
pub(super) async fn header_declares_duration(
    path: &Path,
    probed: &ProbeInfo,
    received: u64,
) -> bool {
    let path = path.to_path_buf();
    let format_name = probed.format_name.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::File::open(path)
            .is_ok_and(|mut file| declares_duration(format_name.as_deref(), &mut file, received))
    })
    .await
    .unwrap_or(false)
}

/// Waits for `bytes` bytes, or for the file to end, whichever comes first.
pub(super) async fn wait_for_bytes_or_end(file: &GrowingFile, bytes: u64) {
    if file.received() >= bytes {
        return;
    }
    if file.wait_for(bytes).await.is_err() {
        // The file ended early (complete, failed or aborted): the probe works
        // on the bytes already written.
        let _finished = file.wait_finished().await;
    }
}

/// State shared by the first generation of a source and all its windows.
struct Shared {
    processes: Arc<dyn MediaProcesses>,
    config: MediaConfig,
    acquired: Acquired,
    meter: Option<Arc<dyn LiveMeter>>,
    level: AudioLevel,
    treatment: VideoTreatment,
    probed: ProbeInfo,
    outcome: NormalizedOutcome,
    /// Card the video is shown in, laid over every output read from the source.
    card: Option<Arc<CardOverlay>>,
    spool_dir: PathBuf,
    /// The first generation was aborted: the acquisition goes with the last
    /// output that may still read it.
    retired: AtomicBool,
}

impl Drop for Shared {
    fn drop(&mut self) {
        if self.retired.load(Ordering::Acquire) {
            self.acquired.abort();
        }
    }
}

/// Aborts an output of a [`NormalizingSource::window`] that never opened.
struct OutputGuard {
    /// Output spool, until the window owns it.
    output: Option<GrowingFile>,
    /// Running fragmented output, once spawned.
    live: Option<Arc<dyn LiveOutput>>,
}

impl OutputGuard {
    /// Leaves the output to the window that now owns it.
    fn disarm(&mut self) {
        self.output = None;
        self.live = None;
    }
}

impl Drop for OutputGuard {
    fn drop(&mut self) {
        if let Some(live) = &self.live {
            live.abort();
        }
        if let Some(output) = &self.output {
            output.abort();
        }
    }
}

/// One normalized output: its process and its file, gone with the last holder.
struct Generation {
    output: GrowingFile,
    live: Arc<dyn LiveOutput>,
}

impl Generation {
    fn abort(&self) {
        self.live.abort();
        self.output.abort();
    }
}

impl Drop for Generation {
    fn drop(&mut self) {
        self.abort();
    }
}

/// A progressive source that plays a normalized output while it is written.
///
/// Its own output is dropped first: it may still read the others.
pub struct NormalizingSource {
    generation: Arc<Generation>,
    /// Output this window reads, when it entered one.
    _entered: Option<Arc<Generation>>,
    shared: Arc<Shared>,
    head: ProgressiveHead,
    first_generation: bool,
}

/// Aborts every process and file an unfinished [`NormalizingSource::open`]
/// started; disarmed once the source is fully built.
struct OpenGuard {
    /// Whether a drop still has to clean up.
    armed: bool,
    /// Live meter, once spawned.
    meter: Option<Arc<dyn LiveMeter>>,
    /// Output spool, once created.
    output: Option<GrowingFile>,
    /// Running fragmented output, once spawned.
    live: Option<Arc<dyn LiveOutput>>,
    /// Files of the acquisition, once started.
    acquired: Option<Acquired>,
}

impl Default for OpenGuard {
    fn default() -> Self {
        Self {
            armed: true,
            meter: None,
            output: None,
            live: None,
            acquired: None,
        }
    }
}

impl OpenGuard {
    /// Disarms the guard once the source is complete.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(live) = &self.live {
            live.abort();
        }
        if let Some(output) = &self.output {
            output.abort();
        }
        if let Some(meter) = &self.meter {
            meter.abort();
        }
        if let Some(acquired) = &self.acquired {
            acquired.abort();
        }
    }
}

impl NormalizingSource {
    /// Acquires `plan`, decides its level and starts the normalized output.
    ///
    /// A card in `plan` is rendered once the video is probed and laid over the
    /// video of every output read from the source.
    ///
    /// `track_sec_hint` is the duration found by the resolver; it is used when
    /// the probe has none. The returned source holds the first output; its
    /// [`ProgressiveSource::window`] opens later outputs without measuring
    /// again. Any error, cancellation, or drop of this future aborts every
    /// process and file already started, so the caller can fall back to the
    /// full ingestion.
    pub async fn open(
        processes: Arc<dyn MediaProcesses>,
        config: &MediaConfig,
        plan: SourcePlan,
        spool_dir: &Path,
        policy: GainPolicy,
        track_sec_hint: Option<f64>,
    ) -> MediaResult<Arc<NormalizingSource>> {
        let log_started = std::time::Instant::now();
        let SourcePlan {
            acquire: plan,
            card,
        } = plan;
        let carded = card.is_some();
        let source_kind = source_kind(&plan);
        let split = matches!(&plan, AcquirePlan::Split { .. });
        let mut guard = OpenGuard::default();

        let acquired = processes.start_acquisition(plan, config, spool_dir).await?;
        guard.acquired = Some(acquired.clone());

        // The meter starts before the probe, and the decision budget counts
        // from this moment: a slow probe cannot delay the first fragment.
        let meter: Option<Arc<dyn LiveMeter>> = if config.video.audio_normalize {
            let input = acquired.audio.as_ref().unwrap_or(&acquired.main).clone();
            Some(Arc::from(processes.spawn_meter(config, input)?))
        } else {
            None
        };
        guard.meter = meter.as_ref().map(Arc::clone);
        // The black borders are read on the source from its first byte too,
        // so that the first fragment rarely waits for them. Dropped with the
        // opening, the reading stops. A card is what plays: the borders of the
        // video inside it are not read.
        let crop_reading = if carded {
            None
        } else {
            processes.spawn_crop_detector(config, acquired.main.clone())
        };
        let decision_started = tokio::time::Instant::now();
        let (track_sec_tx, track_sec) = watch::channel(track_sec_hint);

        // The probe and the gain decision run together. The probe publishes the
        // duration it finds, starts the NVENC check as soon as the treatment
        // needs one, and lets a CPU refusal or a probe error abort at once.
        let (probed, treatment, decision) = async {
            let probe = async {
                let mut probed = processes.probe_growing(config, &acquired.main).await?;
                probed.duration_sec = probed.duration_sec.or(track_sec_hint);
                let _sent = track_sec_tx.send(probed.duration_sec);
                let planned = video_treatment(carded, &probed, config, false)?;
                let treatment = if matches!(planned, VideoTreatment::Encode { .. }) {
                    let nvenc = processes.nvenc_available(config).await;
                    video_treatment(carded, &probed, config, nvenc)?
                } else {
                    planned
                };
                Ok::<_, MediaError>((probed, treatment))
            };
            tokio::pin!(probe);
            let judge = async {
                match meter.as_deref() {
                    None => Ok::<_, MediaError>(None),
                    Some(meter) => decide(
                        meter,
                        config,
                        split,
                        &track_sec,
                        &policy,
                        &acquired.main,
                        acquired.audio.as_ref(),
                        decision_started,
                    )
                    .await
                    .map(Some),
                }
            };
            tokio::pin!(judge);

            let mut probed = None;
            let mut decision = None;
            loop {
                if probed.is_none() {
                    tokio::select! {
                        biased;
                        result = &mut probe => {
                            let (value, planned) = result?;
                            // Nothing else watches the download of a silent
                            // video.
                            if let Some(error) =
                                acquisition_failure(&acquired.main, acquired.audio.as_ref())
                            {
                                return Err(error);
                            }
                            // The play is as long as the media: an unknown
                            // length would end it at a guess.
                            if value.duration_cs().is_none() {
                                return Err(unsupported(
                                    "durée inconnue avant la fin du téléchargement",
                                ));
                            }
                            let kind = if planned == VideoTreatment::NoVideo {
                                MediaKind::Audio
                            } else {
                                MediaKind::Video
                            };
                            enforce_video_duration_limit(config, Some(kind), Some(&value))?;
                            if is_cpu_encode(&planned) {
                                return Err(unsupported(
                                    "l'encodage vidéo processeur ne peut pas suivre la lecture en direct",
                                ));
                            }
                            // The permit is only taken at spawn_fragmented;
                            // refusing here keeps a saturated NVENC queue from
                            // paying for the whole acquisition and decision.
                            if is_nvenc_encode(&planned) && !processes.encode_slot_available() {
                                return Err(unsupported(
                                    "trop d'encodages NVENC simultanés",
                                ));
                            }
                            // A video without audio needs no decision at all.
                            let needs_decision = source_has_audio(split, &value);
                            probed = Some((value, planned));
                            if !needs_decision {
                                break;
                            }
                        }
                        result = &mut judge, if decision.is_none() => {
                            decision = Some(result);
                        }
                    }
                } else if decision.is_none() {
                    decision = Some(judge.as_mut().await);
                } else {
                    break;
                }
                if probed.is_some() && decision.is_some() {
                    break;
                }
            }
            let (probed, treatment) = probed.ok_or_else(internal_state)?;
            Ok::<_, MediaError>((probed, treatment, decision))
        }
        .await?;

        let has_audio = source_has_audio(split, &probed);
        let meter = if has_audio {
            meter
        } else {
            abort_meter(meter.as_deref());
            guard.meter = None;
            None
        };
        // Without an audio track the decision is irrelevant, even when the
        // meter already failed on the video-only main file.
        let decision = if has_audio {
            match decision {
                Some(result) => result?,
                None => return Err(internal_state()),
            }
        } else {
            None
        };
        let (level, outcome) = match decision {
            Some(GainDecision::Exact(level)) => {
                let outcome = NormalizedOutcome::Exact {
                    level: level.clone(),
                };
                (level, outcome)
            }
            Some(GainDecision::Estimated(level)) => {
                let outcome = NormalizedOutcome::Estimated {
                    level: level.clone(),
                };
                (level, outcome)
            }
            Some(GainDecision::Wait | GainDecision::Unmeasurable) => {
                return Err(unsupported("le niveau sonore n'a pas pu être décidé"));
            }
            None if meter.is_none() => (
                AudioLevel::Keep,
                NormalizedOutcome::Exact {
                    level: AudioLevel::Keep,
                },
            ),
            None => return Err(internal_state()),
        };

        let inputs = match &acquired.audio {
            Some(audio) => {
                audio.wait_finished().await?;
                OutputInputs::Split {
                    video: feed(&acquired.main),
                    audio: audio.path().to_path_buf(),
                }
            }
            None => OutputInputs::Single {
                from: feed(&acquired.main),
            },
        };

        let card = match card {
            Some(card) => Some(Arc::new(
                write_card(card, &probed, config.video.max_height, spool_dir).await?,
            )),
            None => None,
        };

        let no_video = treatment == VideoTreatment::NoVideo;
        let (writer, output) = growing_file(normalized_path(spool_dir, no_video))?;
        guard.output = Some(output.clone());
        let job = FragmentedJob {
            inputs,
            start_cs: 0,
            video: treatment.clone(),
            level: level.clone(),
            card: card.clone(),
        };
        let live: Arc<dyn LiveOutput> = Arc::from(processes.spawn_fragmented(config, job, writer)?);
        guard.live = Some(Arc::clone(&live));
        live.first_fragment().await?;
        let crop = match crop_reading {
            Some(reading) if !no_video => tokio::time::timeout(CROP_GRACE, reading.verdict())
                .await
                .ok()
                .and_then(CropVerdict::crop),
            _ => None,
        };

        tracing::info!(
            source_kind,
            elapsed_ms = u64::try_from(log_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            decision = outcome_name(&outcome),
            gain_db = level_gain_db(&level),
            video = treatment_name(&treatment),
            card = card.is_some(),
            cropped = crop.is_some(),
            "progressive: first fragment"
        );

        let (width, height) = played_size(&probed, card.as_deref());
        let head = ProgressiveHead {
            content_type: if no_video { AUDIO_MIME } else { VIDEO_MIME }.to_string(),
            total_bytes: None,
            duration_cs: probed.duration_cs(),
            width,
            height,
            crop,
        };

        let source = Arc::new(NormalizingSource {
            shared: Arc::new(Shared {
                processes,
                config: config.clone(),
                acquired,
                meter,
                level,
                treatment,
                probed,
                outcome,
                card,
                spool_dir: spool_dir.to_path_buf(),
                retired: AtomicBool::new(false),
            }),
            generation: Arc::new(Generation { output, live }),
            _entered: None,
            head,
            first_generation: true,
        });
        guard.disarm();
        Ok(source)
    }

    /// Opens a new output of the same source at `start_cs`.
    async fn window_at(&self, start_cs: u64) -> MediaResult<Arc<dyn ProgressiveSource>> {
        let started = std::time::Instant::now();
        let shared = &self.shared;
        ensure_acquisition_usable(shared).await?;
        if let Some(audio) = &shared.acquired.audio {
            audio.wait_finished().await?;
        }
        let video = if start_cs > 0 {
            window_video_treatment(
                &shared.treatment,
                &shared.probed,
                &shared.config,
                shared.processes.nvenc_available(&shared.config).await,
            )?
        } else {
            shared.treatment.clone()
        };
        if start_cs > 0 {
            if let Some((job, entered)) = self.entered_job(start_cs, &video).await {
                let origin = origin_name(&job.inputs);
                match self.open_window(job, entered, started).await {
                    Ok(window) => return Ok(window),
                    // The file is not what it seemed.
                    Err(error) => {
                        tracing::warn!(%error, start_cs, origin, "progressive: window not entered");
                    }
                }
            }
        }
        let job = self.source_job(feed(&shared.acquired.main), start_cs, video);
        self.open_window(job, None, started).await
    }

    /// Job of a window at `start_cs` that does not decode the source from its
    /// start, with the output it enters, if any.
    async fn entered_job(
        &self,
        start_cs: u64,
        video: &VideoTreatment,
    ) -> Option<(FragmentedJob, Option<Arc<Generation>>)> {
        if let Some(main) = enter_source(&self.shared, start_cs).await {
            return Some((self.source_job(main, start_cs, video.clone()), None));
        }
        if *video == VideoTreatment::NoVideo {
            return None;
        }
        let (entered, cut) = self.enter_output(start_cs).await?;
        let job = FragmentedJob {
            inputs: OutputInputs::Normalized {
                output: entered.output.clone(),
                cut,
            },
            start_cs,
            video: cut_video_treatment(video.clone()),
            level: AudioLevel::Keep,
            // The output already shows the card.
            card: None,
        };
        Some((job, Some(entered)))
    }

    /// Job of a window on the source, whose main file is read from `main`.
    fn source_job(&self, main: InputFeed, start_cs: u64, video: VideoTreatment) -> FragmentedJob {
        let shared = &self.shared;
        FragmentedJob {
            inputs: match &shared.acquired.audio {
                Some(audio) => OutputInputs::Split {
                    video: main,
                    audio: audio.path().to_path_buf(),
                },
                None => OutputInputs::Single { from: main },
            },
            start_cs,
            video,
            level: shared.level.clone(),
            card: shared.card.clone(),
        }
    }

    /// Starts the output of a window; `entered` is the one it reads, if any.
    async fn open_window(
        &self,
        job: FragmentedJob,
        entered: Option<Arc<Generation>>,
        started: std::time::Instant,
    ) -> MediaResult<Arc<dyn ProgressiveSource>> {
        let shared = &self.shared;
        let start_cs = job.start_cs;
        let origin = origin_name(&job.inputs);
        let no_video = job.video == VideoTreatment::NoVideo;
        let video = treatment_name(&job.video);
        let (writer, output) = growing_file(normalized_path(&shared.spool_dir, no_video))?;
        // Any error or cancellation from here removes the output.
        let mut guard = OutputGuard {
            output: Some(output.clone()),
            live: None,
        };
        let live: Arc<dyn LiveOutput> = Arc::from(shared.processes.spawn_fragmented(
            &shared.config,
            job,
            writer,
        )?);
        guard.live = Some(Arc::clone(&live));
        live.first_fragment().await?;
        guard.disarm();
        tracing::info!(
            start_cs,
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            video,
            origin,
            "progressive: window"
        );
        let (width, height) = played_size(&shared.probed, shared.card.as_deref());
        let head = ProgressiveHead {
            content_type: if no_video { AUDIO_MIME } else { VIDEO_MIME }.to_string(),
            total_bytes: None,
            duration_cs: self.head.duration_cs,
            width,
            height,
            crop: self.head.crop,
        };
        Ok(Arc::new(NormalizingSource {
            shared: Arc::clone(shared),
            generation: Arc::new(Generation { output, live }),
            _entered: entered,
            head,
            first_generation: false,
        }))
    }

    /// The first output, and where a window at `start_cs` can enter it.
    ///
    /// This is for a source that ffmpeg would decode from its start. A copied
    /// output follows the download, so it is waited for. An encoded one is
    /// slower than that decoding: it is only entered where it already is.
    async fn enter_output(&self, start_cs: u64) -> Option<(Arc<Generation>, FragmentCut)> {
        // The dates of a window start at zero, not at its position.
        if !self.first_generation {
            return None;
        }
        let entered = Arc::clone(&self.generation);
        // The first output keeps the dates of its source, from zero: they are
        // its positions.
        let mut search = CutSearch::new(start_cs, 0);
        while !is_whole(&self.shared.acquired.main) && entered.output.failure().is_none() {
            match advance(&mut search, &entered.output).await {
                CutState::Found(cut) => return Some((entered, cut)),
                CutState::Waiting if self.shared.treatment == VideoTreatment::Copy => {
                    tokio::time::sleep(CUT_POLL).await;
                }
                CutState::Waiting | CutState::Indexed | CutState::Unusable => break,
            }
        }
        None
    }

    /// Stops this output, unless a window still reads it.
    fn release_output(&self) {
        if Arc::strong_count(&self.generation) == 1 {
            self.generation.abort();
        }
    }
}

#[async_trait]
impl ProgressiveSource for NormalizingSource {
    fn head(&self) -> &ProgressiveHead {
        &self.head
    }

    fn spool_path(&self) -> &Path {
        self.generation.output.path()
    }

    fn received_bytes(&self) -> u64 {
        self.generation.output.received()
    }

    fn is_finished(&self) -> bool {
        self.generation.output.is_finished()
    }

    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        self.generation.output.read_at(offset, max).await
    }

    async fn finish(&self) -> MediaResult<u64> {
        self.generation.output.wait_finished().await
    }

    fn abort(&self) {
        self.release_output();
        if self.first_generation {
            if let Some(meter) = &self.shared.meter {
                meter.abort();
            }
            // A running window still reads the acquisition: it is then removed
            // with the last of them (see `Drop for Shared`).
            self.shared.retired.store(true, Ordering::Release);
            if Arc::strong_count(&self.shared) == 1 {
                self.shared.acquired.abort();
            }
        }
    }

    fn stop_output(&self) {
        self.release_output();
    }

    async fn window(&self, start_cs: u64) -> MediaResult<Arc<dyn ProgressiveSource>> {
        self.window_at(start_cs).await
    }

    fn outcome(&self) -> Option<NormalizedOutcome> {
        Some(self.shared.outcome.clone())
    }

    fn finalize_inputs(&self) -> Option<FinalizeInputs> {
        Some(FinalizeInputs {
            output: self.generation.output.path().to_path_buf(),
            main: self.shared.acquired.main.path().to_path_buf(),
            audio: self
                .shared
                .acquired
                .audio
                .as_ref()
                .map(|audio| audio.path().to_path_buf()),
        })
    }

    fn whole_upload(&self) -> Option<BorrowedFile> {
        self.shared.acquired.whole_borrowed()
    }
}

/// Video treatment of the source: always encoded when it is shown in a card.
fn video_treatment(
    carded: bool,
    probed: &ProbeInfo,
    config: &MediaConfig,
    nvenc_available: bool,
) -> MediaResult<VideoTreatment> {
    if carded {
        card_video_treatment(probed, config, nvenc_available)
    } else {
        Ok(plan_video_treatment(probed, config, nvenc_available))
    }
}

/// Renders `card` for the probed video and writes its pictures under `dir`.
async fn write_card(
    card: ProgressiveCard,
    probed: &ProbeInfo,
    max_height: u32,
    dir: &Path,
) -> MediaResult<CardOverlay> {
    let (width, height) = (probed.width, probed.height);
    let dir = dir.to_path_buf();
    // Laying out the text and drawing the card is CPU work.
    tokio::task::spawn_blocking(move || {
        let rendered = card.render(width, height)?;
        CardOverlay::write(&rendered, card.target(), max_height, &dir)
    })
    .await
    .map_err(|error| {
        MediaError::new(
            MediaErrorCode::TranscodeFailed,
            format!("rendu de la carte interrompu : {error}"),
        )
    })?
}

/// Size of the played video: the card's when the video is shown in one.
fn played_size(probed: &ProbeInfo, card: Option<&CardOverlay>) -> (Option<i64>, Option<i64>) {
    match card {
        Some(card) => (
            Some(i64::from(card.width())),
            Some(i64::from(card.height())),
        ),
        None => (probed.width.map(i64::from), probed.height.map(i64::from)),
    }
}

/// Waits for the gain decision, bounded by the download timeout.
async fn decide(
    meter: &dyn LiveMeter,
    config: &MediaConfig,
    split: bool,
    track_sec: &watch::Receiver<Option<f64>>,
    policy: &GainPolicy,
    main: &GrowingFile,
    audio: Option<&GrowingFile>,
    started: tokio::time::Instant,
) -> MediaResult<GainDecision> {
    let mut progress = meter.progress();
    let wait = async {
        loop {
            if let Some(error) = acquisition_failure(main, audio) {
                return Err(error);
            }
            let decision = decide_gain(
                &progress.borrow(),
                started.elapsed(),
                *track_sec.borrow(),
                split,
                policy,
                &config.video.loudnorm,
            );
            match decision {
                GainDecision::Wait => {
                    tokio::select! {
                        changed = progress.changed() => {
                            if changed.is_err() {
                                return Err(unsupported(
                                    "la mesure du volume s'est interrompue",
                                ));
                            }
                        }
                        () = tokio::time::sleep(DECISION_POLL) => {}
                    }
                }
                GainDecision::Unmeasurable => {
                    return Err(unsupported("la mesure du volume a échoué"));
                }
                decided => return Ok(decided),
            }
        }
    };
    match tokio::time::timeout(config.download.timeout, wait).await {
        Ok(result) => result,
        Err(_) => Err(MediaError::new(
            MediaErrorCode::DownloadTimeout,
            "la décision du volume a dépassé le délai de téléchargement",
        )),
    }
}

/// First acquisition failure, if a file already failed while waiting.
fn acquisition_failure(main: &GrowingFile, audio: Option<&GrowingFile>) -> Option<MediaError> {
    main.failure()
        .or_else(|| audio.and_then(GrowingFile::failure))
}

/// Input feed of a growing file: a file once complete, a pipe otherwise.
fn feed(file: &GrowingFile) -> InputFeed {
    if is_whole(file) {
        InputFeed::File(file.path().to_path_buf())
    } else {
        InputFeed::Stdin(file.clone())
    }
}

/// Input feed of a growing source for a window at `start_cs`.
///
/// ffmpeg would decode a piped source from its start: an MP4 is entered at the
/// position instead, once it was downloaded up to there. Positions count from
/// the start of the source, as when ffmpeg reads it whole.
async fn enter_source(shared: &Shared, start_cs: u64) -> Option<InputFeed> {
    let source = &shared.acquired.main;
    let mut search = CutSearch::new(start_cs, micros(shared.probed.start_sec?));
    while !source.is_finished() {
        match advance(&mut search, source).await {
            CutState::Found(cut) => {
                let file = source.clone();
                let usable = audio_starts_with_the_source(shared).await;
                return usable.then_some(InputFeed::Cut { file, cut });
            }
            // ffmpeg finds nothing near the start of a pipe that it already
            // read: with a sound apart, the window would go on without picture.
            CutState::Indexed if shared.acquired.audio.is_none() => {
                return Some(InputFeed::Indexed(source.clone()));
            }
            CutState::Waiting => tokio::time::sleep(CUT_POLL).await,
            CutState::Indexed | CutState::Unusable => return None,
        }
    }
    None
}

/// Whether a sound in its own file starts at zero: it keeps its dates next to a
/// cut, which starts there.
async fn audio_starts_with_the_source(shared: &Shared) -> bool {
    let Some(audio) = &shared.acquired.audio else {
        return true;
    };
    let probed = shared.processes.probe_growing(&shared.config, audio).await;
    probed
        .ok()
        .and_then(|probed| probed.start_sec)
        .is_some_and(|start| micros(start).unsigned_abs() <= MAX_AUDIO_START_US)
}

/// Seconds as microseconds.
fn micros(seconds: f64) -> i64 {
    (seconds * 1_000_000.0).round() as i64
}

/// Searches what was received of `file`.
async fn advance(search: &mut CutSearch, file: &GrowingFile) -> CutState {
    let mut next = search.clone();
    let path = file.path().to_path_buf();
    // In this order: what was received of a finished file is all of it.
    let finished = file.is_finished();
    let received = file.received();
    let searched = tokio::task::spawn_blocking(move || {
        let state = match std::fs::File::open(path) {
            Ok(mut file) => next.advance(&mut file, received, finished),
            Err(_) => CutState::Unusable,
        };
        (next, state)
    });
    match searched.await {
        Ok((next, state)) => {
            *search = next;
            state
        }
        Err(_) => CutState::Unusable,
    }
}

/// Aborts a meter when one was started.
fn abort_meter(meter: Option<&dyn LiveMeter>) {
    if let Some(meter) = meter {
        meter.abort();
    }
}

/// Whether this source has an audio track to measure.
///
/// A split source always does: its probed main file is the video-only track,
/// and the separate audio track is acquired next to it.
fn source_has_audio(split: bool, probed: &ProbeInfo) -> bool {
    split || probed.has_audio
}

/// Whether the treatment would encode on the CPU, which cannot keep up live.
fn is_cpu_encode(treatment: &VideoTreatment) -> bool {
    matches!(
        treatment,
        VideoTreatment::Encode { encoder, .. } if encoder != NVENC_ENCODER
    )
}

/// Whether the treatment is an NVENC encode (the one bounded by a permit).
pub(crate) fn is_nvenc_encode(treatment: &VideoTreatment) -> bool {
    matches!(
        treatment,
        VideoTreatment::Encode { encoder, .. } if encoder == NVENC_ENCODER
    )
}

/// Rejects a window whose acquisition was failed or aborted.
async fn ensure_acquisition_usable(shared: &Shared) -> MediaResult<()> {
    for file in [Some(&shared.acquired.main), shared.acquired.audio.as_ref()] {
        let Some(file) = file else {
            continue;
        };
        if !file.is_finished() {
            continue;
        }
        // An aborted file records no failure, and its spool is removed: feeding
        // it would hand ffmpeg a deleted path.
        if file.wait_finished().await.is_err() || !file.path().exists() {
            return Err(unsupported("la source progressive a été interrompue"));
        }
    }
    Ok(())
}

/// Error of an impossible intermediate state (never expected).
fn internal_state() -> MediaError {
    MediaError::new(
        MediaErrorCode::TranscodeFailed,
        "état interne incohérent de la normalisation progressive",
    )
}

/// Path of a new normalized output (`normalized-<n>.mp4`, `.mp3` without video).
fn normalized_path(spool_dir: &Path, no_video: bool) -> PathBuf {
    let sequence = NORMALIZED_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let extension = if no_video { "mp3" } else { "mp4" };
    spool_dir.join(format!("normalized-{sequence}.{extension}"))
}

/// Plan variant name used by the opening log.
fn source_kind(plan: &AcquirePlan) -> &'static str {
    match plan {
        AcquirePlan::Split { .. } => "split",
        AcquirePlan::Http { .. } => "http",
        AcquirePlan::YtdlpSingle { .. } => "ytdlp",
        AcquirePlan::Borrowed(_) => "upload",
    }
}

/// Log name of a decision.
fn outcome_name(outcome: &NormalizedOutcome) -> &'static str {
    match outcome {
        NormalizedOutcome::Exact { .. } => "exact",
        NormalizedOutcome::Estimated { .. } => "estimated",
    }
}

/// Log name of where a window starts to read.
fn origin_name(inputs: &OutputInputs) -> &'static str {
    let main = match inputs {
        OutputInputs::Single { from } => from,
        OutputInputs::Split { video, .. } => video,
        OutputInputs::Normalized { .. } => return "output",
    };
    match main {
        InputFeed::Stdin(_) => "start",
        InputFeed::Indexed(_) => "index",
        InputFeed::Cut { .. } => "keyframe",
        InputFeed::File(_) => "file",
    }
}

/// Log name of a video treatment.
fn treatment_name(treatment: &VideoTreatment) -> &'static str {
    match treatment {
        VideoTreatment::Copy => "copy",
        VideoTreatment::Encode { .. } => "encode",
        VideoTreatment::NoVideo => "none",
    }
}

/// Gain of a level, for the logs.
pub(super) fn level_gain_db(level: &AudioLevel) -> f64 {
    match level {
        AudioLevel::Keep | AudioLevel::Loudnorm(_) => 0.0,
        AudioLevel::Gain { gain_db, .. } => *gain_db,
    }
}

/// Error of a source that cannot be played normalized live.
fn unsupported(message: &str) -> MediaError {
    MediaError::new(MediaErrorCode::UnsupportedSource, message)
}
