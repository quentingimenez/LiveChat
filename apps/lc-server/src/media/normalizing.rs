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
    plan_video_treatment, FragmentedJob, FragmentedOutput, InputFeed, OutputInputs, VideoTreatment,
};
use lc_media::growing::{growing_file, GrowingFile, GrowingWriter};
use lc_media::loudness_live::{
    decide_gain, GainDecision, GainPolicy, LoudnessMeter, LoudnessProgress,
};
use lc_media::probe::{probe, ProbeInfo};
use lc_media::stream::ProgressiveHead;
use lc_media::transcode::{has_nvenc, AudioLevel, AUDIO_MIME, NVENC_ENCODER, VIDEO_MIME};
use tokio::sync::{watch, OnceCell};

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
        if config.video.encoder == VideoEncoder::LibX264 {
            return false;
        }
        let available = self
            .nvenc
            .get_or_init(|| has_nvenc(&config.tools.ffmpeg, config.download.timeout))
            .await;
        *available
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
    meter: Option<Box<dyn LiveMeter>>,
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
    live: Box<dyn LiveOutput>,
    head: ProgressiveHead,
    first_generation: bool,
}

impl NormalizingSource {
    /// Acquires `plan`, decides its level and starts the normalized output.
    ///
    /// `track_sec_hint` is the duration found by the resolver; it is used when
    /// the probe has none. The returned source holds the first output; its
    /// [`ProgressiveSource::window`] opens later outputs without measuring
    /// again. Any error aborts every process and file already started, so the
    /// caller can fall back to the full ingestion.
    pub async fn open(
        processes: Arc<dyn MediaProcesses>,
        config: &MediaConfig,
        plan: AcquirePlan,
        spool_dir: &Path,
        policy: GainPolicy,
        track_sec_hint: Option<f64>,
    ) -> MediaResult<Arc<NormalizingSource>> {
        let started = std::time::Instant::now();
        let source_kind = source_kind(&plan);
        let split = matches!(&plan, AcquirePlan::Split { .. });

        let acquired = processes.start_acquisition(plan, config, spool_dir).await?;
        let probed = match processes.probe_growing(config, &acquired.main).await {
            Ok(probed) => probed,
            Err(error) => {
                abort_acquisition(&acquired);
                return Err(error);
            }
        };

        let has_audio = split || probed.has_audio;
        let meter = if !config.video.audio_normalize || !has_audio {
            None
        } else {
            let input = acquired.audio.as_ref().unwrap_or(&acquired.main).clone();
            match processes.spawn_meter(config, input) {
                Ok(meter) => Some(meter),
                Err(error) => {
                    abort_acquisition(&acquired);
                    return Err(error);
                }
            }
        };

        // A CPU encode cannot keep up with live playback. Only ask the
        // capability when the source actually needs an encode.
        let treatment = plan_video_treatment(&probed, config, false);
        let treatment = if matches!(treatment, VideoTreatment::Encode { .. }) {
            let nvenc = processes.nvenc_available(config).await;
            plan_video_treatment(&probed, config, nvenc)
        } else {
            treatment
        };
        if let VideoTreatment::Encode { encoder, .. } = &treatment {
            if encoder != NVENC_ENCODER {
                abort_meter(meter.as_deref());
                abort_acquisition(&acquired);
                return Err(unsupported(
                    "l'encodage vidéo processeur ne peut pas suivre la lecture en direct",
                ));
            }
        }

        let track_sec = probed.duration_sec.or(track_sec_hint);
        let (level, outcome) =
            match meter.as_ref() {
                None => (
                    AudioLevel::Keep,
                    NormalizedOutcome::Exact {
                        level: AudioLevel::Keep,
                    },
                ),
                Some(meter) => {
                    let decision =
                        match decide(meter.as_ref(), config, split, track_sec, &policy, &acquired)
                            .await
                        {
                            Ok(decision) => decision,
                            Err(error) => {
                                abort_meter(Some(meter.as_ref()));
                                abort_acquisition(&acquired);
                                return Err(error);
                            }
                        };
                    match decision {
                        GainDecision::Exact(level) => {
                            let outcome = NormalizedOutcome::Exact {
                                level: level.clone(),
                            };
                            (level, outcome)
                        }
                        GainDecision::Estimated(level) => {
                            let outcome = NormalizedOutcome::Estimated {
                                level: level.clone(),
                            };
                            (level, outcome)
                        }
                        GainDecision::Wait | GainDecision::Unmeasurable => {
                            abort_meter(Some(meter.as_ref()));
                            abort_acquisition(&acquired);
                            return Err(unsupported("le niveau sonore n'a pas pu être décidé"));
                        }
                    }
                }
            };

        let inputs = match &acquired.audio {
            Some(audio) => {
                if let Err(error) = audio.wait_finished().await {
                    abort_meter(meter.as_deref());
                    abort_acquisition(&acquired);
                    return Err(error);
                }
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
        let (writer, output) = match growing_file(normalized_path(spool_dir, no_video)) {
            Ok(pair) => pair,
            Err(error) => {
                abort_meter(meter.as_deref());
                abort_acquisition(&acquired);
                return Err(error);
            }
        };
        let job = FragmentedJob {
            inputs,
            start_cs: 0,
            video: treatment.clone(),
            level: level.clone(),
        };
        let live = match processes.spawn_fragmented(config, job, writer) {
            Ok(live) => live,
            Err(error) => {
                output.abort();
                abort_meter(meter.as_deref());
                abort_acquisition(&acquired);
                return Err(error);
            }
        };
        if let Err(error) = live.first_fragment().await {
            live.abort();
            output.abort();
            abort_meter(meter.as_deref());
            abort_acquisition(&acquired);
            return Err(error);
        }

        tracing::info!(
            source_kind,
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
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

        Ok(Arc::new(NormalizingSource {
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
        }))
    }

    /// Opens a new output of the same source at `start_cs`.
    async fn window_at(&self, start_cs: u64) -> MediaResult<Arc<dyn ProgressiveSource>> {
        let shared = &self.shared;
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
        let no_video = shared.treatment == VideoTreatment::NoVideo;
        let (writer, output) = growing_file(normalized_path(&shared.spool_dir, no_video))?;
        let job = FragmentedJob {
            inputs,
            start_cs,
            video: shared.treatment.clone(),
            level: shared.level.clone(),
        };
        let live = match shared
            .processes
            .spawn_fragmented(&shared.config, job, writer)
        {
            Ok(live) => live,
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
    track_sec: Option<f64>,
    policy: &GainPolicy,
    acquired: &Acquired,
) -> MediaResult<GainDecision> {
    let mut progress = meter.progress();
    let started = tokio::time::Instant::now();
    let wait = async {
        loop {
            if let Some(error) = acquisition_failure(acquired) {
                return Err(error);
            }
            let decision = decide_gain(
                &progress.borrow(),
                started.elapsed(),
                track_sec,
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
fn acquisition_failure(acquired: &Acquired) -> Option<MediaError> {
    acquired
        .main
        .failure()
        .or_else(|| acquired.audio.as_ref().and_then(GrowingFile::failure))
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
