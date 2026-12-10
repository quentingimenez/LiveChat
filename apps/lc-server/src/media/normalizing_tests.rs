//! What these tests protect: a progressive source only starts its normalized
//! output once the level is decided (exact for a split source, estimated after
//! the budget for a single one), never measures twice when a window restarts
//! the output, refuses a CPU encode that could not keep up, keeps the level
//! untouched when normalization is off or there is no audio, and aborts every
//! process and spool on the fallback paths. They also pin the order that keeps
//! the first fragment early: the meter and its budget start before the probe,
//! the probe runs while the decision waits, and dropping or cancelling an
//! opening or a window still tears its processes down. Without this contract
//! the overlay would play an unnormalized stream, wait an extra probe before
//! the first fragment, or leak a meter, an ffmpeg process and its spool.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lc_media::acquire::{AcquirePlan, Acquired, BorrowedFile, SourcePlan};
use lc_media::card_overlay::{CardOverlay, ProgressiveCard, CARD_DIR_PREFIX};
use lc_media::config::MediaConfig;
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::fragment_cut::FragmentCut;
use lc_media::fragmented::{FragmentedJob, InputFeed, OutputInputs, VideoTreatment};
use lc_media::growing::{growing_file, GrowingFile, GrowingWriter};
use lc_media::loudness_live::{GainPolicy, LoudnessProgress};
use lc_media::probe::ProbeInfo;
use lc_media::transcode::{AudioLevel, AUDIO_MIME, NVENC_ENCODER};
use tempfile::TempDir;
use tokio::sync::{watch, Semaphore};

use lc_domain::VideoCrop;
use lc_media::crop::CropVerdict;

use super::normalizing::{
    FfmpegProcesses, LiveCrop, LiveMeter, LiveOutput, MediaProcesses, NormalizedOutcome,
    NormalizingSource, PermitProcesses, CROP_GRACE,
};
use super::progressive::{NormalizingOpener, ProgressiveOpener, ProgressiveSource};

/// How the inputs of a recorded fragmented job were fed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputsKind {
    SingleStdin,
    SingleFile,
    SingleIndexed,
    SingleCut,
    SplitStdin,
    SplitFile,
    SplitIndexed,
    SplitCut,
    Normalized,
}

/// One job handed to the fake fragmented process.
#[derive(Clone, Debug)]
struct RecordedJob {
    start_cs: u64,
    level: AudioLevel,
    inputs: InputsKind,
    /// File entered by the job, and where.
    cut: Option<(PathBuf, FragmentCut)>,
    /// Where the clock of a split source starts, microseconds.
    origin_us: Option<i64>,
    video: VideoTreatment,
    /// Size of the card laid over the video, if any.
    card: Option<(u32, u32)>,
}

/// Growing files of one fake acquisition.
#[derive(Default)]
struct FakeState {
    main_file: Option<GrowingFile>,
    audio_file: Option<GrowingFile>,
    main_writer: Option<GrowingWriter>,
    audio_writer: Option<GrowingWriter>,
}

/// Scriptable [`MediaProcesses`] with no ffmpeg and no network.
struct FakeProcesses {
    probe: ProbeInfo,
    probe_delay: Duration,
    probe_error: Option<MediaError>,
    nvenc: AtomicBool,
    encode_slot: AtomicBool,
    state: Mutex<FakeState>,
    meter_sender: Mutex<Option<watch::Sender<LoudnessProgress>>>,
    meter_count: AtomicUsize,
    meter_inputs: Mutex<Vec<PathBuf>>,
    meter_aborts: Arc<AtomicUsize>,
    jobs: Mutex<Vec<RecordedJob>>,
    output_writers: Mutex<Vec<Arc<tokio::sync::Mutex<Option<GrowingWriter>>>>>,
    output_aborts: Arc<AtomicUsize>,
    /// What was already received of the main file.
    main_bytes: Vec<u8>,
    /// What each output writes first.
    output_bytes: Vec<u8>,
    first_fragment_fails: bool,
    /// Windows that enter something never produce their first fragment.
    entered_window_fails: bool,
    /// When the audio file starts.
    audio_start_sec: Option<f64>,
    /// Later outputs never produce their first fragment.
    first_fragment_hangs: AtomicBool,
    sequence: AtomicUsize,
    /// What the crop reading concludes, and after how long (`None`: no reading).
    crop: Option<(CropVerdict, Duration)>,
    /// Files the crop readings were given.
    crop_inputs: Mutex<Vec<PathBuf>>,
}

impl FakeProcesses {
    fn new(probe: ProbeInfo) -> Self {
        Self {
            probe,
            probe_delay: Duration::ZERO,
            probe_error: None,
            nvenc: AtomicBool::new(true),
            encode_slot: AtomicBool::new(true),
            state: Mutex::new(FakeState::default()),
            meter_sender: Mutex::new(None),
            meter_count: AtomicUsize::new(0),
            meter_inputs: Mutex::new(Vec::new()),
            meter_aborts: Arc::new(AtomicUsize::new(0)),
            jobs: Mutex::new(Vec::new()),
            output_writers: Mutex::new(Vec::new()),
            output_aborts: Arc::new(AtomicUsize::new(0)),
            main_bytes: b"main-bytes of no MP4".to_vec(),
            output_bytes: b"fragment of no MP4".to_vec(),
            first_fragment_fails: false,
            entered_window_fails: false,
            audio_start_sec: Some(0.0),
            first_fragment_hangs: AtomicBool::new(false),
            sequence: AtomicUsize::new(0),
            crop: None,
            crop_inputs: Mutex::new(Vec::new()),
        }
    }

    fn with_crop(mut self, verdict: CropVerdict, after: Duration) -> Self {
        self.crop = Some((verdict, after));
        self
    }

    fn crop_inputs(&self) -> Vec<PathBuf> {
        self.crop_inputs.lock().unwrap().clone()
    }

    fn with_nvenc(self, available: bool) -> Self {
        self.nvenc.store(available, Ordering::SeqCst);
        self
    }

    fn with_encode_slot(self, available: bool) -> Self {
        self.encode_slot.store(available, Ordering::SeqCst);
        self
    }

    fn with_main(mut self, bytes: Vec<u8>) -> Self {
        self.main_bytes = bytes;
        self
    }

    fn with_output(mut self, bytes: Vec<u8>) -> Self {
        self.output_bytes = bytes;
        self
    }

    fn with_probe_delay(mut self, delay: Duration) -> Self {
        self.probe_delay = delay;
        self
    }

    fn with_probe_error(mut self, error: MediaError) -> Self {
        self.probe_error = Some(error);
        self
    }

    fn with_entered_window_failure(mut self) -> Self {
        self.entered_window_fails = true;
        self
    }

    fn with_audio_start(mut self, seconds: Option<f64>) -> Self {
        self.audio_start_sec = seconds;
        self
    }

    fn with_first_fragment_failure(mut self) -> Self {
        self.first_fragment_fails = true;
        self
    }

    fn meter_count(&self) -> usize {
        self.meter_count.load(Ordering::SeqCst)
    }

    fn meter_inputs(&self) -> Vec<PathBuf> {
        self.meter_inputs.lock().unwrap().clone()
    }

    fn meter_aborts(&self) -> usize {
        self.meter_aborts.load(Ordering::SeqCst)
    }

    fn output_aborts(&self) -> usize {
        self.output_aborts.load(Ordering::SeqCst)
    }

    fn jobs(&self) -> Vec<RecordedJob> {
        self.jobs.lock().unwrap().clone()
    }

    fn meter_sender(&self) -> Option<watch::Sender<LoudnessProgress>> {
        self.meter_sender.lock().unwrap().clone()
    }

    fn main_file(&self) -> GrowingFile {
        self.state
            .lock()
            .unwrap()
            .main_file
            .clone()
            .expect("main growing file")
    }

    fn audio_file(&self) -> Option<GrowingFile> {
        self.state.lock().unwrap().audio_file.clone()
    }

    fn complete_main(&self) {
        let writer = self.state.lock().unwrap().main_writer.take();
        if let Some(writer) = writer {
            writer.complete();
        }
    }

    fn fail_main(&self) {
        let writer = self.state.lock().unwrap().main_writer.take();
        if let Some(writer) = writer {
            writer.fail(MediaError::new(MediaErrorCode::DownloadFailed, "cut"));
        }
    }

    fn complete_audio(&self) {
        let writer = self.state.lock().unwrap().audio_writer.take();
        if let Some(writer) = writer {
            writer.complete();
        }
    }

    /// The download goes on.
    async fn grow_main(&self, bytes: &[u8]) {
        let writer = self.state.lock().unwrap().main_writer.take();
        let mut writer = writer.expect("main writer");
        writer.append(bytes).await.expect("append");
        self.state.lock().unwrap().main_writer = Some(writer);
    }

    /// The writer of the first output.
    async fn first_output_writer(&self) -> tokio::sync::OwnedMutexGuard<Option<GrowingWriter>> {
        let writer = Arc::clone(&self.output_writers.lock().unwrap()[0]);
        writer.lock_owned().await
    }

    /// The first output goes on.
    async fn grow_first_output(&self, bytes: &[u8]) {
        let mut writer = self.first_output_writer().await;
        let writer = writer.as_mut().expect("first output writer");
        writer.append(bytes).await.expect("append");
    }

    async fn take_output_writer(&self) -> Option<GrowingWriter> {
        let writers = self.output_writers.lock().unwrap().clone();
        for writer in writers {
            let mut slot = writer.lock().await;
            if let Some(writer) = slot.take() {
                return Some(writer);
            }
        }
        None
    }
}

#[async_trait]
impl MediaProcesses for FakeProcesses {
    async fn start_acquisition(
        &self,
        plan: AcquirePlan,
        _config: &MediaConfig,
        dir: &Path,
    ) -> MediaResult<Acquired> {
        if let AcquirePlan::Borrowed(borrowed) = plan {
            self.state.lock().unwrap().main_file = Some(borrowed.file.clone());
            return Ok(Acquired {
                main: borrowed.file,
                audio: None,
                owner: Some(borrowed.owner),
            });
        }
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst);
        let (mut main_writer, main_file) =
            growing_file(dir.join(format!("fake-{sequence}-main.bin"))).expect("main spool");
        main_writer
            .append(&self.main_bytes)
            .await
            .expect("main append");
        let audio = if matches!(&plan, AcquirePlan::Split { .. }) {
            let (mut audio_writer, audio_file) =
                growing_file(dir.join(format!("fake-{sequence}-audio.bin"))).expect("audio spool");
            audio_writer
                .append(b"audio-bytes")
                .await
                .expect("audio append");
            let mut state = self.state.lock().unwrap();
            state.audio_writer = Some(audio_writer);
            state.audio_file = Some(audio_file.clone());
            Some(audio_file)
        } else {
            None
        };
        let mut state = self.state.lock().unwrap();
        state.main_writer = Some(main_writer);
        state.main_file = Some(main_file.clone());
        Ok(Acquired {
            main: main_file,
            audio,
            owner: None,
        })
    }

    fn spawn_meter(
        &self,
        _config: &MediaConfig,
        input: GrowingFile,
    ) -> MediaResult<Box<dyn LiveMeter>> {
        self.meter_count.fetch_add(1, Ordering::SeqCst);
        self.meter_inputs
            .lock()
            .unwrap()
            .push(input.path().to_path_buf());
        let (sender, receiver) = watch::channel(LoudnessProgress {
            measured_sec: 0.0,
            integrated_lufs: None,
            sample_peak_dbfs: None,
            complete: false,
            failed: false,
        });
        *self.meter_sender.lock().unwrap() = Some(sender);
        Ok(Box::new(FakeMeter {
            progress: receiver,
            aborts: Arc::clone(&self.meter_aborts),
        }))
    }

    async fn probe_growing(
        &self,
        _config: &MediaConfig,
        file: &GrowingFile,
    ) -> MediaResult<ProbeInfo> {
        if let Some(error) = &self.probe_error {
            return Err(error.clone());
        }
        if !self.probe_delay.is_zero() {
            tokio::time::sleep(self.probe_delay).await;
        }
        let mut probe = self.probe.clone();
        if self
            .audio_file()
            .is_some_and(|audio| audio.path() == file.path())
        {
            probe.start_sec = self.audio_start_sec;
        }
        Ok(probe)
    }

    fn spawn_fragmented(
        &self,
        _config: &MediaConfig,
        job: FragmentedJob,
        out: GrowingWriter,
    ) -> MediaResult<Box<dyn LiveOutput>> {
        let (feed, split) = match &job.inputs {
            OutputInputs::Single { from } => (Some(from), false),
            OutputInputs::Split { video, .. } => (Some(video), true),
            OutputInputs::Normalized { .. } => (None, false),
        };
        let inputs = match (feed, split) {
            (None, _) => InputsKind::Normalized,
            (Some(InputFeed::Stdin(_)), false) => InputsKind::SingleStdin,
            (Some(InputFeed::File(_)), false) => InputsKind::SingleFile,
            (Some(InputFeed::Indexed(_)), false) => InputsKind::SingleIndexed,
            (Some(InputFeed::Cut { .. }), false) => InputsKind::SingleCut,
            (Some(InputFeed::Stdin(_)), true) => InputsKind::SplitStdin,
            (Some(InputFeed::File(_)), true) => InputsKind::SplitFile,
            (Some(InputFeed::Indexed(_)), true) => InputsKind::SplitIndexed,
            (Some(InputFeed::Cut { .. }), true) => InputsKind::SplitCut,
        };
        let entered = !matches!(
            inputs,
            InputsKind::SingleStdin
                | InputsKind::SingleFile
                | InputsKind::SplitStdin
                | InputsKind::SplitFile
        );
        let cut = match (&job.inputs, feed) {
            (OutputInputs::Normalized { output: file, cut }, _)
            | (_, Some(InputFeed::Cut { file, cut })) => Some((file.path().to_path_buf(), *cut)),
            _ => None,
        };
        let origin_us = match &job.inputs {
            OutputInputs::Split { origin_us, .. } => Some(*origin_us),
            _ => None,
        };
        self.jobs.lock().unwrap().push(RecordedJob {
            start_cs: job.start_cs,
            level: job.level,
            inputs,
            cut,
            origin_us,
            video: job.video,
            card: job.card.as_ref().map(|card| (card.width(), card.height())),
        });
        let writer = Arc::new(tokio::sync::Mutex::new(Some(out)));
        self.output_writers
            .lock()
            .unwrap()
            .push(Arc::clone(&writer));
        Ok(Box::new(FakeOutput {
            writer,
            aborts: Arc::clone(&self.output_aborts),
            bytes: self.output_bytes.clone(),
            fail_first_fragment: self.first_fragment_fails
                || (entered && self.entered_window_fails),
            hang_first_fragment: self.first_fragment_hangs.load(Ordering::SeqCst),
        }))
    }

    async fn nvenc_available(&self, _config: &MediaConfig) -> bool {
        self.nvenc.load(Ordering::SeqCst)
    }

    fn encode_slot_available(&self) -> bool {
        self.encode_slot.load(Ordering::SeqCst)
    }

    fn spawn_crop_detector(
        &self,
        _config: &MediaConfig,
        input: GrowingFile,
    ) -> Option<Box<dyn LiveCrop>> {
        let (verdict, after) = self.crop?;
        self.crop_inputs
            .lock()
            .unwrap()
            .push(input.path().to_path_buf());
        Some(Box::new(FakeCrop { verdict, after }))
    }
}

