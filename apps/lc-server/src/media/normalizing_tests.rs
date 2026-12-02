//! What these tests protect: a progressive source only starts its normalized
//! output once the level is decided (exact for a split source, estimated after
//! the budget for a single one), never measures twice when a window restarts
//! the output, refuses a CPU encode that could not keep up, keeps the level
//! untouched when normalization is off or there is no audio, and aborts every
//! process and spool on the fallback paths. Without this contract the overlay
//! would play an unnormalized stream, or a failed source would leak a meter, an
//! ffmpeg process and its spool.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lc_media::acquire::{AcquirePlan, Acquired};
use lc_media::config::MediaConfig;
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::fragmented::{FragmentedJob, InputFeed, OutputInputs};
use lc_media::growing::{growing_file, GrowingFile, GrowingWriter};
use lc_media::loudness_live::{GainPolicy, LoudnessProgress};
use lc_media::probe::ProbeInfo;
use lc_media::transcode::AudioLevel;
use tempfile::TempDir;
use tokio::sync::watch;

use super::normalizing::{
    LiveMeter, LiveOutput, MediaProcesses, NormalizedOutcome, NormalizingSource,
};
use super::progressive::ProgressiveSource;

/// How the inputs of a recorded fragmented job were fed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputsKind {
    SingleStdin,
    SingleFile,
    SplitStdin,
    SplitFile,
}

/// One job handed to the fake fragmented process.
#[derive(Clone, Debug)]
struct RecordedJob {
    start_cs: u64,
    level: AudioLevel,
    inputs: InputsKind,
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
    nvenc: AtomicBool,
    state: Mutex<FakeState>,
    meter_sender: Mutex<Option<watch::Sender<LoudnessProgress>>>,
    meter_count: AtomicUsize,
    meter_aborts: Arc<AtomicUsize>,
    jobs: Mutex<Vec<RecordedJob>>,
    output_writers: Mutex<Vec<Arc<tokio::sync::Mutex<Option<GrowingWriter>>>>>,
    output_aborts: Arc<AtomicUsize>,
    sequence: AtomicUsize,
}

impl FakeProcesses {
    fn new(probe: ProbeInfo) -> Self {
        Self {
            probe,
            nvenc: AtomicBool::new(true),
            state: Mutex::new(FakeState::default()),
            meter_sender: Mutex::new(None),
            meter_count: AtomicUsize::new(0),
            meter_aborts: Arc::new(AtomicUsize::new(0)),
            jobs: Mutex::new(Vec::new()),
            output_writers: Mutex::new(Vec::new()),
            output_aborts: Arc::new(AtomicUsize::new(0)),
            sequence: AtomicUsize::new(0),
        }
    }

    fn with_nvenc(self, available: bool) -> Self {
        self.nvenc.store(available, Ordering::SeqCst);
        self
    }

    fn meter_count(&self) -> usize {
        self.meter_count.load(Ordering::SeqCst)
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

    fn complete_audio(&self) {
        let writer = self.state.lock().unwrap().audio_writer.take();
        if let Some(writer) = writer {
            writer.complete();
        }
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
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst);
        let (mut main_writer, main_file) =
            growing_file(dir.join(format!("fake-{sequence}-main.bin"))).expect("main spool");
        main_writer
            .append(b"main-bytes")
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
        })
    }

    fn spawn_meter(
        &self,
        _config: &MediaConfig,
        _input: GrowingFile,
    ) -> MediaResult<Box<dyn LiveMeter>> {
        self.meter_count.fetch_add(1, Ordering::SeqCst);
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
        _file: &GrowingFile,
    ) -> MediaResult<ProbeInfo> {
        Ok(self.probe.clone())
    }

    fn spawn_fragmented(
        &self,
        _config: &MediaConfig,
        job: FragmentedJob,
        out: GrowingWriter,
    ) -> MediaResult<Box<dyn LiveOutput>> {
        let inputs = match &job.inputs {
            OutputInputs::Single {
                from: InputFeed::Stdin(_),
            } => InputsKind::SingleStdin,
            OutputInputs::Single {
                from: InputFeed::File(_),
            } => InputsKind::SingleFile,
            OutputInputs::Split {
                video: InputFeed::Stdin(_),
                ..
            } => InputsKind::SplitStdin,
            OutputInputs::Split {
                video: InputFeed::File(_),
                ..
            } => InputsKind::SplitFile,
        };
        self.jobs.lock().unwrap().push(RecordedJob {
            start_cs: job.start_cs,
            level: job.level,
            inputs,
        });
        let writer = Arc::new(tokio::sync::Mutex::new(Some(out)));
        self.output_writers
            .lock()
            .unwrap()
            .push(Arc::clone(&writer));
        Ok(Box::new(FakeOutput {
            writer,
            aborts: Arc::clone(&self.output_aborts),
        }))
    }

    async fn nvenc_available(&self, _config: &MediaConfig) -> bool {
        self.nvenc.load(Ordering::SeqCst)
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
}

#[async_trait]
impl LiveOutput for FakeOutput {
    async fn first_fragment(&self) -> MediaResult<()> {
        let mut slot = self.writer.lock().await;
        if let Some(writer) = slot.as_mut() {
            writer.append(b"fragment").await?;
        }
        Ok(())
    }

    fn abort(&self) {
        self.aborts.fetch_add(1, Ordering::SeqCst);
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

fn open_task(
    processes: Arc<FakeProcesses>,
    config: MediaConfig,
    plan: AcquirePlan,
    dir: PathBuf,
) -> tokio::task::JoinHandle<MediaResult<Arc<NormalizingSource>>> {
    tokio::spawn(async move {
        NormalizingSource::open(
            processes,
            &config,
            plan,
            &dir,
            GainPolicy::DEFAULT,
            Some(600.0),
        )
        .await
    })
}

async fn open_direct(
    processes: &Arc<FakeProcesses>,
    config: &MediaConfig,
    plan: AcquirePlan,
    dir: &Path,
) -> MediaResult<Arc<NormalizingSource>> {
    let processes = Arc::clone(processes) as Arc<dyn MediaProcesses>;
    NormalizingSource::open(
        processes,
        config,
        plan,
        dir,
        GainPolicy::DEFAULT,
        Some(600.0),
    )
    .await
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
#[tokio::test]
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

/// A single source is estimated once the 4 s budget is spent and enough audio
/// was measured; the estimated boost stays capped.
#[tokio::test]
async fn a_single_source_is_estimated_after_four_seconds() {
    let dir = TempDir::new().expect("temp dir");
    let processes = Arc::new(FakeProcesses::new(probe_video()));
    let started = std::time::Instant::now();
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

/// A source without audio needs no meter and keeps its level.
#[tokio::test]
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
    assert_eq!(source.head().content_type, "video/mp4");
}

/// An unreadable measurement falls back and aborts everything already started.
#[tokio::test]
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

/// A writer that fails after dispatch fails the stream readers too.
#[tokio::test]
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
#[tokio::test]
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

/// Aborting the first generation stops the meter, the output and every
/// acquisition file.
#[tokio::test]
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

/// A source that needs an encode without a usable NVENC falls back.
#[tokio::test]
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
    assert!(processes.main_file().is_finished());
}

/// Normalization disabled starts without a meter and keeps the level.
#[tokio::test]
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
