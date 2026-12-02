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
//! acquisition files: the caller then falls back to the full ingestion.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lc_media::acquire::{start_acquisition as start_acquire, AcquirePlan, Acquired};
use lc_media::config::{MediaConfig, VideoEncoder};
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::fragmented::{
    plan_video_treatment, window_video_treatment, FragmentedJob, FragmentedOutput, InputFeed,
    OutputInputs, VideoTreatment,
};
use lc_media::growing::{growing_file, GrowingFile, GrowingWriter};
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
        let first = probe(&config.tools.ffprobe, file.path(), config.download.timeout).await;
        if first.is_ok() || file.is_finished() {
            return first;
        }
        // An MP4 whose index sits at the end cannot be probed from its head:
        // waiting for more bytes lets the retry decide, or fail as wanted.
        wait_for_bytes_or_end(file, PROBE_RETRY_BYTES).await;
        probe(&config.tools.ffprobe, file.path(), config.download.timeout).await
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
}

/// [`MediaProcesses`] that bounds NVENC encodes with a shared semaphore.
///
/// Every other process is delegated unchanged. An encode whose treatment is
/// [`VideoTreatment::Encode`] with [`NVENC_ENCODER`] takes a permit before the
/// process starts; the permit is held by the returned [`LiveOutput`] and
/// released when it is dropped. Copy and audio-only outputs take none.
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
        let needs_nvenc = matches!(
            &job.video,
            VideoTreatment::Encode { encoder, .. } if encoder == NVENC_ENCODER
        );
        if !needs_nvenc {
            return self.inner.spawn_fragmented(config, job, out);
        }
        let permit = self
            .nvenc
            .clone()
            .try_acquire_owned()
            .map_err(|_| unsupported("trop d'encodages NVENC simultanés"))?;
        let live = self.inner.spawn_fragmented(config, job, out)?;
        Ok(Box::new(PermitOutput {
            inner: live,
            _permit: permit,
        }))
    }

    async fn nvenc_available(&self, config: &MediaConfig) -> bool {
        self.inner.nvenc_available(config).await
    }

    fn encode_slot_available(&self) -> bool {
        self.nvenc.available_permits() > 0
    }
}

/// A normalized output holding the NVENC permit of its encode.
struct PermitOutput {
    /// The output that really runs.
    inner: Box<dyn LiveOutput>,
    /// Released when this output is dropped.
    _permit: OwnedSemaphorePermit,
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

/// Waits for `bytes` bytes, or for the file to end, whichever comes first.
async fn wait_for_bytes_or_end(file: &GrowingFile, bytes: u64) {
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
    spool_dir: PathBuf,
}

/// A progressive source that plays a normalized output while it is written.
pub struct NormalizingSource {
    shared: Arc<Shared>,
    output: GrowingFile,
    live: Arc<dyn LiveOutput>,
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
            abort_acquisition(acquired);
        }
    }
}