/// Fake crop reading that concludes after a scripted delay.
struct FakeCrop {
    verdict: CropVerdict,
    after: Duration,
}

#[async_trait]
impl LiveCrop for FakeCrop {
    async fn verdict(&self) -> CropVerdict {
        tokio::time::sleep(self.after).await;
        self.verdict
    }
}

/// Fake meter whose progress the test scripts.
struct FakeMeter {
    progress: watch::Receiver<LoudnessProgress>,
    aborts: Arc<AtomicUsize>,
}

impl LiveMeter for FakeMeter {
    fn progress(&self) -> watch::Receiver<LoudnessProgress> {
        self.progress.clone()
    }

    fn abort(&self) {
        self.aborts.fetch_add(1, Ordering::SeqCst);
    }
}

/// Fake output that writes a few canned bytes and reports success.
struct FakeOutput {
    writer: Arc<tokio::sync::Mutex<Option<GrowingWriter>>>,
    aborts: Arc<AtomicUsize>,
    bytes: Vec<u8>,
    fail_first_fragment: bool,
    hang_first_fragment: bool,
}

#[async_trait]
impl LiveOutput for FakeOutput {
    async fn first_fragment(&self) -> MediaResult<()> {
        if self.fail_first_fragment {
            return Err(MediaError::new(
                MediaErrorCode::TranscodeFailed,
                "first fragment failed",
            ));
        }
        if self.hang_first_fragment {
            std::future::pending::<()>().await;
        }
        let mut slot = self.writer.lock().await;
        if let Some(writer) = slot.as_mut() {
            writer.append(&self.bytes).await?;
        }
        Ok(())
    }

    fn abort(&self) {
        self.aborts.fetch_add(1, Ordering::SeqCst);
    }
}

fn mp4_box(kind: [u8; 4], content: &[u8]) -> Vec<u8> {
    let size = u32::try_from(8 + content.len()).expect("small box");
    [&size.to_be_bytes()[..], &kind, content].concat()
}

fn words(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect()
}

/// Header of a fragmented MP4 with one video track, in milliseconds.
fn mp4_header() -> Vec<u8> {
    let media = [
        mp4_box(*b"mdhd", &words(&[0, 0, 0, 1_000])),
        mp4_box(*b"hdlr", &[&words(&[0, 0])[..], b"vide"].concat()),
    ]
    .concat();
    let track = [
        mp4_box(*b"tkhd", &words(&[0, 0, 0, 1])),
        mp4_box(*b"mdia", &media),
    ]
    .concat();
    let moov = [
        mp4_box(*b"trak", &track),
        mp4_box(*b"mvex", &mp4_box(*b"trex", &words(&[0, 1, 1, 0, 0, 0]))),
    ]
    .concat();
    [mp4_box(*b"ftyp", b"isom"), mp4_box(*b"moov", &moov)].concat()
}

/// Start of a plain MP4 that is still being downloaded.
fn plain_mp4_start() -> Vec<u8> {
    let media = mp4_box(*b"mdat", &[0; 4_096]);
    let header = mp4_box(*b"moov", &mp4_box(*b"trak", b""));
    [mp4_box(*b"ftyp", b"isom"), header, media[..64].to_vec()].concat()
}

/// A fragment that starts with a keyframe at `seconds`.
fn mp4_fragment(seconds: u32) -> Vec<u8> {
    let traf = [
        mp4_box(*b"tfhd", &words(&[0x0002_0000, 1])),
        mp4_box(*b"tfdt", &words(&[0, seconds * 1_000])),
        mp4_box(*b"trun", &words(&[0, 1])),
    ]
    .concat();
    [
        mp4_box(*b"moof", &mp4_box(*b"traf", &traf)),
        mp4_box(*b"mdat", b"media"),
    ]
    .concat()
}

/// A fragmented MP4 with a keyframe at each of `seconds`.
fn mp4_output(seconds: &[u32]) -> Vec<u8> {
    let fragments = seconds.iter().flat_map(|second| mp4_fragment(*second));
    mp4_header().into_iter().chain(fragments).collect()
}

/// Where the fragment `index` of [`mp4_output`] is entered.
fn mp4_cut(index: usize) -> FragmentCut {
    let header_len = mp4_header().len();
    FragmentCut {
        header_len: header_len as u64,
        offset: (header_len + index * mp4_fragment(0).len()) as u64,
        start_us: 0,
    }
}

fn probe_video() -> ProbeInfo {
    ProbeInfo {
        duration_sec: Some(600.0),
        width: Some(1_280),
        height: Some(720),
        format_name: Some("mov,mp4,m4a,3gp,3g2,mj2".to_string()),
        video_codec: Some("h264".to_string()),
        audio_codec: Some("aac".to_string()),
        pixel_format: Some("yuv420p".to_string()),
        has_video: true,
        has_audio: true,
        cover: None,
        start_sec: Some(0.0),
    }
}

fn split_plan() -> AcquirePlan {
    AcquirePlan::Split {
        url: "https://www.youtube.com/watch?v=test".to_string(),
    }
}

fn single_plan() -> AcquirePlan {
    AcquirePlan::Http {
        url: "https://cdn.example.test/clip.mp4".to_string(),
        headers: Vec::new(),
    }
}

fn open_task_with_hint(
    processes: Arc<FakeProcesses>,
    config: MediaConfig,
    plan: AcquirePlan,
    dir: PathBuf,
    hint: Option<f64>,
) -> tokio::task::JoinHandle<MediaResult<Arc<NormalizingSource>>> {
    tokio::spawn(async move {
        NormalizingSource::open(
            processes,
            &config,
            plan.into(),
            &dir,
            GainPolicy::DEFAULT,
            hint,
        )
        .await
    })
}

fn open_task(
    processes: Arc<FakeProcesses>,
    config: MediaConfig,
    plan: AcquirePlan,
    dir: PathBuf,
) -> tokio::task::JoinHandle<MediaResult<Arc<NormalizingSource>>> {
    open_task_with_hint(processes, config, plan, dir, Some(600.0))
}

async fn open_direct_with_hint(
    processes: &Arc<FakeProcesses>,
    config: &MediaConfig,
    plan: AcquirePlan,
    dir: &Path,
    hint: Option<f64>,
) -> MediaResult<Arc<NormalizingSource>> {
    let processes = Arc::clone(processes) as Arc<dyn MediaProcesses>;
    NormalizingSource::open(
        processes,
        config,
        plan.into(),
        dir,
        GainPolicy::DEFAULT,
        hint,
    )
    .await
}

async fn open_direct(
    processes: &Arc<FakeProcesses>,
    config: &MediaConfig,
    plan: AcquirePlan,
    dir: &Path,
) -> MediaResult<Arc<NormalizingSource>> {
    open_direct_with_hint(processes, config, plan, dir, Some(600.0)).await
}

async fn wait_for_meter(processes: &FakeProcesses) -> watch::Sender<LoudnessProgress> {
    for _ in 0..200 {
        if let Some(sender) = processes.meter_sender() {
            return sender;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the fake meter was never spawned");
}

fn open_error(result: MediaResult<Arc<NormalizingSource>>) -> MediaError {
    match result {
        Ok(_) => panic!("the source should have fallen back"),
        Err(error) => error,
    }
}

/// A split source waits for the whole track: no output starts while the
/// measurement is partial, even past the single-source budget.
#[tokio::test(start_paused = true)]
async fn a_split_source_starts_once_the_audio_is_measured() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        split_plan(),
        dir.path().to_path_buf(),
    );

    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| {
        progress.measured_sec = 30.0;
        progress.integrated_lufs = Some(-20.0);
    });
    // The audio track is already complete: only the exact level is missing.
    processes.complete_audio();
    tokio::time::sleep(Duration::from_millis(4_100)).await;
    assert_eq!(
        processes.jobs().len(),
        0,
        "the output started before the exact level"
    );
    assert!(!task.is_finished(), "a split source was estimated");

    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");

    let outcome = source.outcome().expect("outcome");
    match &outcome {
        NormalizedOutcome::Exact {
            level: AudioLevel::Gain { gain_db, .. },
        } => assert_eq!(*gain_db, 2.0),
        other => panic!("exact gain expected, got {other:?}"),
    }
    let jobs = processes.jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        jobs[0].level,
        match outcome {
            NormalizedOutcome::Exact { level } => level,
            _ => panic!("exact outcome expected"),
        }
    );
}

/// The probed YouTube main file is the video-only track: it has no audio, but
/// the split meter lives on the separate audio track and must still run.
#[tokio::test(start_paused = true)]
async fn split_video_track_without_audio_is_still_measured() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.has_audio = false;
    probe.audio_codec = None;
    let processes = Arc::new(FakeProcesses::new(probe));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        split_plan(),
        dir.path().to_path_buf(),
    );

    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| {
        progress.measured_sec = 30.0;
        progress.integrated_lufs = Some(-20.0);
        progress.complete = true;
    });
    processes.complete_audio();
    let source = task.await.expect("task").expect("open");

    let audio_path = processes
        .audio_file()
        .expect("audio file")
        .path()
        .to_path_buf();
    assert_eq!(
        processes.meter_inputs(),
        vec![audio_path],
        "the meter must measure the separate audio track"
    );
    match source.outcome().expect("outcome") {
        NormalizedOutcome::Exact {
            level: AudioLevel::Gain { gain_db, .. },
        } => assert_eq!(gain_db, 2.0, "the measured gain must be applied"),
        other => panic!("exact gain expected, got {other:?}"),
    }
    let jobs = processes.jobs();
    assert_eq!(jobs.len(), 1);
    assert_ne!(
        jobs[0].level,
        AudioLevel::Keep,
        "the video track was un-normalized"
    );
}

/// A single source is estimated once the 4 s budget is spent and enough audio
/// was measured; the estimated boost stays capped.
#[tokio::test(start_paused = true)]
async fn a_single_source_is_estimated_after_four_seconds() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let started = tokio::time::Instant::now();
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );

    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| {
        progress.measured_sec = 25.0;
        progress.integrated_lufs = Some(-25.0);
    });
    let source = task.await.expect("task").expect("open");

    assert!(
        started.elapsed() >= Duration::from_secs(4),
        "estimated before the 4 s budget: {:?}",
        started.elapsed()
    );
    let outcome = source.outcome().expect("outcome");
    let level = match &outcome {
        NormalizedOutcome::Estimated {
            level: AudioLevel::Gain { gain_db, .. },
        } => {
            assert!(*gain_db <= 6.0, "estimated boost not capped: {gain_db}");
            *gain_db
        }
        other => panic!("estimated gain expected, got {other:?}"),
    };
    assert_eq!(level, 6.0);
    let jobs = processes.jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        jobs[0].level,
        match outcome {
            NormalizedOutcome::Estimated { level } => level,
            _ => panic!("estimated outcome expected"),
        }
    );
}

/// A slow probe must not delay the first fragment: the decision budget counts
/// from the meter start, so a 3 s probe plus a 4 s budget still opens at ~4 s.
#[tokio::test(start_paused = true)]
async fn estimated_budget_counts_from_the_meter_start() {
    let dir = TempDir::new().expect("temp dir");
    let processes =
        Arc::new(FakeProcesses::new(probe_video()).with_probe_delay(Duration::from_secs(3)));
    let started = tokio::time::Instant::now();
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );

    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| {
        progress.measured_sec = 25.0;
        progress.integrated_lufs = Some(-25.0);
    });
    let source = task.await.expect("task").expect("open");
    let elapsed = started.elapsed();

    assert!(
        elapsed >= Duration::from_secs(4),
        "the budget elapsed before 4 s: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the budget clock started after the probe: {elapsed:?}"
    );
    assert!(
        matches!(source.outcome(), Some(NormalizedOutcome::Estimated { .. })),
        "an estimate was expected, got {:?}",
        source.outcome()
    );
}

/// A source without audio needs no meter and keeps its level.
#[tokio::test(start_paused = true)]
async fn a_video_without_audio_starts_without_measuring() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.has_audio = false;
    probe.audio_codec = None;
    let processes = Arc::new(FakeProcesses::new(probe));

    let source = open_direct(
        &processes,
        &MediaConfig::default(),
        single_plan(),
        dir.path(),
    )
    .await
    .expect("open");

    // The meter may start before the probe and must then be stopped.
    if processes.meter_count() > 0 {
        assert_eq!(
            processes.meter_aborts(),
            processes.meter_count(),
            "the meter of a video without audio was not stopped"
        );
    }
    assert_eq!(
        source.outcome(),
        Some(NormalizedOutcome::Exact {
            level: AudioLevel::Keep
        })
    );
    let jobs = processes.jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].level, AudioLevel::Keep);
    assert_eq!(source.head().content_type, "video/mp4");
}

/// A 720×1280 letterbox: a 16:9 film in a vertical frame.
fn letterbox() -> VideoCrop {
    VideoCrop::new(3_406, 0, 3_406, 0).expect("crop")
}

/// A silent vertical video: it opens without waiting for a level.
fn silent_vertical() -> ProbeInfo {
    let mut probe = probe_video();
    probe.has_audio = false;
    probe.audio_codec = None;
    probe.width = Some(720);
    probe.height = Some(1_280);
    probe
}

/// The crop read on the first seconds of the source, by the first fragment,
/// goes with the first play, and a window of the same source keeps it.
#[tokio::test(start_paused = true)]
async fn a_crop_read_by_the_first_fragment_goes_in_the_head() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(
        FakeProcesses::new(silent_vertical())
            .with_crop(CropVerdict::Cropped(letterbox()), Duration::from_millis(50)),
    );
    let source = open_direct(
        &processes,
        &MediaConfig::default(),
        single_plan(),
        dir.path(),
    )
    .await
    .expect("open");

    assert_eq!(source.head().crop, Some(letterbox()));
    // The reading reads the source, not the normalized output.
    assert_eq!(
        processes.crop_inputs(),
        vec![processes.main_file().path().to_path_buf()]
    );
    let window = source.window(1).await.expect("window");
    assert_eq!(window.head().crop, Some(letterbox()));
}

/// A reading that has not concluded shortly after the first fragment never
/// holds the play back: the media starts with its whole picture.
#[tokio::test(start_paused = true)]
async fn a_late_crop_reading_never_holds_the_play_back() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(
        FakeProcesses::new(silent_vertical())
            .with_crop(CropVerdict::Cropped(letterbox()), Duration::from_secs(30)),
    );
    let started = tokio::time::Instant::now();
    let source = open_direct(
        &processes,
        &MediaConfig::default(),
        single_plan(),
        dir.path(),
    )
    .await
    .expect("open");

    assert_eq!(source.head().crop, None);
    assert!(started.elapsed() <= CROP_GRACE, "{:?}", started.elapsed());
}

/// Nothing hidden, nothing known or no picture at all: no crop.
#[tokio::test(start_paused = true)]
async fn an_uncropped_or_undecided_video_and_a_sound_have_no_crop() {
    for verdict in [CropVerdict::Uncropped, CropVerdict::Undecided] {
        let dir = TempDir::new().expect("temp dir");
        let processes =
            Arc::new(FakeProcesses::new(silent_vertical()).with_crop(verdict, Duration::ZERO));
        let source = open_direct(
            &processes,
            &MediaConfig::default(),
            single_plan(),
            dir.path(),
        )
        .await
        .expect("open");
        assert_eq!(source.head().crop, None, "{verdict:?}");
    }

    let dir = TempDir::new().expect("temp dir");
    let mut sound = probe_video();
    sound.has_video = false;
    sound.video_codec = None;
    sound.width = None;
    sound.height = None;
    let processes = Arc::new(
        FakeProcesses::new(sound).with_crop(CropVerdict::Cropped(letterbox()), Duration::ZERO),
    );
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    assert_eq!(source.head().content_type, AUDIO_MIME);
    assert_eq!(source.head().crop, None);
}

/// Nothing measures a silent video: the failure of its download is still seen
/// before it plays.
#[tokio::test(start_paused = true)]
async fn a_failed_download_of_a_silent_video_falls_back() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.has_audio = false;
    probe.audio_codec = None;
    let mut processes = FakeProcesses::new(probe);
    processes.probe_delay = Duration::from_secs(1);
    let processes = Arc::new(processes);
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    wait_for_meter(&processes).await;
    processes.fail_main();
    let error = open_error(task.await.expect("task"));
    assert!(error.is(MediaErrorCode::DownloadFailed), "{error:?}");
    assert!(processes.jobs().is_empty());
}

/// A download cut short is not a whole file: its length is the received one.
#[test]
fn only_a_download_that_reached_its_end_is_whole() {
    let dir = TempDir::new().expect("temp dir");
    let (writer, file) = growing_file(dir.path().join("ended")).expect("spool");
    assert!(!super::normalizing::is_whole(&file));
    writer.complete();
    assert!(super::normalizing::is_whole(&file));
    let (writer, file) = growing_file(dir.path().join("failed")).expect("spool");
    writer.fail(MediaError::new(MediaErrorCode::DownloadFailed, "cut"));
    assert!(!super::normalizing::is_whole(&file));
}

/// A window starts at a position; the one at the start is the same output again.
#[tokio::test(start_paused = true)]
async fn a_window_at_the_start_keeps_the_copied_video() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_nvenc(true));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    assert!(!source.is_finished());
    for (start_cs, copied) in [(0, true), (1, false)] {
        let _window = source.window(start_cs).await.expect("window");
        let jobs = processes.jobs();
        let video = &jobs.last().expect("job").video;
        assert_eq!(*video == VideoTreatment::Copy, copied, "{start_cs}");
        // Nothing in this output can be entered: the source is read again.
        assert_eq!(jobs.last().expect("job").inputs, InputsKind::SingleStdin);
    }

    let mut writers = Vec::new();
    while let Some(writer) = processes.take_output_writer().await {
        writers.push(writer);
    }
    writers.into_iter().for_each(GrowingWriter::complete);
    assert!(source.is_finished());
}

/// A copied video needs no encode: no free slot is no reason to refuse it.
#[tokio::test(start_paused = true)]
async fn a_copied_video_needs_no_encode_slot() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.has_audio = false;
    probe.audio_codec = None;
    let processes = Arc::new(FakeProcesses::new(probe).with_encode_slot(false));
    let config = MediaConfig::default();
    let opened = open_direct(&processes, &config, single_plan(), dir.path()).await;
    assert!(opened.is_ok(), "{:?}", opened.err());
}

/// The file of a failed download stays, but it is cut: no window can play it.
#[tokio::test(start_paused = true)]
async fn a_window_after_a_failed_download_is_refused() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    processes.fail_main();
    assert!(processes.main_file().path().exists());
    let error = source.window(0).await.err().expect("a window opened");
    assert!(error.is(MediaErrorCode::UnsupportedSource), "{error:?}");
    assert_eq!(processes.jobs().len(), 1);
}

/// A probe waits for enough of the file, or for all of it.
#[tokio::test]
async fn a_probe_waits_for_enough_bytes_or_for_the_end() {
    use super::normalizing::wait_for_bytes_or_end;
    let dir = TempDir::new().expect("temp dir");
    let soon = Duration::from_millis(100);
    let late = Duration::from_secs(10);
    let wait = |file: &GrowingFile, limit| {
        let file = file.clone();
        async move {
            tokio::time::timeout(limit, wait_for_bytes_or_end(&file, 4))
                .await
                .is_ok()
        }
    };
    let (mut writer, file) = growing_file(dir.path().join("a")).expect("spool");
    writer.append(b"abc").await.expect("append");
    assert!(!wait(&file, soon).await, "three bytes out of four");
    writer.append(b"d").await.expect("append");
    assert!(wait(&file, late).await);
    for failed in [false, true] {
        let (writer, file) = growing_file(dir.path().join(failed.to_string())).expect("spool");
        assert!(!wait(&file, soon).await);
        if failed {
            writer.fail(MediaError::new(MediaErrorCode::DownloadFailed, "cut"));
        } else {
            writer.complete();
        }
        assert!(wait(&file, late).await, "failed: {failed}");
    }
}

/// An `ffmpeg` that lists NVENC and succeeds at everything.
pub(super) fn ffmpeg_with_nvenc(dir: &std::path::Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = dir.join("ffmpeg.cmd");
        std::fs::write(
            &path,
            "@echo h264_nvenc
",
        )
        .expect("script");
        path
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("ffmpeg");
        std::fs::write(
            &path,
            "#!/bin/sh
echo h264_nvenc
",
        )
        .expect("script");
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&path, mode).expect("script");
        path
    }
}

/// The processor never stands in for NVENC.
#[tokio::test]
async fn a_server_set_to_encode_on_its_processor_has_no_nvenc() {
    use lc_media::config::VideoEncoder;
    for (encoder, expected) in [(VideoEncoder::LibX264, false), (VideoEncoder::Auto, true)] {
        let dir = TempDir::new().expect("temp dir");
        let mut config = MediaConfig::default();
        config.tools.ffmpeg = ffmpeg_with_nvenc(dir.path());
        config.video.encoder = encoder;
        let available = super::normalizing::nvenc_is_available(&config).await;
        assert_eq!(available, expected);
        let processes: Arc<dyn MediaProcesses> = Arc::new(FfmpegProcesses::default());
        assert_eq!(processes.nvenc_available(&config).await, expected);
        let limited = PermitProcesses::new(processes, Arc::new(Semaphore::new(1)));
        assert_eq!(limited.nvenc_available(&config).await, expected);
    }
}

#[test]
fn only_a_gain_changes_the_level_in_the_logs() {
    use super::normalizing::level_gain_db;
    assert_eq!(level_gain_db(&AudioLevel::Keep), 0.0);
    let gain = AudioLevel::Gain {
        gain_db: -4.5,
        limit: 0.8,
    };
    assert_eq!(level_gain_db(&gain), -4.5);
}

/// A start long enough is probed at once, without waiting for more of the file,
/// and a length that only the header of the received part gives is dropped.
#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_long_enough_start_is_probed_at_once() {
    let dir = TempDir::new().expect("temp dir");
    let config = MediaConfig::default();
    let sound = dir.path().join("sound.wav");
    let status = std::process::Command::new(&config.tools.ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "sine=r=48000:d=60"])
        .arg(&sound)
        .status()
        .expect("ffmpeg");
    assert!(status.success());
    let bytes = std::fs::read(&sound).expect("sound");
    let (mut writer, file) = growing_file(dir.path().join("spool")).expect("spool");
    writer
        .append(&bytes[..3 * 1024 * 1024])
        .await
        .expect("append");
    let processes = FfmpegProcesses::default();
    let probe = processes.probe_growing(&config, &file);
    let probed = tokio::time::timeout(Duration::from_secs(20), probe)
        .await
        .expect("the probe waited for more")
        .expect("probe");
    assert!(probed.has_audio);
    assert_eq!(probed.duration_sec, None);
}

/// The real crop reading, behind the NVENC permits, judges the first seconds
/// of a letterbox still arriving.
#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_real_crop_reading_judges_a_letterbox() {
    let dir = TempDir::new().expect("temp dir");
    let config = MediaConfig::default();
    let letterbox = dir.path().join("letterbox.mp4");
    let status = std::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=4:size=720x405:rate=30",
        ])
        .args([
            "-vf",
            "pad=720:1280:0:437:black",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            // Read from a pipe: the index must come first.
            "-movflags",
            "+faststart",
        ])
        .arg(&letterbox)
        .status()
        .expect("ffmpeg");
    assert!(status.success());
    let (mut writer, file) = growing_file(dir.path().join("spool")).expect("spool");
    writer
        .append(&std::fs::read(&letterbox).expect("letterbox"))
        .await
        .expect("append");
    let processes: Arc<dyn MediaProcesses> = Arc::new(FfmpegProcesses::default());
    let limited = PermitProcesses::new(processes, Arc::new(Semaphore::new(1)));
    let reading = limited
        .spawn_crop_detector(&config, file)
        .expect("a crop reading");
    let verdict = tokio::time::timeout(Duration::from_secs(20), reading.verdict())
        .await
        .expect("a verdict");
    let crop = verdict.crop().expect("the bands are found");
    assert_eq!((crop.left, crop.right), (0, 0), "{crop:?}");
    assert!((3_380..=3_440).contains(&crop.top), "{crop:?}");
    drop(writer);
}

/// Stopping the measurement of a source that never ends.
#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_real_meter_stops_when_asked() {
    let dir = TempDir::new().expect("temp dir");
    let (_writer, file) = growing_file(dir.path().join("spool")).expect("spool");
    let meter = FfmpegProcesses::default()
        .spawn_meter(&MediaConfig::default(), file)
        .expect("meter");
    let mut progress = meter.progress();
    assert!(!progress.borrow().failed);
    meter.abort();
    let failed = progress.wait_for(|progress| progress.failed);
    let ended = tokio::time::timeout(Duration::from_secs(20), failed).await;
    assert!(ended.expect("the meter goes on").is_ok());
}

/// Stopping the output of a source that never ends.
#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_real_encode_stops_when_asked() {
    let dir = TempDir::new().expect("temp dir");
    let (_source, file) = growing_file(dir.path().join("spool")).expect("spool");
    let (writer, out) = growing_file(dir.path().join("out.mp4")).expect("output");
    let job = FragmentedJob {
        inputs: OutputInputs::Single {
            from: InputFeed::Stdin(file),
        },
        ..copy_job()
    };
    let output = FfmpegProcesses::default()
        .spawn_fragmented(&MediaConfig::default(), job, writer)
        .expect("encode");
    assert!(!out.is_finished());
    output.abort();
    let ended = tokio::time::timeout(Duration::from_secs(20), out.wait_finished()).await;
    assert!(ended.expect("the encode goes on").is_err());
}