impl NormalizingSource {
    /// Acquires `plan`, decides its level and starts the normalized output.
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
        plan: AcquirePlan,
        spool_dir: &Path,
        policy: GainPolicy,
        track_sec_hint: Option<f64>,
    ) -> MediaResult<Arc<NormalizingSource>> {
        let log_started = std::time::Instant::now();
        let source_kind = source_kind(&plan);
        let split = matches!(&plan, AcquirePlan::Split { .. });
        let mut guard = OpenGuard::default();

        let acquired = processes.start_acquisition(plan, config, spool_dir).await?;
        guard.acquired = Some(Acquired {
            main: acquired.main.clone(),
            audio: acquired.audio.clone(),
        });

        // The meter starts before the probe, and the decision budget counts
        // from this moment: a slow probe cannot delay the first fragment.
        let meter: Option<Arc<dyn LiveMeter>> = if config.video.audio_normalize {
            let input = acquired.audio.as_ref().unwrap_or(&acquired.main).clone();
            Some(Arc::from(processes.spawn_meter(config, input)?))
        } else {
            None
        };
        guard.meter = meter.as_ref().map(Arc::clone);
        let decision_started = tokio::time::Instant::now();
        let (track_sec_tx, track_sec) = watch::channel(track_sec_hint);

        // The probe and the gain decision run together. The probe publishes the
        // duration it finds, starts the NVENC check as soon as the treatment
        // needs one, and lets a CPU refusal or a probe error abort at once.
        let (probed, treatment, decision) = async {
            let probe = async {
                let probed = processes.probe_growing(config, &acquired.main).await?;
                let _sent = track_sec_tx.send(probed.duration_sec.or(track_sec_hint));
                let planned = plan_video_treatment(&probed, config, false);
                let treatment = if matches!(planned, VideoTreatment::Encode { .. }) {
                    plan_video_treatment(&probed, config, processes.nvenc_available(config).await)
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

        let no_video = treatment == VideoTreatment::NoVideo;
        let (writer, output) = growing_file(normalized_path(spool_dir, no_video))?;
        guard.output = Some(output.clone());
        let job = FragmentedJob {
            inputs,
            start_cs: 0,
            video: treatment.clone(),
            level: level.clone(),
        };
        let live: Arc<dyn LiveOutput> = Arc::from(processes.spawn_fragmented(config, job, writer)?);
        guard.live = Some(Arc::clone(&live));
        live.first_fragment().await?;

        tracing::info!(
            source_kind,
            elapsed_ms = u64::try_from(log_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            decision = outcome_name(&outcome),
            gain_db = level_gain_db(&level),
            video = treatment_name(&treatment),
            "progressive: first fragment"
        );

        let head = ProgressiveHead {
            content_type: if no_video { AUDIO_MIME } else { VIDEO_MIME }.to_string(),
            total_bytes: None,
            duration_cs: probed
                .duration_cs()
                .or_else(|| hint_duration_cs(track_sec_hint)),
            width: probed.width.map(i64::from),
            height: probed.height.map(i64::from),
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
                spool_dir: spool_dir.to_path_buf(),
            }),
            output,
            live,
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
        let inputs = match &shared.acquired.audio {
            Some(audio) => {
                audio.wait_finished().await?;
                OutputInputs::Split {
                    video: feed(&shared.acquired.main),
                    audio: audio.path().to_path_buf(),
                }
            }
            None => OutputInputs::Single {
                from: feed(&shared.acquired.main),
            },
        };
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
        let no_video = video == VideoTreatment::NoVideo;
        let (writer, output) = growing_file(normalized_path(&shared.spool_dir, no_video))?;
        let job = FragmentedJob {
            inputs,
            start_cs,
            video: video.clone(),
            level: shared.level.clone(),
        };
        let live: Arc<dyn LiveOutput> =
            match shared
                .processes
                .spawn_fragmented(&shared.config, job, writer)
            {
                Ok(live) => Arc::from(live),
                Err(error) => {
                    output.abort();
                    return Err(error);
                }
            };
        if let Err(error) = live.first_fragment().await {
            live.abort();
            output.abort();
            return Err(error);
        }
        tracing::info!(
            start_cs,
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            video = treatment_name(&video),
            "progressive: window"
        );
        let head = ProgressiveHead {
            content_type: if no_video { AUDIO_MIME } else { VIDEO_MIME }.to_string(),
            total_bytes: None,
            duration_cs: self.head.duration_cs,
            width: shared.probed.width.map(i64::from),
            height: shared.probed.height.map(i64::from),
        };
        Ok(Arc::new(NormalizingSource {
            shared: Arc::clone(shared),
            output,
            live,
            head,
            first_generation: false,
        }))
    }
}

impl Drop for NormalizingSource {
    fn drop(&mut self) {
        // A generation that is dropped without abort() must not leave its own
        // ffmpeg process and spool behind. The first generation keeps its
        // explicit abort() semantics: the shared meter and acquisition are not
        // touched here.
        self.live.abort();
        self.output.abort();
    }
}

#[async_trait]
impl ProgressiveSource for NormalizingSource {
    fn head(&self) -> &ProgressiveHead {
        &self.head
    }

    fn spool_path(&self) -> &Path {
        self.output.path()
    }

    fn received_bytes(&self) -> u64 {
        self.output.received()
    }

    fn is_finished(&self) -> bool {
        self.output.is_finished()
    }

    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        self.output.read_at(offset, max).await
    }

    async fn finish(&self) -> MediaResult<u64> {
        self.output.wait_finished().await
    }

    fn abort(&self) {
        self.live.abort();
        self.output.abort();
        if self.first_generation {
            if let Some(meter) = &self.shared.meter {
                meter.abort();
            }
            abort_acquisition(&self.shared.acquired);
        }
    }

    fn stop_output(&self) {
        self.live.abort();
        self.output.abort();
    }

    async fn window(&self, start_cs: u64) -> MediaResult<Arc<dyn ProgressiveSource>> {
        self.window_at(start_cs).await
    }

    fn outcome(&self) -> Option<NormalizedOutcome> {
        Some(self.shared.outcome.clone())
    }

    fn finalize_inputs(&self) -> Option<FinalizeInputs> {
        Some(FinalizeInputs {
            output: self.output.path().to_path_buf(),
            main: self.shared.acquired.main.path().to_path_buf(),
            audio: self
                .shared
                .acquired
                .audio
                .as_ref()
                .map(|audio| audio.path().to_path_buf()),
        })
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
    if file.is_finished() && file.failure().is_none() {
        InputFeed::File(file.path().to_path_buf())
    } else {
        InputFeed::Stdin(file.clone())
    }
}

/// Aborts both acquisition files, if any.
fn abort_acquisition(acquired: &Acquired) {
    acquired.main.abort();
    if let Some(audio) = &acquired.audio {
        audio.abort();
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
fn is_nvenc_encode(treatment: &VideoTreatment) -> bool {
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
        AcquirePlan::Growing(_) => "growing",
    }
}

/// Log name of a decision.
fn outcome_name(outcome: &NormalizedOutcome) -> &'static str {
    match outcome {
        NormalizedOutcome::Exact { .. } => "exact",
        NormalizedOutcome::Estimated { .. } => "estimated",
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

/// Gain of a level, for the opening log.
fn level_gain_db(level: &AudioLevel) -> f64 {
    match level {
        AudioLevel::Keep | AudioLevel::Loudnorm(_) => 0.0,
        AudioLevel::Gain { gain_db, .. } => *gain_db,
    }
}

/// Centiseconds of a resolver duration hint.
fn hint_duration_cs(track_sec: Option<f64>) -> Option<i64> {
    track_sec
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map(|seconds| (seconds * 100.0).round().max(1.0) as i64)
}

/// Error of a source that cannot be played normalized live.
fn unsupported(message: &str) -> MediaError {
    MediaError::new(MediaErrorCode::UnsupportedSource, message)
}