/// `ffprobe` finds the length of an MP3 from its size when its tag says nothing
/// useful: it is only the real one when the download reached its end.
#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn the_length_of_a_download_cut_short_is_unknown() {
    let dir = TempDir::new().expect("temp dir");
    let config = MediaConfig::default();
    let sound = |seconds: u32, tag: &str| {
        let path = dir.path().join(format!("{seconds}-{tag}.mp3"));
        let status = std::process::Command::new(&config.tools.ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg(format!("sine=d={seconds}"))
            .args(["-write_xing", tag, "-id3v2_version", "0"])
            .arg(&path)
            .status()
            .expect("ffmpeg");
        assert!(status.success());
        std::fs::read(&path).expect("sound")
    };
    let tagged = sound(20, "1");
    // In mono, the number of frames comes 29 bytes after the start.
    assert_eq!(&tagged[21..25], b"Info");
    let mut no_frames = tagged.clone();
    no_frames[29..33].fill(0);
    // Its header, with its duration, comes first.
    let movie = dir.path().join("sound.m4a");
    let status = std::process::Command::new(&config.tools.ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "sine=d=20"])
        .args(["-movflags", "+faststart"])
        .arg(&movie)
        .status()
        .expect("ffmpeg");
    assert!(status.success());
    let cases = [
        ("mp4", std::fs::read(&movie).expect("sound"), true),
        ("tagged", tagged.clone(), true),
        ("untagged", sound(20, "0"), false),
        ("no frames", no_frames, false),
        // The tag of the first sound only tells its own length.
        ("joined", [sound(2, "1"), tagged].concat(), false),
    ];
    for (name, bytes, stated) in cases {
        for whole in [true, false] {
            let path = dir.path().join(format!("{name}-{whole}"));
            let (mut writer, file) = growing_file(path).expect("spool");
            if whole {
                writer.append(&bytes).await.expect("append");
                writer.complete();
            } else {
                let half = &bytes[..bytes.len() / 2];
                writer.append(half).await.expect("append");
                writer.fail(MediaError::new(MediaErrorCode::DownloadFailed, "cut"));
            }
            let probed = FfmpegProcesses::default()
                .probe_growing(&config, &file)
                .await
                .expect("probe");
            assert!(probed.has_audio);
            let known = probed.duration_sec;
            assert_eq!(known.is_some(), whole || stated, "{name}: {known:?}");
            assert!(known.is_none_or(|found| found > 19.0), "{name}: {known:?}");
        }
    }
}

/// An unreadable measurement falls back and aborts everything already started.
#[tokio::test(start_paused = true)]
async fn an_unreadable_single_source_falls_back() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );

    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.failed = true);
    let error = open_error(task.await.expect("task"));

    assert!(error.is(MediaErrorCode::UnsupportedSource), "{error:?}");
    assert_eq!(processes.meter_aborts(), 1, "the meter was not aborted");
    assert!(processes.jobs().is_empty(), "an output was started");
    let main = processes.main_file();
    assert!(main.is_finished());
    assert!(
        !main.path().exists(),
        "the acquisition spool was not aborted"
    );
}

/// A probe error falls back too: no process and no spool survive it.
#[tokio::test(start_paused = true)]
async fn a_probe_error_cleans_up() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(
        FakeProcesses::new(probe_video()).with_probe_error(MediaError::new(
            MediaErrorCode::DownloadFailed,
            "probe broke",
        )),
    );
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );

    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.failed = true);
    let error = open_error(task.await.expect("task"));

    assert!(error.message().contains("probe broke"), "{error:?}");
    assert_eq!(
        processes.meter_aborts(),
        1,
        "the meter survived the probe error"
    );
    assert!(processes.jobs().is_empty(), "an output was started");
    let main = processes.main_file();
    assert!(main.is_finished());
    assert!(
        !main.path().exists(),
        "the acquisition spool survived the probe error"
    );
}

/// A failing first fragment aborts the output, the meter and the acquisition.
#[tokio::test(start_paused = true)]
async fn a_first_fragment_error_cleans_up() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_first_fragment_failure());
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );

    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let error = open_error(task.await.expect("task"));

    assert!(error.is(MediaErrorCode::TranscodeFailed), "{error:?}");
    assert_eq!(
        processes.output_aborts(),
        1,
        "the output that failed its first fragment was not aborted"
    );
    assert_eq!(
        processes.meter_aborts(),
        1,
        "the meter survived the first fragment error"
    );
    let main = processes.main_file();
    assert!(main.is_finished());
    assert!(
        !main.path().exists(),
        "the acquisition spool survived the first fragment error"
    );
}

/// A writer that fails after dispatch fails the stream readers too.
#[tokio::test(start_paused = true)]
async fn a_source_failing_after_dispatch_fails_the_stream() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");

    let writer = processes
        .take_output_writer()
        .await
        .expect("the fake output kept its writer");
    writer.fail(MediaError::new(
        MediaErrorCode::DownloadFailed,
        "output broke",
    ));

    let received = source.received_bytes();
    let error = source
        .read_at(received + 1, 1)
        .await
        .expect_err("a read past the received bytes must fail");
    assert!(error.is(MediaErrorCode::DownloadFailed), "{error:?}");
    let error = source.finish().await.expect_err("finish must fail");
    assert!(error.is(MediaErrorCode::DownloadFailed), "{error:?}");
}

/// A window restarts the output at its position with the same level and does
/// not measure the track again.
#[tokio::test(start_paused = true)]
async fn a_window_restarts_the_output_at_its_position() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    let jobs = processes.jobs();
    let first = jobs[0].clone();

    processes.complete_main();
    let window = source.window(1_234).await.expect("window");

    let jobs = processes.jobs();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].start_cs, 1_234);
    assert_eq!(jobs[1].level, first.level);
    assert_eq!(
        jobs[1].inputs,
        InputsKind::SingleFile,
        "a finished main must become a file input"
    );
    assert_eq!(processes.meter_count(), 1, "the window measured again");
    assert_eq!(window.outcome(), source.outcome());
    assert_ne!(window.spool_path(), source.spool_path());

    window.abort();
    assert_eq!(
        processes.meter_aborts(),
        0,
        "a window abort touched the meter"
    );
    assert!(
        processes.main_file().path().exists(),
        "a window abort removed the acquisition"
    );
}

/// Opens `plan` with everything decided; the source still arrives.
async fn open_growing(
    processes: &Arc<FakeProcesses>,
    plan: AcquirePlan,
    dir: &TempDir,
) -> Arc<NormalizingSource> {
    let task = open_task(
        Arc::clone(processes),
        MediaConfig::default(),
        plan,
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(processes).await;
    sender.send_modify(|progress| {
        progress.measured_sec = 30.0;
        progress.integrated_lufs = Some(-20.0);
        progress.complete = true;
    });
    processes.complete_audio();
    task.await.expect("task").expect("open")
}

/// Opens a window in its own task.
fn window_task(
    source: &Arc<NormalizingSource>,
    start_cs: u64,
) -> tokio::task::JoinHandle<MediaResult<Arc<dyn ProgressiveSource>>> {
    let source = Arc::clone(source);
    tokio::spawn(async move { source.window(start_cs).await })
}

/// A source that still arrives is entered as close to the position as its format
/// allows, not decoded from its start. Its volume is still to be set.
#[tokio::test]
async fn a_window_enters_a_source_that_still_arrives() {
    let fragmented = mp4_output(&[0, 10, 20]);
    for (main, plan, inputs, cut) in [
        (
            plain_mp4_start(),
            single_plan(),
            InputsKind::SingleIndexed,
            None,
        ),
        (
            fragmented.clone(),
            single_plan(),
            InputsKind::SingleCut,
            Some(mp4_cut(1)),
        ),
        (
            fragmented.clone(),
            split_plan(),
            InputsKind::SplitCut,
            Some(mp4_cut(1)),
        ),
    ] {
        let dir = TempDir::new().expect("temp dir");
        let processes = Arc::new(
            FakeProcesses::new(probe_video())
                .with_main(main)
                // The source is closer than the output made from it.
                .with_output(fragmented.clone()),
        );
        let source = open_growing(&processes, plan, &dir).await;

        let window = tokio::time::timeout(Duration::from_secs(5), source.window(1_234)).await;

        let _window = window.expect("in time").expect("window");
        let jobs = processes.jobs();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[1].start_cs, 1_234);
        assert_eq!(jobs[1].inputs, inputs);
        let main = processes.main_file().path().to_path_buf();
        assert_eq!(jobs[1].cut, cut.map(|cut| (main, cut)));
        assert_ne!(jobs[1].level, AudioLevel::Keep);
        assert_eq!(jobs[1].level, jobs[0].level);
        assert!(matches!(
            &jobs[1].video,
            VideoTreatment::Encode { encoder, scale: Some(_), .. } if encoder == NVENC_ENCODER
        ));
    }
}

/// ffmpeg skips nothing that it already read: near the start of an indexed file
/// it may find no picture. With its sound apart, the output would go on without.
#[tokio::test]
async fn an_indexed_source_with_its_sound_apart_is_not_entered() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(
        FakeProcesses::new(probe_video())
            .with_main(plain_mp4_start())
            .with_output(mp4_output(&[0, 10, 20])),
    );
    let source = open_growing(&processes, split_plan(), &dir).await;
    let _window = source.window(1_234).await.expect("window");
    assert_eq!(processes.jobs()[1].inputs, InputsKind::Normalized);
}

/// The file may not be what it seemed: what cannot be entered is decoded from
/// its start.
#[tokio::test]
async fn a_window_that_fails_to_enter_starts_again_from_the_start() {
    let fragmented = || mp4_output(&[0, 10, 20]);
    for (main, plan, output, entered, restarted) in [
        (
            plain_mp4_start(),
            single_plan(),
            b"no MP4".to_vec(),
            InputsKind::SingleIndexed,
            InputsKind::SingleStdin,
        ),
        (
            fragmented(),
            split_plan(),
            b"no MP4".to_vec(),
            InputsKind::SplitCut,
            InputsKind::SplitStdin,
        ),
        (
            b"main-bytes of no MP4".to_vec(),
            single_plan(),
            fragmented(),
            InputsKind::Normalized,
            InputsKind::SingleStdin,
        ),
    ] {
        let dir = TempDir::new().expect("temp dir");
        let processes = Arc::new(
            FakeProcesses::new(probe_video())
                .with_main(main)
                .with_output(output)
                .with_entered_window_failure(),
        );
        let source = open_growing(&processes, plan, &dir).await;

        let window = tokio::time::timeout(Duration::from_secs(5), source.window(1_234)).await;

        let window = window.expect("in time").expect("window");
        let jobs = processes.jobs();
        assert_eq!(jobs.len(), 3);
        assert_eq!(jobs[1].inputs, entered);
        assert_eq!(jobs[2].inputs, restarted);
        assert_eq!(jobs[2].start_cs, 1_234);
        assert_eq!(jobs[2].level, jobs[0].level);
        assert!(matches!(
            &jobs[2].video,
            VideoTreatment::Encode { scale: Some(_), .. }
        ));
        assert_eq!(processes.output_aborts(), 1, "only the failed output stops");
        // The first output, the new one, and the source apart.
        let left = std::fs::read_dir(dir.path())
            .expect("spool")
            .filter(|entry| {
                let name = entry.as_ref().expect("entry").file_name();
                name.to_string_lossy().contains("normalized")
            });
        assert_eq!(left.count(), 2, "the failed output was left behind");
        drop(window);
    }
}

/// The dates of a cut are the ones of the file it comes from.
#[tokio::test]
async fn a_cut_counts_from_the_start_of_the_source() {
    for (start_sec, keyframes, index, start_us) in [
        (Some(1.0), [1, 11, 21], 1, 1_000_000),
        // The sound starts before the picture, 3 s here: the keyframe at 10 s is
        // at 13 s.
        (Some(-3.0), [0, 10, 20], 0, -3_000_000),
    ] {
        let dir = TempDir::new().expect("temp dir");
        let mut probe = probe_video();
        probe.start_sec = start_sec;
        let processes = Arc::new(FakeProcesses::new(probe).with_main(mp4_output(&keyframes)));
        let source = open_growing(&processes, single_plan(), &dir).await;
        let _window = source.window(1_234).await.expect("window");
        let expected = FragmentCut {
            start_us,
            ..mp4_cut(index)
        };
        assert_eq!(
            processes.jobs()[1].cut.as_ref().map(|(_, cut)| *cut),
            Some(expected)
        );
    }
}

/// Without its start, a source is not entered. Its output still is: its dates
/// are its own.
#[tokio::test]
async fn a_source_without_its_start_is_not_entered() {
    for (main, output, inputs) in [
        (
            mp4_output(&[0, 10, 20]),
            // Long enough to be seen at once as no MP4: the output is searched.
            b"fragment of no MP4".to_vec(),
            InputsKind::SingleStdin,
        ),
        (
            b"main-bytes of no MP4".to_vec(),
            mp4_output(&[0, 10, 20]),
            InputsKind::Normalized,
        ),
    ] {
        let dir = TempDir::new().expect("temp dir");
        let mut probe = probe_video();
        probe.start_sec = None;
        let processes = FakeProcesses::new(probe)
            .with_main(main)
            .with_output(output);
        let processes = Arc::new(processes);
        let source = open_growing(&processes, single_plan(), &dir).await;
        let _window = source.window(1_234).await.expect("window");
        assert_eq!(processes.jobs()[1].inputs, inputs);
    }
}

/// A sound in its own file is played on the clock of its picture, whatever its
/// file starts with: the first output and a window count from where the
/// picture starts, and the window still enters the picture at a keyframe.
#[tokio::test]
async fn a_sound_apart_is_played_on_the_clock_of_its_picture() {
    for (picture_start, audio_start, origin_us) in [
        (0.0, Some(0.0), 0),
        (0.0, Some(0.08), 0),
        (0.0, Some(-0.031), 0),
        (1.0, Some(0.0), 1_000_000),
        (0.5, None, 500_000),
    ] {
        let dir = TempDir::new().expect("temp dir");
        let mut probe = probe_video();
        probe.start_sec = Some(picture_start);
        let processes = Arc::new(
            FakeProcesses::new(probe)
                .with_main(mp4_output(&[0, 10, 20]))
                .with_audio_start(audio_start),
        );
        let source = open_growing(&processes, split_plan(), &dir).await;
        let _window = source.window(1_234).await.expect("window");
        let jobs = processes.jobs();
        let case = format!("picture from {picture_start} s, sound from {audio_start:?} s");
        assert_eq!(jobs[1].inputs, InputsKind::SplitCut, "{case}");
        let origins: Vec<_> = jobs.iter().map(|job| job.origin_us).collect();
        assert_eq!(origins, [Some(origin_us); 2], "{case}");
    }
    // Without the start of its picture, the dates are taken as they are.
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.start_sec = None;
    let processes = FakeProcesses::new(probe)
        .with_main(mp4_output(&[0, 10, 20]))
        .with_output(b"fragment of no MP4".to_vec());
    let processes = Arc::new(processes);
    let source = open_growing(&processes, split_plan(), &dir).await;
    let _window = source.window(1_234).await.expect("window");
    let jobs = processes.jobs();
    assert_eq!(jobs[1].inputs, InputsKind::SplitStdin);
    let origins: Vec<_> = jobs.iter().map(|job| job.origin_us).collect();
    assert_eq!(origins, [Some(0); 2]);
}

/// The output keeps the dates of its source, from zero: its dates are its
/// positions, whatever its source starts with.
#[tokio::test]
async fn an_output_is_entered_at_its_own_dates() {
    for start_sec in [Some(0.0), Some(-3.0), Some(0.5), None] {
        let dir = TempDir::new().expect("temp dir");
        let mut probe = probe_video();
        probe.start_sec = start_sec;
        let processes = FakeProcesses::new(probe).with_output(mp4_output(&[0, 10, 20]));
        let processes = Arc::new(processes);
        let source = open_growing(&processes, single_plan(), &dir).await;
        let _window = source.window(1_234).await.expect("window");
        let cut = processes.jobs()[1].cut.as_ref().map(|(_, cut)| *cut);
        assert_eq!(cut, Some(mp4_cut(1)), "{start_sec:?}");
    }
}

/// The one at the start is read whole, as it was the first time.
#[tokio::test]
async fn a_window_at_the_start_reads_a_growing_source_whole() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_main(plain_mp4_start()));
    let source = open_growing(&processes, single_plan(), &dir).await;
    for (start_cs, inputs) in [(0, InputsKind::SingleStdin), (1, InputsKind::SingleIndexed)] {
        let _window = source.window(start_cs).await.expect("window");
        assert_eq!(processes.jobs().pop().expect("job").inputs, inputs);
    }
}

/// Whatever its format, a source is only played past a position once it has
/// been downloaded up to there. An encoded video waits too.
#[tokio::test]
async fn a_window_waits_for_the_download_to_reach_it() {
    for codec in ["h264", "hevc"] {
        let dir = TempDir::new().expect("temp dir");
        let mut probe = probe_video();
        probe.video_codec = Some(codec.to_string());
        let main = mp4_output(&[0, 10]);
        let processes = Arc::new(FakeProcesses::new(probe).with_main(main));
        let source = open_growing(&processes, single_plan(), &dir).await;

        let mut window = window_task(&source, 2_500);
        for second in [20, 30] {
            let waited = tokio::time::timeout(Duration::from_millis(300), &mut window).await;
            assert!(waited.is_err(), "opened before {second} s");
            assert_eq!(processes.jobs().len(), 1);
            processes.grow_main(&mp4_fragment(second)).await;
        }

        let window = tokio::time::timeout(Duration::from_secs(5), window).await;
        let _window = window.expect("in time").expect("task").expect("window");
        let job = processes.jobs().pop().expect("job");
        assert_eq!(job.inputs, InputsKind::SingleCut);
        assert_eq!(job.cut.map(|(_, cut)| cut), Some(mp4_cut(2)));
        match job.video {
            VideoTreatment::Encode { source_codec, .. } => {
                assert_eq!(source_codec.as_deref(), Some(codec));
            }
            other => panic!("{other:?}"),
        }
    }
}

/// The end of the download answers a window that waits for it.
#[tokio::test]
async fn a_window_stops_waiting_at_the_end_of_the_download() {
    for whole in [true, false] {
        let dir = TempDir::new().expect("temp dir");
        let main = mp4_output(&[0, 10]);
        let processes = Arc::new(FakeProcesses::new(probe_video()).with_main(main));
        let source = open_growing(&processes, single_plan(), &dir).await;
        let mut window = window_task(&source, 2_500);
        let waited = tokio::time::timeout(Duration::from_millis(300), &mut window).await;
        assert!(waited.is_err(), "the source is not there yet");
        let inputs = if whole {
            processes.complete_main();
            InputsKind::SingleFile
        } else {
            processes.fail_main();
            InputsKind::SingleStdin
        };
        let window = tokio::time::timeout(Duration::from_secs(5), window).await;
        let _window = window.expect("in time").expect("task").expect("window");
        assert_eq!(processes.jobs().pop().expect("job").inputs, inputs);
    }
}

/// The header of a sound is enough to enter it.
#[tokio::test]
async fn an_audio_window_enters_a_growing_source() {
    let dir = TempDir::new().expect("temp dir");
    let mut sound = probe_video();
    sound.has_video = false;
    let processes = Arc::new(FakeProcesses::new(sound).with_main(plain_mp4_start()));
    let source = open_growing(&processes, single_plan(), &dir).await;
    let _window = source.window(1_234).await.expect("window");
    let job = processes.jobs().pop().expect("job");
    assert_eq!(job.inputs, InputsKind::SingleIndexed);
    assert_eq!(job.video, VideoTreatment::NoVideo);
}

/// Another format would be decoded from its start: the window enters the first
/// output at the keyframe before its position. That output already has the
/// decided volume and size.
#[tokio::test]
async fn a_window_enters_the_first_output_of_another_format() {
    for plan in [single_plan(), split_plan()] {
        let dir = TempDir::new().expect("temp dir");
        let output = mp4_output(&[0, 10, 20]);
        let processes = Arc::new(FakeProcesses::new(probe_video()).with_output(output));
        let source = open_growing(&processes, plan, &dir).await;

        let window = source.window(1_234).await.expect("window");

        let jobs = processes.jobs();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[1].start_cs, 1_234);
        assert_eq!(jobs[1].inputs, InputsKind::Normalized);
        let entered = (source.spool_path().to_path_buf(), mp4_cut(1));
        assert_eq!(jobs[1].cut, Some(entered));
        assert_eq!(jobs[1].level, AudioLevel::Keep);
        assert_ne!(jobs[0].level, AudioLevel::Keep);
        match &jobs[1].video {
            VideoTreatment::Encode {
                encoder,
                scale,
                source_codec,
                ..
            } => {
                assert_eq!(encoder, NVENC_ENCODER);
                assert_eq!(*scale, None);
                assert_eq!(source_codec.as_deref(), Some("h264"));
            }
            other => panic!("{other:?}"),
        }
        assert_ne!(window.spool_path(), source.spool_path());
        assert_eq!(window.outcome(), source.outcome());
        assert_eq!(processes.meter_count(), 1, "the window measured again");
    }
}

/// A copied output follows the download closely: waiting for it is faster than
/// decoding the source from its start.
#[tokio::test]
async fn a_window_waits_for_the_first_output_to_reach_it() {
    let dir = TempDir::new().expect("temp dir");
    let output = mp4_output(&[0, 10]);
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_output(output));
    let source = open_growing(&processes, single_plan(), &dir).await;

    let mut window = window_task(&source, 2_500);
    for second in [20, 25] {
        let waited = tokio::time::timeout(Duration::from_millis(300), &mut window).await;
        assert!(waited.is_err(), "opened before {second} s");
        assert_eq!(processes.jobs().len(), 1);
        processes.grow_first_output(&mp4_fragment(second)).await;
    }
    // The keyframe at 25 s is the position itself, and it may not be the last.
    let waited = tokio::time::timeout(Duration::from_millis(300), &mut window).await;
    assert!(
        waited.is_err(),
        "opened before the output passed the position"
    );
    processes.grow_first_output(&mp4_fragment(30)).await;

    let window = tokio::time::timeout(Duration::from_secs(5), window).await;
    let _window = window.expect("in time").expect("task").expect("window");
    let jobs = processes.jobs();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].cut.as_ref().map(|(_, cut)| *cut), Some(mp4_cut(3)));
}

/// An output that ends is entered at its last keyframe.
#[tokio::test]
async fn a_window_past_the_last_keyframe_of_an_ended_output_enters_it() {
    let dir = TempDir::new().expect("temp dir");
    let output = mp4_output(&[0, 10]);
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_output(output));
    let source = open_growing(&processes, single_plan(), &dir).await;
    let writer = processes.take_output_writer().await.expect("writer");
    writer.complete();

    let window = tokio::time::timeout(Duration::from_secs(5), source.window(2_500)).await;

    let _window = window.expect("in time").expect("window");
    let jobs = processes.jobs();
    assert_eq!(jobs[1].cut.as_ref().map(|(_, cut)| *cut), Some(mp4_cut(1)));
}

/// An encoded first output is slower than decoding the source: it is entered
/// where it already is, never waited for.
#[tokio::test]
async fn a_window_never_waits_for_an_encoded_output() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.video_codec = Some("hevc".to_string());
    let output = mp4_output(&[0, 10, 20]);
    let processes = Arc::new(FakeProcesses::new(probe).with_output(output));
    let source = open_growing(&processes, single_plan(), &dir).await;
    let codec = |video: &VideoTreatment| match video {
        VideoTreatment::Encode { source_codec, .. } => source_codec.clone(),
        other => panic!("{other:?}"),
    };

    for (start_cs, inputs, source_codec) in [
        (1_500, InputsKind::Normalized, "h264"),
        (2_500, InputsKind::SingleStdin, "hevc"),
    ] {
        let window = tokio::time::timeout(Duration::from_secs(5), source.window(start_cs)).await;
        let _window = window.expect("in time").expect("window");
        let job = processes.jobs().pop().expect("job");
        assert_eq!(job.inputs, inputs, "{start_cs}");
        assert_eq!(codec(&job.video).as_deref(), Some(source_codec));
        assert_eq!(
            job.level == AudioLevel::Keep,
            inputs == InputsKind::Normalized
        );
    }
}

/// A whole source is seeked directly, even when it ends while the window waits.
#[tokio::test]
async fn a_window_on_a_whole_source_reads_its_file() {
    let dir = TempDir::new().expect("temp dir");
    let output = mp4_output(&[0, 10, 20]);
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_output(output));
    let source = open_growing(&processes, single_plan(), &dir).await;

    let mut waiting = window_task(&source, 2_500);
    let waited = tokio::time::timeout(Duration::from_millis(300), &mut waiting).await;
    assert!(waited.is_err(), "the output is not there yet");
    processes.complete_main();
    let window = tokio::time::timeout(Duration::from_secs(5), waiting).await;
    let _waited = window.expect("in time").expect("task").expect("window");
    assert_eq!(processes.jobs()[1].inputs, InputsKind::SingleFile);
    assert_ne!(processes.jobs()[1].level, AudioLevel::Keep);

    let _covered = source.window(1_234).await.expect("window");
    assert_eq!(processes.jobs()[2].inputs, InputsKind::SingleFile);
}

/// A failed first output says nothing about the source.
#[tokio::test]
async fn a_window_after_a_failed_output_reads_the_source() {
    let dir = TempDir::new().expect("temp dir");
    let output = mp4_output(&[0, 10, 20]);
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_output(output));
    let source = open_growing(&processes, single_plan(), &dir).await;

    let mut waiting = window_task(&source, 2_500);
    let waited = tokio::time::timeout(Duration::from_millis(300), &mut waiting).await;
    assert!(waited.is_err(), "the output is not there yet");
    let writer = processes.take_output_writer().await.expect("writer");
    writer.fail(MediaError::new(MediaErrorCode::TranscodeFailed, "cut"));
    let window = tokio::time::timeout(Duration::from_secs(5), waiting).await;
    let _waited = window.expect("in time").expect("task").expect("window");
    assert_eq!(processes.jobs()[1].inputs, InputsKind::SingleStdin);

    let _covered = source.window(1_234).await.expect("window");
    assert_eq!(processes.jobs()[2].inputs, InputsKind::SingleStdin);
}

/// A window reads the output it entered until its end: retiring the first
/// generation must not remove it before.
#[tokio::test]
async fn a_running_window_keeps_the_output_it_entered() {
    let dir = TempDir::new().expect("temp dir");
    let output = mp4_output(&[0, 10, 20]);
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_output(output));
    let source = open_growing(&processes, single_plan(), &dir).await;
    let first_path = source.spool_path().to_path_buf();
    let windows = [
        source.window(1_234).await.expect("window"),
        source.window(1_500).await.expect("window"),
    ];
    let main = processes.main_file();

    source.abort();
    source.stop_output();
    drop(source);

    let [first, last] = windows;
    assert!(first_path.exists(), "the output of a window was removed");
    assert_eq!(processes.output_aborts(), 0, "the output was stopped");
    drop(first);
    assert!(first_path.exists(), "another window still reads it");
    assert_eq!(processes.output_aborts(), 1, "only its own output stops");

    drop(last);
    assert!(!first_path.exists(), "the output survived its last window");
    assert_eq!(processes.output_aborts(), 3);
    assert!(!main.path().exists(), "the source survived its last window");
}

/// A seek replaced while its window still waits leaves nothing behind.
#[tokio::test]
async fn a_cancelled_wait_leaves_nothing_behind() {
    let mp4 = mp4_output(&[0, 10]);
    for processes in [
        FakeProcesses::new(probe_video()).with_output(mp4.clone()),
        FakeProcesses::new(probe_video()).with_main(mp4),
    ] {
        let dir = TempDir::new().expect("temp dir");
        let processes = Arc::new(processes);
        let source = open_growing(&processes, single_plan(), &dir).await;
        let first_path = source.spool_path().to_path_buf();
        let main = processes.main_file();

        let waited = tokio::time::timeout(Duration::from_millis(300), source.window(2_500)).await;

        assert!(waited.is_err(), "the window must still be waiting");
        assert_eq!(processes.jobs().len(), 1);
        assert!(first_path.exists());
        source.abort();
        assert_eq!(processes.output_aborts(), 1);
        assert!(!first_path.exists(), "the output was kept for nobody");
        assert!(!main.path().exists(), "the source was kept for nobody");
    }
}

/// A window that cannot open is refused at once, and a sound has no keyframe.
#[tokio::test]
async fn a_window_that_enters_no_output_does_not_wait() {
    let dir = TempDir::new().expect("temp dir");
    let output = mp4_output(&[0, 10]);
    let processes = Arc::new(
        FakeProcesses::new(probe_video())
            .with_output(output.clone())
            .with_nvenc(false),
    );
    let source = open_growing(&processes, single_plan(), &dir).await;
    let refused = tokio::time::timeout(Duration::from_secs(5), source.window(2_500)).await;
    let error = refused.expect("at once").err().expect("refused");
    assert!(error.message().contains("NVENC"), "{error:?}");
    let processes = Arc::new(
        FakeProcesses::new(probe_video())
            .with_main(output.clone())
            .with_nvenc(false),
    );
    let source = open_growing(&processes, single_plan(), &dir).await;
    let refused = tokio::time::timeout(Duration::from_secs(5), source.window(2_500)).await;
    let error = refused.expect("at once").err().expect("refused");
    assert!(error.message().contains("NVENC"), "{error:?}");

    let dir = TempDir::new().expect("temp dir");
    let mut sound = probe_video();
    sound.has_video = false;
    let processes = Arc::new(FakeProcesses::new(sound).with_output(output));
    let source = open_growing(&processes, single_plan(), &dir).await;
    let window = tokio::time::timeout(Duration::from_secs(5), source.window(500)).await;
    let _window = window.expect("at once").expect("window");
    assert_eq!(processes.jobs()[1].inputs, InputsKind::SingleStdin);
}

/// Real outputs, with a processor encode in place of NVENC.
struct ProcessorOutputs {
    main: GrowingFile,
    inputs: Mutex<Vec<&'static str>>,
}

#[async_trait]
impl MediaProcesses for ProcessorOutputs {
    async fn start_acquisition(
        &self,
        _plan: AcquirePlan,
        _config: &MediaConfig,
        _dir: &Path,
    ) -> MediaResult<Acquired> {
        Ok(Acquired {
            main: self.main.clone(),
            audio: None,
            owner: None,
        })
    }

    fn spawn_meter(
        &self,
        _config: &MediaConfig,
        _input: GrowingFile,
    ) -> MediaResult<Box<dyn LiveMeter>> {
        panic!("the volume is not measured")
    }

    async fn probe_growing(
        &self,
        config: &MediaConfig,
        file: &GrowingFile,
    ) -> MediaResult<ProbeInfo> {
        let limit = Duration::from_secs(30);
        lc_media::probe::probe(&config.tools.ffprobe, file.path(), limit).await
    }

    fn spawn_fragmented(
        &self,
        config: &MediaConfig,
        mut job: FragmentedJob,
        out: GrowingWriter,
    ) -> MediaResult<Box<dyn LiveOutput>> {
        self.inputs.lock().unwrap().push(match &job.inputs {
            OutputInputs::Normalized { .. } => "output",
            OutputInputs::Single {
                from: InputFeed::Indexed(_),
            } => "indexed",
            OutputInputs::Single {
                from: InputFeed::Cut { .. },
            } => "cut",
            _ => "other",
        });
        if let VideoTreatment::Encode {
            encoder, preset, ..
        } = &mut job.video
        {
            *encoder = "libx264".to_string();
            *preset = "ultrafast".to_string();
        }
        FfmpegProcesses::default().spawn_fragmented(config, job, out)
    }

    async fn nvenc_available(&self, _config: &MediaConfig) -> bool {
        true
    }
}

/// Opens a window in a real video that still arrives, then lets it end. Returns
/// what each job read, and the length of the window.
async fn real_window(
    name: &str,
    picture: &str,
    movflags: &str,
    start_cs: u64,
) -> (Vec<&'static str>, f64) {
    let mut config = MediaConfig::default();
    config.video.audio_normalize = false;
    let dir = TempDir::new().expect("temp dir");
    let video = dir.path().join(name);
    let mut ffmpeg = std::process::Command::new(&config.tools.ffmpeg);
    ffmpeg
        .args(["-v", "error", "-f", "lavfi", "-i", picture])
        .args(["-f", "lavfi", "-i", "sine=d=40", "-c:a", "aac"])
        .args(["-c:v", "libx264", "-preset", "veryfast", "-g", "100"])
        .args(["-pix_fmt", "yuv420p"]);
    if !movflags.is_empty() {
        ffmpeg.args(["-movflags", movflags]);
    }
    let status = ffmpeg.arg(&video).status().expect("ffmpeg");
    assert!(status.success());
    let bytes = std::fs::read(&video).expect("video");
    let (mut writer, main) = growing_file(dir.path().join("spool")).expect("spool");
    let received = bytes.len() * 9 / 10;
    writer.append(&bytes[..received]).await.expect("append");
    let processes = Arc::new(ProcessorOutputs {
        main,
        inputs: Mutex::new(Vec::new()),
    });
    let source = NormalizingSource::open(
        Arc::clone(&processes) as Arc<dyn MediaProcesses>,
        &config,
        single_plan().into(),
        dir.path(),
        GainPolicy::DEFAULT,
        Some(40.0),
    )
    .await
    .expect("open");

    let limit = Duration::from_secs(30);
    let window = tokio::time::timeout(limit, source.window(start_cs)).await;

    let window = window.expect("in time").expect("window");
    assert!(!window.is_finished());
    writer.append(&bytes[received..]).await.expect("append");
    writer.complete();
    let ended = tokio::time::timeout(limit, window.finish()).await;
    ended.expect("the window goes on").expect("window");
    let probed = lc_media::probe::probe(&config.tools.ffprobe, window.spool_path(), limit)
        .await
        .expect("probe");
    assert!(probed.has_audio && probed.has_video);
    let inputs = processes.inputs.lock().unwrap().clone();
    (inputs, probed.duration_sec.expect("duration"))
}

/// The same with real videos: a far window opens while the source still
/// arrives, and lasts until its end.
#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_real_window_opens_far_in_a_growing_source() {
    for (name, movflags, entered) in [
        ("video.mp4", "+faststart", "indexed"),
        (
            "fragments.mp4",
            "frag_keyframe+empty_moov+default_base_moof",
            "cut",
        ),
        // Fragments that tell where they are from the start of the file.
        ("absolute.mp4", "frag_keyframe+empty_moov", "output"),
        ("video.ts", "", "output"),
    ] {
        let picture = "testsrc2=size=320x180:rate=25:duration=40";
        let (inputs, duration) = real_window(name, picture, movflags, 3_000).await;
        assert_eq!(inputs, ["other", entered], "{name}");
        assert!((duration - 10.0).abs() < 0.3, "{name}: {duration} s");
    }
}

/// ffmpeg cannot go back in what it read to know the source: it finds nothing to
/// show there.
#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_real_window_opens_near_the_start_of_a_large_source() {
    let picture = "testsrc2=size=640x360:rate=25:duration=40,noise=alls=60:allf=t";
    let (inputs, duration) = real_window("video.mp4", picture, "+faststart", 100).await;
    assert_eq!(inputs, ["other", "indexed", "other"]);
    assert!((duration - 39.0).abs() < 0.3, "{duration} s");
}

/// Only the first output starts with the source: the dates of a window are its
/// own.
#[tokio::test]
async fn a_window_never_enters_another_window() {
    let dir = TempDir::new().expect("temp dir");
    let output = mp4_output(&[0, 10, 20]);
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_output(output));
    let source = open_growing(&processes, single_plan(), &dir).await;
    let window = source.window(1_234).await.expect("window");
    let _other = window.window(1_234).await.expect("window of a window");
    assert_eq!(processes.jobs()[2].inputs, InputsKind::SingleStdin);
}

/// A copied first generation cannot start a window between keyframes: the
/// window must re-encode its video with NVENC.
#[tokio::test(start_paused = true)]
async fn a_copy_window_is_reencoded_for_an_exact_start() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    assert_eq!(
        processes.jobs()[0].video,
        VideoTreatment::Copy,
        "the fixture must start with a copied video"
    );

    processes.complete_main();
    let _window = source.window(1_234).await.expect("window");

    let jobs = processes.jobs();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].start_cs, 1_234);
    match &jobs[1].video {
        VideoTreatment::Encode {
            encoder,
            source_codec,
            ..
        } => {
            assert_eq!(encoder, NVENC_ENCODER);
            assert_eq!(source_codec.as_deref(), Some("h264"));
        }
        other => panic!("a copied window must be re-encoded with NVENC, got {other:?}"),
    }
}

/// A video window cannot be exact without NVENC: it is refused before any new
/// fragmented job is spawned.
#[tokio::test(start_paused = true)]
async fn a_copy_window_without_nvenc_is_refused() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_nvenc(false));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    let jobs_before = processes.jobs().len();

    processes.complete_main();
    let error = match source.window(1_234).await {
        Ok(_) => panic!("a video window without NVENC must be refused"),
        Err(error) => error,
    };

    assert!(error.is(MediaErrorCode::UnsupportedSource), "{error:?}");
    assert!(error.message().contains("NVENC"), "{error:?}");
    assert_eq!(
        processes.jobs().len(),
        jobs_before,
        "a refused window must not spawn a fragmented job"
    );
}

/// An audio-only window stays `NoVideo`: it is exact without NVENC and keeps
/// its MP3 output.
#[tokio::test(start_paused = true)]
async fn an_audio_window_keeps_no_video() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.has_video = false;
    probe.has_audio = false;
    probe.video_codec = None;
    probe.pixel_format = None;
    let processes = Arc::new(FakeProcesses::new(probe).with_nvenc(false));
    let source = open_direct(
        &processes,
        &MediaConfig::default(),
        single_plan(),
        dir.path(),
    )
    .await
    .expect("open");

    processes.complete_main();
    let window = source.window(1_234).await.expect("audio window");

    let jobs = processes.jobs();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].start_cs, 1_234);
    assert_eq!(jobs[1].video, VideoTreatment::NoVideo);
    assert_eq!(window.head().content_type, AUDIO_MIME);
}

/// A window opened after the source was aborted must fail before spawning an
/// output on acquisition files that are already gone.
#[tokio::test(start_paused = true)]
async fn a_window_after_abort_fails_fast() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");

    source.abort();
    let error = match source.window(0).await {
        Ok(_) => panic!("a window opened on an aborted source"),
        Err(error) => error,
    };

    assert!(error.is(MediaErrorCode::UnsupportedSource), "{error:?}");
    assert_eq!(
        processes.jobs().len(),
        1,
        "a window job was spawned on an aborted source"
    );
}

/// Aborting the first generation stops the meter, the output and every
/// acquisition file.
#[tokio::test(start_paused = true)]
async fn abort_stops_every_process() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        split_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    processes.complete_audio();
    let source = task.await.expect("task").expect("open");

    source.abort();

    assert_eq!(processes.meter_aborts(), 1);
    assert_eq!(processes.output_aborts(), 1);
    let main = processes.main_file();
    let audio = processes.audio_file().expect("audio file");
    assert!(main.is_finished());
    assert!(!main.path().exists(), "the main spool survived");
    assert!(audio.is_finished());
    assert!(!audio.path().exists(), "the audio spool survived");
}

/// Cancelling an open that still waits for its decision tears down everything
/// it started.
#[tokio::test(start_paused = true)]
async fn dropping_open_aborts_everything() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );

    let _sender = wait_for_meter(&processes).await;
    task.abort();
    drop(task.await);

    assert_eq!(
        processes.meter_aborts(),
        1,
        "the meter survived the cancelled open"
    );
    let main = processes.main_file();
    assert!(main.is_finished());
    assert!(
        !main.path().exists(),
        "the acquisition spool survived the cancelled open"
    );
}

/// Dropping a window without aborting it must stop its own output and remove
/// its spool, without touching the source it came from.
#[tokio::test(start_paused = true)]
async fn a_dropped_window_stops_its_output() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");

    let window = source.window(0).await.expect("window");
    let window_path = window.spool_path().to_path_buf();
    assert!(window_path.exists());
    assert_eq!(processes.output_aborts(), 0);

    drop(window);

    assert_eq!(
        processes.output_aborts(),
        1,
        "the dropped window left its output running"
    );
    assert!(
        !window_path.exists(),
        "the dropped window left its spool file"
    );
    assert_eq!(processes.meter_aborts(), 0, "the source meter was stopped");
    assert!(
        processes.main_file().path().exists(),
        "the source acquisition was removed"
    );
}

/// A window that still encodes needs the downloaded source: retiring the
/// first generation must not remove it before the last window is gone.
#[tokio::test(start_paused = true)]
async fn a_running_window_keeps_the_acquisition_of_a_retired_source() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    processes.complete_main();
    let window = source.window(1_234).await.expect("window");

    source.abort();
    drop(source);

    let main = processes.main_file();
    assert!(
        main.path().exists(),
        "the source of a running window was removed"
    );
    assert_eq!(processes.output_aborts(), 2, "only the first output stops");

    drop(window);
    assert!(!main.path().exists(), "the source survived its last window");
}

/// A file that belongs to the caller, as an upload still being received.
struct Borrowed {
    writer: GrowingWriter,
    file: GrowingFile,
    /// Dropped with its last owner.
    owner: Arc<()>,
}

impl Borrowed {
    async fn new(dir: &TempDir) -> Self {
        let (mut writer, file) =
            growing_file(dir.path().join("upload.bin")).expect("borrowed spool");
        // Long enough to be told apart from the start of an MP4 at once.
        writer
            .append(b"upload-bytes of no MP4")
            .await
            .expect("append");
        Self {
            writer,
            file,
            owner: Arc::new(()),
        }
    }

    fn plan(&self) -> AcquirePlan {
        AcquirePlan::Borrowed(BorrowedFile {
            file: self.file.clone(),
            owner: Arc::clone(&self.owner) as Arc<_>,
        })
    }

    /// Whether the caller can go on as if nothing had read its file.
    async fn assert_untouched(&mut self) {
        assert!(!self.file.is_finished(), "the borrowed file was stopped");
        assert!(self.file.path().exists(), "the borrowed file was removed");
        self.writer
            .append(b"more")
            .await
            .expect("the upload can go on");
    }
}

/// The upload goes on after a pipeline that could not start.
#[tokio::test(start_paused = true)]
async fn a_failed_opening_leaves_the_borrowed_file() {
    let dir = TempDir::new().expect("temp dir");
    let mut borrowed = Borrowed::new(&dir).await;
    let processes = Arc::new(FakeProcesses::new(probe_video()).with_first_fragment_failure());
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        borrowed.plan(),
        dir.path().join("spool"),
    );
    std::fs::create_dir_all(dir.path().join("spool")).expect("spool dir");
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    open_error(task.await.expect("task"));

    assert_eq!(processes.output_aborts(), 1);
    assert_eq!(processes.meter_aborts(), 1);
    borrowed.assert_untouched().await;
    assert_eq!(Arc::strong_count(&borrowed.owner), 1, "the owner leaked");
}

/// A cancelled opening leaves the upload alone too.
#[tokio::test(start_paused = true)]
async fn a_cancelled_opening_leaves_the_borrowed_file() {
    let dir = TempDir::new().expect("temp dir");
    let mut borrowed = Borrowed::new(&dir).await;
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        borrowed.plan(),
        dir.path().to_path_buf(),
    );
    let _sender = wait_for_meter(&processes).await;
    task.abort();
    drop(task.await);

    assert_eq!(processes.meter_aborts(), 1);
    borrowed.assert_untouched().await;
    assert_eq!(Arc::strong_count(&borrowed.owner), 1, "the owner leaked");
}

/// Stopping the stream stops what it started, not the upload it reads.
#[tokio::test(start_paused = true)]
async fn an_abort_leaves_the_borrowed_file() {
    let dir = TempDir::new().expect("temp dir");
    let mut borrowed = Borrowed::new(&dir).await;
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        borrowed.plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");

    source.abort();
    assert_eq!(processes.meter_aborts(), 1);
    assert_eq!(processes.output_aborts(), 1);
    borrowed.assert_untouched().await;
    drop(source);
    borrowed.assert_untouched().await;
}

/// A stream that fails once its upload is here still gives the file back, with
/// what keeps it on disk.
#[tokio::test(start_paused = true)]
async fn a_stream_gives_its_upload_back_once_received_whole() {
    let dir = TempDir::new().expect("temp dir");
    let borrowed = Borrowed::new(&dir).await;
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        borrowed.plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    assert!(source.whole_upload().is_none(), "the upload still runs");

    borrowed.writer.complete();

    let whole = source.whole_upload().expect("the received file");
    assert_eq!(whole.file.path(), borrowed.file.path());
    drop(source);
    assert_eq!(
        Arc::strong_count(&borrowed.owner),
        2,
        "the file went with the stream"
    );
}

/// The upload folder must outlive every reader of the upload.
#[tokio::test(start_paused = true)]
async fn the_owner_is_kept_until_the_last_window_is_gone() {
    let dir = TempDir::new().expect("temp dir");
    let borrowed = Borrowed::new(&dir).await;
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        borrowed.plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    let window = source.window(1_234).await.expect("window");

    source.abort();
    drop(source);
    assert_eq!(
        Arc::strong_count(&borrowed.owner),
        2,
        "a window lost the folder it reads"
    );
    drop(window);
    assert_eq!(Arc::strong_count(&borrowed.owner), 1, "the owner leaked");
}

/// The opener of the server reads an upload without owning it.
#[tokio::test(start_paused = true)]
async fn the_opener_streams_a_borrowed_file() {
    let dir = TempDir::new().expect("temp dir");
    let mut borrowed = Borrowed::new(&dir).await;
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let opener = NormalizingOpener::new(Arc::clone(&processes) as Arc<dyn MediaProcesses>);
    let config = MediaConfig::default();
    assert_eq!(
        opener
            .declared_duration(&config, &borrowed.file)
            .await
            .expect("duration"),
        Some(600.0)
    );

    let input = BorrowedFile {
        file: borrowed.file.clone(),
        owner: Arc::clone(&borrowed.owner) as Arc<_>,
    };
    let spool = dir.path().to_path_buf();
    let task = tokio::spawn(async move { opener.open_file(&config, input, &spool).await });
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");

    assert_eq!(source.head().duration_cs, Some(60_000));
    assert_eq!(
        source.finalize_inputs().expect("inputs").main,
        borrowed.file.path()
    );
    source.abort();
    borrowed.assert_untouched().await;
}

/// An upload that fails before the first fragment refuses the stream.
#[tokio::test(start_paused = true)]
async fn a_failed_borrowed_file_refuses_the_opening() {
    let dir = TempDir::new().expect("temp dir");
    let Borrowed {
        writer,
        file,
        owner,
    } = Borrowed::new(&dir).await;
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        AcquirePlan::Borrowed(BorrowedFile { file, owner }),
        dir.path().to_path_buf(),
    );
    let _sender = wait_for_meter(&processes).await;
    writer.fail(MediaError::new(
        MediaErrorCode::DownloadFailed,
        "upload cancelled",
    ));
    let error = open_error(task.await.expect("task"));
    assert!(error.message().contains("upload cancelled"), "{error:?}");
}

/// A seek replaced while its window still starts leaves nothing behind.
#[tokio::test(start_paused = true)]
async fn a_cancelled_window_removes_its_spool() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    let spools = || {
        std::fs::read_dir(dir.path())
            .expect("spool dir")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("normalized-")
            })
            .count()
    };
    assert_eq!(spools(), 1);
    processes.first_fragment_hangs.store(true, Ordering::SeqCst);

    let cancelled = tokio::time::timeout(Duration::from_millis(50), source.window(1_234)).await;

    assert!(cancelled.is_err(), "the window must still be starting");
    assert_eq!(processes.output_aborts(), 1, "its output kept running");
    assert_eq!(spools(), 1, "the cancelled window left its spool");
}

/// Stopping one generation's output leaves the source, its meter and its
/// acquisition running, so a later window can still be opened.
#[tokio::test(start_paused = true)]
async fn stop_output_keeps_the_source_running() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
    );
    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");
    let first_path = source.spool_path().to_path_buf();

    source.stop_output();

    assert_eq!(processes.output_aborts(), 1, "the output was not stopped");
    assert!(!first_path.exists(), "the stopped output spool survived");
    assert_eq!(processes.meter_aborts(), 0, "stop_output stopped the meter");
    let main = processes.main_file();
    assert!(!main.is_finished(), "stop_output aborted the acquisition");

    let window = source.window(0).await.expect("a window after stop_output");
    assert_eq!(processes.jobs().len(), 2);
    assert_ne!(window.spool_path(), first_path);
}

/// The cached file is made from the normalized output, and the exact level from
/// the received files.
#[tokio::test]
async fn the_final_file_is_made_from_the_output_and_the_received_files() {
    for (plan, split) in [(split_plan(), true), (single_plan(), false)] {
        let dir = TempDir::new().expect("temp dir");
        let processes = Arc::new(FakeProcesses::new(probe_video()));
        let source = open_growing(&processes, plan, &dir).await;

        let inputs = source.finalize_inputs().expect("inputs");

        assert_eq!(inputs.output, source.spool_path());
        assert_eq!(inputs.main, processes.main_file().path());
        let received = processes.state.lock().unwrap().audio_file.clone();
        assert_eq!(received.is_some(), split);
        let received = received.map(|audio| audio.path().to_path_buf());
        assert_eq!(inputs.audio, received);
    }
}

/// A source that needs an encode without a usable NVENC falls back.
#[tokio::test(start_paused = true)]
async fn a_cpu_encode_falls_back() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.video_codec = Some("hevc".to_string());
    let processes = Arc::new(FakeProcesses::new(probe).with_nvenc(false));

    let mut config = MediaConfig::default();
    config.download.timeout = Duration::from_secs(2);
    let error = open_error(open_direct(&processes, &config, single_plan(), dir.path()).await);

    assert!(error.is(MediaErrorCode::UnsupportedSource), "{error:?}");
    assert!(processes.jobs().is_empty(), "a CPU encode was started");
    assert_eq!(
        processes.meter_aborts(),
        1,
        "the meter survived the CPU-encode fallback"
    );
    let main = processes.main_file();
    assert!(main.is_finished());
    assert!(
        !main.path().exists(),
        "the acquisition spool survived the CPU-encode fallback"
    );
}

/// A source that needs an NVENC encode with no free slot falls back as soon as
/// the treatment is planned: no output job runs and the level decision is not
/// awaited.
#[tokio::test(start_paused = true)]
async fn a_missing_nvenc_slot_refuses_before_the_decision() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.video_codec = Some("hevc".to_string());
    let processes = Arc::new(
        FakeProcesses::new(probe)
            .with_nvenc(true)
            .with_encode_slot(false),
    );

    let started = tokio::time::Instant::now();
    let error = open_error(
        open_direct(
            &processes,
            &MediaConfig::default(),
            single_plan(),
            dir.path(),
        )
        .await,
    );

    assert!(error.is(MediaErrorCode::UnsupportedSource), "{error:?}");
    assert!(error.message().contains("NVENC"), "{error:?}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the refusal waited for the 4 s decision budget: {:?}",
        started.elapsed()
    );
    assert!(
        processes.jobs().is_empty(),
        "an output job was spawned without a NVENC slot"
    );
    assert_eq!(
        processes.meter_aborts(),
        1,
        "the meter survived the NVENC refusal"
    );
    let main = processes.main_file();
    assert!(main.is_finished());
    assert!(
        !main.path().exists(),
        "the acquisition spool survived the NVENC refusal"
    );
}

/// Normalization disabled starts without a meter and keeps the level.
#[tokio::test(start_paused = true)]
async fn normalization_off_keeps_the_level() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let mut config = MediaConfig::default();
    config.video.audio_normalize = false;

    let source = open_direct(&processes, &config, single_plan(), dir.path())
        .await
        .expect("open");

    assert_eq!(processes.meter_count(), 0);
    assert_eq!(
        source.outcome(),
        Some(NormalizedOutcome::Exact {
            level: AudioLevel::Keep
        })
    );
    let jobs = processes.jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].level, AudioLevel::Keep);
}

/// A split source only starts its output once the separate audio track is a
/// complete file, even after the level is already decided.
#[tokio::test(start_paused = true)]
async fn a_split_source_waits_for_the_audio_track_before_its_output() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let task = open_task(
        Arc::clone(&processes),
        MediaConfig::default(),
        split_plan(),
        dir.path().to_path_buf(),
    );

    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| {
        progress.integrated_lufs = Some(-20.0);
        progress.complete = true;
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        processes.jobs().is_empty(),
        "the output started before the audio file completed"
    );
    assert!(
        !task.is_finished(),
        "open returned before the audio file completed"
    );

    processes.complete_audio();
    let source = task.await.expect("task").expect("open");
    assert!(matches!(
        source.outcome(),
        Some(NormalizedOutcome::Exact { .. })
    ));
    assert_eq!(processes.jobs().len(), 1);
}

/// A probe without a duration still gives the overlay the resolver's hint.
#[tokio::test(start_paused = true)]
async fn head_duration_falls_back_to_the_hint() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.duration_sec = None;
    let processes = Arc::new(FakeProcesses::new(probe));
    let task = open_task_with_hint(
        Arc::clone(&processes),
        MediaConfig::default(),
        single_plan(),
        dir.path().to_path_buf(),
        Some(12.5),
    );

    let sender = wait_for_meter(&processes).await;
    sender.send_modify(|progress| progress.complete = true);
    let source = task.await.expect("task").expect("open");

    assert_eq!(source.head().duration_cs, Some(1_250));
}

/// Without any known duration the play would end at a guess: the link takes the
/// full ingestion, at once and with everything stopped.
#[tokio::test(start_paused = true)]
async fn a_source_without_a_known_duration_is_refused_at_once() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.duration_sec = None;
    let processes = Arc::new(FakeProcesses::new(probe));
    let started = tokio::time::Instant::now();

    let error = open_direct_with_hint(
        &processes,
        &MediaConfig::default(),
        single_plan(),
        dir.path(),
        None,
    )
    .await
    .err()
    .expect("refused");

    assert_eq!(error.code(), MediaErrorCode::UnsupportedSource);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "waited for the level"
    );
    assert!(processes.jobs().is_empty());
}

/// The limit of the classic ingestion holds for a stream, on the probe as on
/// the resolver's hint; a sound is not limited.
#[tokio::test(start_paused = true)]
async fn a_video_over_the_duration_limit_is_refused() {
    let mut sound = probe_video();
    sound.has_video = false;
    sound.video_codec = None;
    let mut unknown = probe_video();
    unknown.duration_sec = None;
    let config = |max| {
        let mut config = MediaConfig::default();
        config.video.max_duration_sec = Some(max);
        config
    };
    for (probe, hint, max, refused) in [
        (probe_video(), None, 599, true),
        (probe_video(), None, 600, false),
        (unknown.clone(), Some(600.0), 599, true),
        (unknown, Some(600.0), 600, false),
        (sound, None, 1, false),
    ] {
        let dir = TempDir::new().expect("temp dir");
        let processes = Arc::new(FakeProcesses::new(probe));
        let task = open_task_with_hint(
            Arc::clone(&processes),
            config(max),
            single_plan(),
            dir.path().to_path_buf(),
            hint,
        );
        let sender = wait_for_meter(&processes).await;
        sender.send_modify(|progress| progress.complete = true);
        let opened = task.await.expect("task");
        let code = opened.err().map(|error| error.code());
        assert_eq!(
            code,
            refused.then_some(MediaErrorCode::VideoDurationLimit),
            "limit {max}, hint {hint:?}"
        );
        assert_eq!(processes.jobs().is_empty(), refused);
    }
}

/// The header is read from the real file, in the container the probe found.
#[tokio::test]
async fn the_declared_duration_is_read_from_the_file() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("sound.mp3");
    let mut probe = probe_video();
    probe.format_name = Some("mp3".to_string());
    assert!(!super::normalizing::header_declares_duration(&path, &probe, 48).await);
    let frame = [
        &[0xff, 0xfb, 0x90, 0x40][..],
        &[0; 32],
        b"Xing\x00\x00\x00\x01\x00\x00\x00\x19",
    ]
    .concat();
    std::fs::write(&path, frame).expect("file");
    assert!(super::normalizing::header_declares_duration(&path, &probe, 48).await);
    // The size given is the one before the probe.
    probe.format_name = Some("mov,mp4,m4a,3gp,3g2,mj2".to_string());
    std::fs::write(&path, b"\x00\x00\x00\x08moov").expect("file");
    for (received, declared) in [(7, false), (8, true)] {
        let found = super::normalizing::header_declares_duration(&path, &probe, received).await;
        assert_eq!(found, declared, "{received}");
    }
    probe.format_name = Some("mpegts".to_string());
    assert!(!super::normalizing::header_declares_duration(&path, &probe, 48).await);
}

/// A fragmented job encoding on NVENC.
fn nvenc_job() -> FragmentedJob {
    FragmentedJob {
        inputs: OutputInputs::Single {
            from: InputFeed::File(PathBuf::from("source.mp4")),
        },
        start_cs: 0,
        video: VideoTreatment::Encode {
            encoder: NVENC_ENCODER.to_string(),
            preset: "p4".to_string(),
            scale: None,
            source_codec: Some("hevc".to_string()),
        },
        level: AudioLevel::Keep,
        card: None,
    }
}

/// A fragmented job that only copies the video stream.
fn copy_job() -> FragmentedJob {
    FragmentedJob {
        inputs: OutputInputs::Single {
            from: InputFeed::File(PathBuf::from("source.mp4")),
        },
        start_cs: 0,
        video: VideoTreatment::Copy,
        level: AudioLevel::Keep,
        card: None,
    }
}

/// The NVENC semaphore bounds encoded streams; the permit belongs to the
/// returned output and comes back when it is dropped, and a copy never takes
/// one.
#[tokio::test]
async fn nvenc_permits_bound_encoded_streams() {
    let dir = TempDir::new().expect("temp dir");
    let inner = Arc::new(FakeProcesses::new(probe_video()));
    let processes = PermitProcesses::new(
        Arc::clone(&inner) as Arc<dyn MediaProcesses>,
        Arc::new(Semaphore::new(1)),
    );
    let config = MediaConfig::default();

    let (writer, _first_file) = growing_file(dir.path().join("first.mp4")).expect("first spool");
    let first = processes
        .spawn_fragmented(&config, nvenc_job(), writer)
        .expect("the first NVENC encode takes the only permit");

    let (writer, _second_file) = growing_file(dir.path().join("second.mp4")).expect("second spool");
    let error = match processes.spawn_fragmented(&config, nvenc_job(), writer) {
        Ok(_) => panic!("a second NVENC encode was allowed"),
        Err(error) => error,
    };
    assert!(error.is(MediaErrorCode::UnsupportedSource), "{error:?}");
    assert!(error.message().contains("NVENC"), "{error:?}");

    // A copy never needs the NVENC permit, even while the only one is taken.
    let (writer, _copy_file) = growing_file(dir.path().join("copy.mp4")).expect("copy spool");
    let copy = processes
        .spawn_fragmented(&config, copy_job(), writer)
        .expect("a copy takes no NVENC permit");

    drop(first);
    let (writer, _third_file) = growing_file(dir.path().join("third.mp4")).expect("third spool");
    let third = processes
        .spawn_fragmented(&config, nvenc_job(), writer)
        .expect("dropping the first output releases its permit");

    assert_eq!(
        inner.jobs().len(),
        3,
        "the refused encode must never reach the real processes"
    );
    drop(third);
    drop(copy);
}

/// A bounded encode is the real one: it stops when asked, and the permits say
/// nothing of the hardware.
#[tokio::test]
async fn a_bounded_encode_stops_the_real_one() {
    let dir = TempDir::new().expect("temp dir");
    let config = MediaConfig::default();
    for nvenc in [true, false] {
        let inner = Arc::new(FakeProcesses::new(probe_video()).with_nvenc(nvenc));
        let processes = PermitProcesses::new(
            Arc::clone(&inner) as Arc<dyn MediaProcesses>,
            Arc::new(Semaphore::new(1)),
        );
        assert_eq!(processes.nvenc_available(&config).await, nvenc);
        let path = dir.path().join(format!("{nvenc}.mp4"));
        let (writer, _file) = growing_file(path).expect("spool");
        let output = processes
            .spawn_fragmented(&config, nvenc_job(), writer)
            .expect("encode");
        assert_eq!(inner.output_aborts(), 0);
        output.abort();
        assert_eq!(inner.output_aborts(), 1);
    }
}

/// Only the permits limit the encodes: ffmpeg alone always has room.
#[test]
fn ffmpeg_without_permits_always_has_a_free_slot() {
    assert!(FfmpegProcesses::default().encode_slot_available());
}

/// An encode that ended gives its NVENC permit back even while its output is
/// still being read: playback lasts far longer than the encode.
#[tokio::test]
async fn an_ended_encode_releases_its_permit_while_it_is_played() {
    let dir = TempDir::new().expect("temp dir");
    let inner = Arc::new(FakeProcesses::new(probe_video()));
    let processes = PermitProcesses::new(
        Arc::clone(&inner) as Arc<dyn MediaProcesses>,
        Arc::new(Semaphore::new(1)),
    );
    let (writer, file) = growing_file(dir.path().join("first.mp4")).expect("first spool");
    let _played = processes
        .spawn_fragmented(&MediaConfig::default(), nvenc_job(), writer)
        .expect("the first NVENC encode takes the only permit");
    assert!(!processes.encode_slot_available());

    let writer = inner.take_output_writer().await.expect("output writer");
    writer.complete();
    file.wait_finished().await.expect("the encode ended");

    for _ in 0..200 {
        if processes.encode_slot_available() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the permit of an ended encode was never released");
}

/// A tweet card whose own video is 16:9.
fn tweet_card() -> ProgressiveCard {
    ProgressiveCard::Tweet {
        content: Box::new(lc_media::tweet_card::TweetCardContent {
            author_name: "Someone".to_string(),
            author_handle: "someone".to_string(),
            text: "a tweet with a video".to_string(),
            video: Some(lc_media::tweet_card::TweetVideo { aspect: 16.0 / 9.0 }),
            ..Default::default()
        }),
        target: lc_media::tweet_card::CardVideoTarget::Parent,
    }
}

fn card_plan() -> SourcePlan {
    SourcePlan {
        acquire: single_plan(),
        card: Some(tweet_card()),
    }
}

/// Size of `card` laid over the probed video, as the source renders it.
fn card_size(card: &ProgressiveCard, probe: &ProbeInfo, config: &MediaConfig) -> (u32, u32) {
    let dir = TempDir::new().expect("temp dir");
    let rendered = card.render(probe.width, probe.height).expect("render");
    let overlay = CardOverlay::write(
        &rendered,
        card.target(),
        config.video.max_height,
        dir.path(),
    )
    .expect("overlay");
    (overlay.width(), overlay.height())
}

/// Card directories left in the spool directory.
fn card_dirs(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .expect("spool dir")
        .filter(|entry| {
            entry.as_ref().is_ok_and(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(CARD_DIR_PREFIX)
            })
        })
        .count()
}

/// A video shown in a card is not cropped: the card is what plays, so the
/// black bands of the video inside it are never read.
#[tokio::test(start_paused = true)]
async fn a_carded_source_reads_no_crop() {
    let dir = TempDir::new().expect("temp dir");
    let config = MediaConfig::default();
    let mut probe = probe_video();
    probe.has_audio = false;
    probe.audio_codec = None;
    let processes = Arc::new(
        FakeProcesses::new(probe)
            .with_nvenc(true)
            .with_crop(CropVerdict::Cropped(letterbox()), Duration::ZERO),
    );
    let processes_dyn = Arc::clone(&processes) as Arc<dyn MediaProcesses>;
    let source = NormalizingSource::open(
        processes_dyn,
        &config,
        card_plan(),
        dir.path(),
        GainPolicy::DEFAULT,
        Some(600.0),
    )
    .await
    .expect("open");

    assert_eq!(source.head().crop, None);
    assert!(
        processes.crop_inputs().is_empty(),
        "{:?}",
        processes.crop_inputs()
    );
}

/// A video shown in a card is encoded even when it could be copied, plays at
/// the size of the card, and every window read from the source shows it too.
#[tokio::test(start_paused = true)]
async fn a_carded_source_is_encoded_at_the_size_of_its_card() {
    let dir = TempDir::new().expect("temp dir");
    let config = MediaConfig::default();
    let mut probe = probe_video();
    probe.has_audio = false;
    probe.audio_codec = None;
    let expected = card_size(&tweet_card(), &probe, &config);
    let processes = Arc::new(FakeProcesses::new(probe.clone()).with_nvenc(true));

    let processes_dyn = Arc::clone(&processes) as Arc<dyn MediaProcesses>;
    let source = NormalizingSource::open(
        processes_dyn,
        &config,
        card_plan(),
        dir.path(),
        GainPolicy::DEFAULT,
        Some(600.0),
    )
    .await
    .expect("open");

    let jobs = processes.jobs();
    assert_eq!(jobs.len(), 1);
    assert!(
        matches!(&jobs[0].video, VideoTreatment::Encode { encoder, .. } if encoder == NVENC_ENCODER),
        "{:?}",
        jobs[0].video
    );
    assert_eq!(jobs[0].card, Some(expected));
    assert_ne!(expected, (1_280, 720), "the card is not the video");
    let head = source.head();
    assert_eq!(
        (head.width, head.height),
        (Some(i64::from(expected.0)), Some(i64::from(expected.1)))
    );
    assert_eq!(card_dirs(dir.path()), 1);

    let window = source.window(1_000).await.expect("window");
    let jobs = processes.jobs();
    let last = jobs.last().expect("window job");
    assert_eq!(last.inputs, InputsKind::SingleStdin, "read from the source");
    assert_eq!(last.card, Some(expected));
    assert_eq!(
        (window.head().width, window.head().height),
        (head.width, head.height)
    );

    // The card goes with the last output that may read it.
    source.abort();
    drop(source);
    assert_eq!(card_dirs(dir.path()), 1, "the window still reads it");
    window.abort();
    drop(window);
    assert_eq!(card_dirs(dir.path()), 0);
}

/// Without NVENC a card would be drawn by the processor, which cannot follow
/// the play: the full ingestion renders it instead, and nothing is left.
#[tokio::test(start_paused = true)]
async fn a_carded_source_without_nvenc_falls_back() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.has_audio = false;
    probe.audio_codec = None;
    let processes = Arc::new(FakeProcesses::new(probe).with_nvenc(false));

    let processes_dyn = Arc::clone(&processes) as Arc<dyn MediaProcesses>;
    let opened = NormalizingSource::open(
        processes_dyn,
        &MediaConfig::default(),
        card_plan(),
        dir.path(),
        GainPolicy::DEFAULT,
        Some(600.0),
    )
    .await;

    let error = open_error(opened);
    assert!(error.is(MediaErrorCode::UnsupportedSource), "{error:?}");
    assert!(processes.jobs().is_empty());
    assert_eq!(card_dirs(dir.path()), 0);
}

/// A source without video cannot be shown in a card.
#[tokio::test(start_paused = true)]
async fn a_carded_source_without_video_falls_back() {
    let dir = TempDir::new().expect("temp dir");
    let mut probe = probe_video();
    probe.has_video = false;
    probe.video_codec = None;
    probe.has_audio = false;
    probe.audio_codec = None;
    let processes = Arc::new(FakeProcesses::new(probe).with_nvenc(true));

    let processes_dyn = Arc::clone(&processes) as Arc<dyn MediaProcesses>;
    let opened = NormalizingSource::open(
        processes_dyn,
        &MediaConfig::default(),
        card_plan(),
        dir.path(),
        GainPolicy::DEFAULT,
        Some(600.0),
    )
    .await;

    let error = open_error(opened);
    assert!(error.is(MediaErrorCode::UnsupportedSource), "{error:?}");
    assert!(processes.jobs().is_empty());
}
