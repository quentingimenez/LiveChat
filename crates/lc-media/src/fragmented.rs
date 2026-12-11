//! Normalized output written while the source still arrives.
//!
//! One ffmpeg process reads the source (stdin while it is still downloading, a
//! file once it is complete), applies the decided gain and writes a fragmented
//! MP4 (an MP3 for audio-only sources) to its stdout. That stream is pumped
//! into a [`GrowingWriter`], so playback can start at the first fragment.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::watch;

use crate::card_overlay::{CardOverlay, CARD_VIDEO_LABEL};
use crate::config::MediaConfig;
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::fragment_cut::FragmentCut;
use crate::growing::{GrowingFile, GrowingWriter};
use crate::loudness_live::{end_of_input, feed};
use crate::probe::ProbeInfo;
use crate::transcode::{
    nvenc_decode_args, nvenc_quality_args, push_audio_level, push_audio_level_from_zero,
    resolve_video_encoder, scale_filter, video_stream_is_normalized, AudioLevel, AUDIO_BITRATE,
    CONSTANT_FRAME_RATE, NVENC_ENCODER,
};

/// MP3 bytes after which the output is considered started.
const MP3_FIRST_BYTES: u64 = 64 * 1024;
/// Lines of ffmpeg's log kept for the error message.
const LOG_TAIL_LINES: usize = 8;

/// Bytes of a growing file, as they arrive.
type PipedBytes = Box<dyn AsyncRead + Send + Unpin>;

/// Where an input of the output process comes from.
#[derive(Clone)]
pub enum InputFeed {
    /// A source still being written, piped into ffmpeg's stdin.
    ///
    /// ffmpeg reaches a position by decoding it from its start.
    Stdin(GrowingFile),
    /// The same, with a header that tells where each sample is: ffmpeg skips to
    /// a position.
    Indexed(GrowingFile),
    /// A fragmented source still being written, piped from a keyframe on.
    Cut {
        /// The source.
        file: GrowingFile,
        /// Where it is entered.
        cut: FragmentCut,
    },
    /// A complete file on disk.
    File(PathBuf),
}

/// The inputs of one output process (at most one of them is piped).
#[derive(Clone)]
pub enum OutputInputs {
    /// One source carrying the video and the audio.
    Single {
        /// The source.
        from: InputFeed,
    },
    /// Separate video and audio sources (the video is input 0, the audio 1).
    ///
    /// Both files are read on one clock: their dates are kept, moved so that
    /// `origin_us` is at zero. A sound that starts later than its picture in
    /// its own file stays late, and the one before the picture is not played.
    Split {
        /// The video source.
        video: InputFeed,
        /// The audio track, always complete.
        audio: PathBuf,
        /// Where the video file starts, microseconds on the dates of both
        /// files: positions count from it, as in a file of both tracks.
        origin_us: i64,
    },
    /// A normalized output still being written, entered at one of its keyframes.
    Normalized {
        /// The output.
        output: GrowingFile,
        /// Where it is entered.
        cut: FragmentCut,
    },
}

impl OutputInputs {
    /// The piped file, and where it is entered when it is not from its start.
    fn piped(&self) -> Option<(&GrowingFile, Option<FragmentCut>)> {
        let feed = match self {
            Self::Single { from } => from,
            Self::Split { video, .. } => video,
            Self::Normalized { output, cut } => return Some((output, Some(*cut))),
        };
        match feed {
            InputFeed::Stdin(file) | InputFeed::Indexed(file) => Some((file, None)),
            InputFeed::Cut { file, cut } => Some((file, Some(*cut))),
            InputFeed::File(_) => None,
        }
    }

    /// Whether ffmpeg has to decode its piped input from its start.
    fn is_decoded_from_its_start(&self) -> bool {
        matches!(
            self,
            Self::Single {
                from: InputFeed::Stdin(_)
            } | Self::Split {
                video: InputFeed::Stdin(_),
                ..
            }
        )
    }

    /// The bytes piped into ffmpeg, when there are.
    fn reader(&self) -> Option<PipedBytes> {
        let (file, cut) = self.piped()?;
        Some(match cut {
            None => Box::new(file.reader(0)),
            Some(cut) => {
                let header = file.reader(0).take(cut.header_len);
                Box::new(header.chain(file.reader(cut.offset)))
            }
        })
    }
}

/// What happens to the video stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoTreatment {
    /// Already normalized: copied.
    Copy,
    /// Re-encoded to H.264.
    Encode {
        /// Encoder name (`libx264` or `h264_nvenc`).
        encoder: String,
        /// Encoder preset.
        preset: String,
        /// Video filter (height cap, even dimensions).
        scale: Option<String>,
        /// Codec of the source video, for the GPU decoder choice.
        source_codec: Option<String>,
    },
    /// Audio-only source: the output is an MP3.
    NoVideo,
}

/// One normalized output to write.
#[derive(Clone)]
pub struct FragmentedJob {
    /// The sources.
    pub inputs: OutputInputs,
    /// Start of the output in the source, centiseconds (0 = from the start).
    pub start_cs: u64,
    /// Video handling.
    pub video: VideoTreatment,
    /// Gain applied to the audio.
    pub level: AudioLevel,
    /// Card laid over the video of the source (see [`crate::card_overlay`]).
    ///
    /// Applied only to an encoded video read from the source: a normalized
    /// output already shows it.
    pub card: Option<Arc<CardOverlay>>,
}

/// Chooses between copying, encoding and dropping the video stream.
pub fn plan_video_treatment(
    probed: &ProbeInfo,
    config: &MediaConfig,
    nvenc_available: bool,
) -> VideoTreatment {
    if !probed.has_video {
        VideoTreatment::NoVideo
    } else if video_stream_is_normalized(probed, &config.video) {
        VideoTreatment::Copy
    } else {
        let (encoder, preset) = resolve_video_encoder(&config.video, nvenc_available);
        VideoTreatment::Encode {
            encoder,
            preset,
            scale: scale_filter(Some(probed), config.video.max_height),
            source_codec: probed.video_codec.clone(),
        }
    }
}

/// Video treatment of a source shown inside a card.
///
/// The card is laid over every frame, so the video is always encoded; the
/// card's own size replaces the height cap. A source without video cannot be
/// shown in a card.
pub fn card_video_treatment(
    probed: &ProbeInfo,
    config: &MediaConfig,
    nvenc_available: bool,
) -> MediaResult<VideoTreatment> {
    if !probed.has_video {
        return Err(MediaError::new(
            MediaErrorCode::UnsupportedSource,
            "une carte vidéo exige une source vidéo",
        ));
    }
    let (encoder, preset) = resolve_video_encoder(&config.video, nvenc_available);
    Ok(VideoTreatment::Encode {
        encoder,
        preset,
        scale: None,
        source_codec: probed.video_codec.clone(),
    })
}

/// Video treatment of a window that starts inside the source.
///
/// A copied video can only restart on a keyframe, and an output seek on a pipe
/// restarts on a non-keyframe. A window therefore re-encodes its video with
/// NVENC (decoding from the keyframe and discarding up to the requested
/// position is exact), or is refused when NVENC is unavailable. It keeps the
/// size of a copied picture, so that the picture does not change during a play.
pub fn window_video_treatment(
    first: &VideoTreatment,
    probed: &ProbeInfo,
    config: &MediaConfig,
    nvenc_available: bool,
) -> MediaResult<VideoTreatment> {
    match first {
        VideoTreatment::NoVideo => Ok(VideoTreatment::NoVideo),
        VideoTreatment::Encode { encoder, .. } if encoder == NVENC_ENCODER => Ok(first.clone()),
        VideoTreatment::Copy | VideoTreatment::Encode { .. } => {
            if !nvenc_available {
                return Err(MediaError::new(
                    MediaErrorCode::UnsupportedSource,
                    "une fenêtre vidéo exige NVENC",
                ));
            }
            let (_, preset) = resolve_video_encoder(&config.video, true);
            let max_height = match first {
                VideoTreatment::Copy => u32::MAX,
                _ => config.video.max_height,
            };
            Ok(VideoTreatment::Encode {
                encoder: NVENC_ENCODER.to_string(),
                preset,
                scale: scale_filter(Some(probed), max_height),
                source_codec: probed.video_codec.clone(),
            })
        }
    }
}

/// Treatment of a window that enters a normalized output instead of its source.
///
/// That output is H.264 and already has the right size.
#[must_use]
pub fn cut_video_treatment(window: VideoTreatment) -> VideoTreatment {
    match window {
        VideoTreatment::Encode {
            encoder, preset, ..
        } => VideoTreatment::Encode {
            encoder,
            preset,
            scale: None,
            source_codec: Some("h264".to_string()),
        },
        kept => kept,
    }
}

/// ffmpeg arguments writing the normalized output to stdout.
///
/// `-ss` goes before a file input (fast seek), and before a piped one that is
/// indexed. Another piped input cannot be seeked: the seek is then an output
/// option, after every input, which keeps a file audio aligned with the piped
/// video. What comes before it is decoded, from the start of the source or from
/// the keyframe where it is entered.
///
/// A cut input and the two files of a split source keep their dates, moved so
/// that their origin is at zero (`-copyts` and `-itsoffset`): left to ffmpeg,
/// each file would count from its own start, and a cut from the keyframe where
/// it is entered. The window then starts at its position on that clock, an
/// output seek; a file input is still sought to it first, without trimming it
/// there, since ffmpeg would trim it on another clock.
pub fn build_fragmented_args(job: &FragmentedJob) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostats", "-loglevel", "error"]
        .map(String::from)
        .to_vec();
    let seek = (job.start_cs > 0).then(|| format!("{:.2}", job.start_cs as f64 / 100.0));
    let cut = job.inputs.piped().and_then(|(_, cut)| cut);
    let origin_us = match &job.inputs {
        OutputInputs::Split { origin_us, .. } => Some(*origin_us),
        _ => cut.map(|cut| cut.start_us),
    };
    if origin_us.is_some() {
        args.push("-copyts".to_string());
    }
    let from_start = job.inputs.is_decoded_from_its_start();
    // With NVENC the GPU decodes too: those options belong to the video input only.
    let decode = match &job.video {
        VideoTreatment::Encode {
            encoder,
            source_codec,
            ..
        } if encoder == NVENC_ENCODER => nvenc_decode_args(source_codec.as_deref()),
        _ => Vec::new(),
    };
    // A cut input is fed from its keyframe on: only a file is sought.
    let sought = |file: Option<&PathBuf>| !from_start && (file.is_some() || cut.is_none());
    let input = |args: &mut Vec<String>, file: Option<&PathBuf>, decode: &[String]| {
        args.extend_from_slice(decode);
        match (origin_us, &seek) {
            (Some(origin_us), seek) => {
                if seek.is_some() && sought(file) {
                    // On the dates of the file, not from its own start.
                    let at_us = origin_us.saturating_add(cs_to_us(job.start_cs));
                    args.extend(
                        ["-noaccurate_seek", "-seek_timestamp", "1", "-ss"].map(String::from),
                    );
                    args.push(format!("{:.6}", at_us as f64 / 1_000_000.0));
                }
                let offset = origin_us.saturating_neg() as f64 / 1_000_000.0;
                args.extend(["-itsoffset".to_string(), format!("{offset:.6}")]);
            }
            (None, Some(seek)) if !from_start => args.extend(["-ss".to_string(), seek.clone()]),
            (None, _) => {}
        }
        args.push("-i".to_string());
        args.push(file.map_or("pipe:0".to_string(), |path| path.display().to_string()));
    };
    let file = |feed: &InputFeed| match feed {
        InputFeed::File(path) => Some(path.clone()),
        _ => None,
    };
    let (audio_map, card_input) = match &job.inputs {
        OutputInputs::Single { from } => {
            input(&mut args, file(from).as_ref(), &decode);
            ("0:a:0?", 1)
        }
        OutputInputs::Split { video, audio, .. } => {
            input(&mut args, file(video).as_ref(), &decode);
            input(&mut args, Some(audio), &[]);
            ("1:a:0", 2)
        }
        OutputInputs::Normalized { .. } => {
            input(&mut args, None, &decode);
            ("0:a:0?", 1)
        }
    };
    let card = job.card.as_deref().filter(|_| {
        matches!(job.video, VideoTreatment::Encode { .. })
            && !matches!(job.inputs, OutputInputs::Normalized { .. })
    });
    // The card inputs come before the output seek, which would otherwise
    // apply to them.
    if let Some(card) = card {
        args.extend(card.input_args());
    }
    if from_start || origin_us.is_some() {
        if let Some(seek) = seek {
            args.extend(["-ss".to_string(), seek]);
        }
    }
    let to_args = |args: &mut Vec<String>, items: &[&str]| {
        args.extend(items.iter().map(|item| item.to_string()));
    };
    match &job.video {
        VideoTreatment::NoVideo => to_args(&mut args, &["-vn", "-map", audio_map]),
        VideoTreatment::Copy => to_args(&mut args, &["-map", "0:v:0", "-map", audio_map]),
        VideoTreatment::Encode { .. } => match card {
            Some(card) => {
                let graph = card.filter_graph(0, card_input);
                to_args(&mut args, &["-filter_complex", &graph]);
                to_args(&mut args, &["-map", CARD_VIDEO_LABEL, "-map", audio_map]);
            }
            None => to_args(&mut args, &["-map", "0:v:0", "-map", audio_map]),
        },
    }
    match &job.video {
        VideoTreatment::Copy => to_args(&mut args, &["-c:v", "copy"]),
        VideoTreatment::Encode {
            encoder,
            preset,
            scale,
            ..
        } => {
            to_args(&mut args, &["-c:v", encoder, "-preset", preset]);
            to_args(&mut args, &CONSTANT_FRAME_RATE);
            if encoder == NVENC_ENCODER {
                args.extend(nvenc_quality_args());
            }
            to_args(&mut args, &["-pix_fmt", "yuv420p"]);
            // The card graph sizes the video itself.
            if let (Some(scale), None) = (scale, card) {
                to_args(&mut args, &["-vf", scale]);
            }
        }
        VideoTreatment::NoVideo => {}
    }
    if let OutputInputs::Normalized { .. } = &job.inputs {
        // Already encoded at the decided level.
        to_args(&mut args, &["-c:a", "copy"]);
    } else {
        let encoder = if job.video == VideoTreatment::NoVideo {
            "libmp3lame"
        } else {
            "aac"
        };
        to_args(&mut args, &["-c:a", encoder, "-b:a", AUDIO_BITRATE]);
        // An output seek would make a copied picture wait for a keyframe: the
        // first output trims the sound alone.
        if matches!(job.inputs, OutputInputs::Split { .. }) {
            push_audio_level_from_zero(&mut args, &job.level);
        } else {
            push_audio_level(&mut args, &job.level);
        }
    }
    if job.video == VideoTreatment::NoVideo {
        to_args(&mut args, &["-f", "mp3", "pipe:1"]);
    } else {
        to_args(
            &mut args,
            &[
                "-movflags",
                // A window can only enter a fragment that starts with a keyframe.
                // The header waits for the first fragment, to tell when each
                // track starts: a picture or a sound that starts late stays late.
                // The overlay places such a track itself and relies on the form
                // of these windows: see tests/window_form_ffmpeg.rs.
                "frag_keyframe+empty_moov+delay_moov+default_base_moof",
                "-frag_duration",
                "500000",
                "-f",
                "mp4",
                "pipe:1",
            ],
        );
    }
    args
}

/// Centiseconds as microseconds.
fn cs_to_us(cs: u64) -> i64 {
    i64::try_from(cs.saturating_mul(10_000)).unwrap_or(i64::MAX)
}

/// Finds the first `moof` box in a stream of MP4 bytes, whatever the chunking.
#[derive(Default)]
struct MoofScanner {
    header: Vec<u8>,
    skip: u64,
}

impl MoofScanner {
    /// Feeds the next bytes; `true` once a `moof` box header was seen.
    fn feed(&mut self, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            if self.skip > 0 {
                let step = self.skip.min(data.len() as u64);
                self.skip -= step;
                data = &data[step as usize..];
                continue;
            }
            let wanted = if self.header.len() >= 8 && self.header[..4] == [0, 0, 0, 1] {
                16
            } else {
                8
            };
            let take = (wanted - self.header.len()).min(data.len());
            self.header.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.header.len() < 8 {
                continue;
            }
            if &self.header[4..8] == b"moof" {
                return true;
            }
            let size32 = u32::from_be_bytes([
                self.header[0],
                self.header[1],
                self.header[2],
                self.header[3],
            ]);
            let header_len = if size32 == 1 { 16 } else { 8 };
            if self.header.len() < header_len {
                continue;
            }
            let total = if size32 == 1 {
                let mut large = [0u8; 8];
                large.copy_from_slice(&self.header[8..16]);
                u64::from_be_bytes(large)
            } else {
                u64::from(size32)
            };
            self.header.clear();
            // A box running to the end of the stream, or a broken size, ends the scan.
            self.skip = if total < header_len as u64 {
                u64::MAX
            } else {
                total - header_len as u64
            };
        }
        false
    }
}

type FragmentState = Option<MediaResult<()>>;

/// A running normalized output.
///
/// Dropping it stops ffmpeg, like [`FragmentedOutput::abort`]; the output then
/// ends as failed.
pub struct FragmentedOutput {
    fragment: watch::Receiver<FragmentState>,
    stop: watch::Sender<bool>,
}

fn failure(message: impl Into<String>) -> MediaError {
    MediaError::new(MediaErrorCode::TranscodeFailed, message)
}

enum Outcome {
    Exited { success: bool, tail: String },
    WriteFailed(MediaError),
    Stopped,
}

/// How an output ended; an output without any media in it is a failure.
fn output_end(outcome: Outcome, input: MediaResult<()>, playable: bool) -> MediaResult<()> {
    match outcome {
        Outcome::Exited { success: true, .. } => {
            input?;
            if playable {
                Ok(())
            } else {
                Err(failure("ffmpeg n'a produit aucun fragment"))
            }
        }
        Outcome::Exited { tail, .. } => Err(failure(format!("ffmpeg a échoué : {tail}"))),
        Outcome::WriteFailed(error) => Err(error),
        Outcome::Stopped => Err(failure("sortie normalisée interrompue")),
    }
}

impl FragmentedOutput {
    /// Starts writing `job` into `out`. Needs a tokio runtime.
    pub fn spawn(
        config: &MediaConfig,
        job: FragmentedJob,
        out: GrowingWriter,
    ) -> MediaResult<Self> {
        let program = config.tools.ffmpeg.display().to_string();
        let input = job.inputs.piped().map(|(file, _)| file.clone());
        let input = input.zip(job.inputs.reader());
        let mut command = Command::new(&config.tools.ffmpeg);
        command
            .args(build_fragmented_args(&job))
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| failure(format!("impossible de lancer {program} : {error}")))?;
        let unavailable = |what: &str| failure(format!("{what} de {program} indisponible"));
        let stdin = match &input {
            Some(_) => Some(child.stdin.take().ok_or_else(|| unavailable("entrée"))?),
            None => None,
        };
        let stdout = child.stdout.take().ok_or_else(|| unavailable("sortie"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| unavailable("sortie d'erreur"))?;

        let mp3 = job.video == VideoTreatment::NoVideo;
        let limits = OutputLimits {
            stall: config.download.timeout,
            max_bytes: config.download.max_size_bytes,
        };
        let (fragment_tx, fragment) = watch::channel(None);
        let (stop, mut stopped) = watch::channel(false);
        // ffmpeg opens the card pictures when it starts: they must outlive the
        // job, whatever else holds the card.
        let card = job.card.clone();
        tokio::spawn(async move {
            let _card = card;
            let mut out = out;
            let feeder = match (input, stdin) {
                (Some((input, bytes)), Some(stdin)) => {
                    Some((tokio::spawn(feed(bytes, stdin)), input))
                }
                _ => None,
            };
            let outcome = tokio::select! {
                outcome = run_ffmpeg(child, stdout, stderr, &mut out, mp3, &limits, &fragment_tx) => outcome,
                // A dropped output closes the channel: stop in that case too.
                _ = stopped.wait_for(|stop| *stop) => Outcome::Stopped,
            };
            let input = match feeder {
                Some((feeder, input)) => end_of_input(feeder, &input).await,
                None => Ok(()),
            };
            // A short MP3 ends before the first-bytes threshold.
            let playable = mp3 || fragment_tx.borrow().is_some();
            let end = output_end(outcome, input, playable);
            match &end {
                Ok(()) => out.complete(),
                Err(error) => out.fail(error.clone()),
            }
            fragment_tx.send_if_modified(|state| {
                let unset = state.is_none();
                if unset {
                    *state = Some(end);
                }
                unset
            });
        });
        Ok(Self { fragment, stop })
    }

    /// Resolves once the output holds its first fragment (a `moof` box, or
    /// 64 KiB of MP3), or with the error when it ended before.
    pub async fn first_fragment(&self) -> MediaResult<()> {
        let mut fragment = self.fragment.clone();
        let state = fragment
            .wait_for(Option::is_some)
            .await
            .map_err(|_| failure("sortie normalisée abandonnée"))?;
        state
            .clone()
            .unwrap_or_else(|| Err(failure("état indisponible")))
    }

    /// Stops ffmpeg; the output ends as failed unless already complete.
    pub fn abort(&self) {
        self.stop.send_replace(true);
    }
}

/// Bounds of one output process.
struct OutputLimits {
    /// Longest silence of ffmpeg's stdout, and longest exit after its end.
    ///
    /// The source may legitimately stall as long as a download may last.
    stall: Duration,
    /// Largest output, same limit as the classic ingestion.
    max_bytes: u64,
}

/// Pumps ffmpeg's stdout into `out` until it exits.
async fn run_ffmpeg(
    mut child: Child,
    stdout: ChildStdout,
    stderr: ChildStderr,
    out: &mut GrowingWriter,
    mp3: bool,
    limits: &OutputLimits,
    fragment: &watch::Sender<FragmentState>,
) -> Outcome {
    // ffmpeg blocks on a full stderr pipe: it is drained for its whole life.
    let log = tokio::spawn(read_log_tail(BufReader::new(stderr)));
    let pumped = pump(stdout, out, mp3, limits, fragment).await;
    if let Err(error) = pumped {
        let _killed = child.kill().await;
        let _tail = log.await;
        return Outcome::WriteFailed(error);
    }
    let Ok(status) = tokio::time::timeout(limits.stall, child.wait()).await else {
        let _killed = child.kill().await;
        let _tail = log.await;
        return Outcome::WriteFailed(stalled());
    };
    let tail = log.await.unwrap_or_default();
    Outcome::Exited {
        success: status.is_ok_and(|status| status.success()),
        tail,
    }
}

fn stalled() -> MediaError {
    failure("ffmpeg ne répond plus")
}

async fn pump<R: AsyncRead + Unpin>(
    mut stdout: R,
    out: &mut GrowingWriter,
    mp3: bool,
    limits: &OutputLimits,
    fragment: &watch::Sender<FragmentState>,
) -> MediaResult<()> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut scanner = MoofScanner::default();
    let mut started = false;
    loop {
        let read = tokio::time::timeout(limits.stall, stdout.read(&mut buffer))
            .await
            .map_err(|_| stalled())?
            .map_err(|error| failure(format!("lecture de la sortie ffmpeg : {error}")))?;
        if read == 0 {
            return Ok(());
        }
        let chunk = u64::try_from(read).unwrap_or(u64::MAX);
        if out.received().saturating_add(chunk) > limits.max_bytes {
            return Err(failure("sortie normalisée trop volumineuse"));
        }
        out.append(&buffer[..read]).await?;
        if !started {
            started = if mp3 {
                out.received() >= MP3_FIRST_BYTES
            } else {
                scanner.feed(&buffer[..read])
            };
            if started {
                fragment.send_replace(Some(Ok(())));
            }
        }
    }
}

/// Drains ffmpeg's log to its end and returns its last lines.
///
/// Bytes that are not UTF-8 are replaced, never fatal: the pipe must keep
/// being read or ffmpeg blocks on its own stderr.
async fn read_log_tail<R: tokio::io::AsyncBufRead + Unpin>(mut log: R) -> String {
    let mut tail: VecDeque<String> = VecDeque::new();
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match log.read_until(b'\n', &mut raw).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if tail.len() == LOG_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line.chars().take(300).collect());
    }
    tail.into_iter().collect::<Vec<_>>().join(" | ")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::fragment_cut::{CutSearch, CutState};
    use crate::sync_check;

    fn gain() -> AudioLevel {
        AudioLevel::Gain {
            gain_db: 6.0,
            limit: 0.89,
        }
    }

    fn position(args: &[String], needle: &str) -> usize {
        args.iter()
            .position(|arg| arg == needle)
            .unwrap_or_else(|| panic!("{needle} missing from {args:?}"))
    }

    fn window(args: &[String], pair: &[&str]) -> bool {
        args.windows(pair.len())
            .any(|found| found.iter().zip(pair).all(|(a, b)| a == b))
    }

    fn job(inputs: OutputInputs, start_cs: u64, video: VideoTreatment) -> FragmentedJob {
        FragmentedJob {
            inputs,
            start_cs,
            video,
            level: gain(),
            card: None,
        }
    }

    fn file_job(start_cs: u64) -> FragmentedJob {
        job(
            OutputInputs::Single {
                from: InputFeed::File(PathBuf::from("in.mp4")),
            },
            start_cs,
            VideoTreatment::Copy,
        )
    }

    /// Both files on the clock of the picture: the sound before it is not
    /// played, and the picture is copied from its start, without a seek.
    #[test]
    fn copy_split_args_map_video_and_gained_audio() {
        let args = build_fragmented_args(&job(
            OutputInputs::Split {
                video: InputFeed::File(PathBuf::from("v.mp4")),
                audio: PathBuf::from("a.m4a"),
                origin_us: 1_400_000,
            },
            0,
            VideoTreatment::Copy,
        ));
        let inputs = [
            "-copyts",
            "-itsoffset",
            "-1.400000",
            "-i",
            "v.mp4",
            "-itsoffset",
            "-1.400000",
            "-i",
            "a.m4a",
            "-map",
        ];
        assert!(window(&args, &inputs), "{args:?}");
        assert!(!args.contains(&"-ss".to_string()), "{args:?}");
        assert!(window(
            &args,
            &["-map", "0:v:0", "-map", "1:a:0", "-c:v", "copy"]
        ));
        assert!(window(
            &args,
            &[
                "-af",
                "atrim=start=0,volume=6dB,alimiter=limit=0.89:level=false:latency=true"
            ]
        ));
        assert!(window(&args, &["-c:a", "aac", "-b:a", "192k"]));
        assert!(window(&args, &["-frag_duration", "500000"]));
        assert!(window(&args, &["-f", "mp4", "pipe:1"]));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    }

    #[test]
    fn file_seek_goes_before_the_input() {
        let args = build_fragmented_args(&file_job(1250));
        assert!(window(&args, &["-ss", "12.50", "-i", "in.mp4"]), "{args:?}");
        assert_eq!(args.iter().filter(|arg| *arg == "-ss").count(), 1);
    }

    /// A source in one file keeps its own clock, as before the one of a sound
    /// apart: no common clock, no seek on its dates, its sound not trimmed.
    #[test]
    fn a_source_in_one_file_keeps_its_own_clock() {
        let dir = tempfile::tempdir().unwrap();
        let (_stdin_writer, stdin) =
            crate::growing::growing_file(dir.path().join("stdin.mp4")).unwrap();
        let (_indexed_writer, indexed) =
            crate::growing::growing_file(dir.path().join("indexed.mp4")).unwrap();
        let file = || InputFeed::File(PathBuf::from("in.mp4"));
        let feeds = [
            (0, file()),
            (1250, file()),
            (1250, InputFeed::Stdin(stdin)),
            (1250, InputFeed::Indexed(indexed)),
        ];
        // What the clock of a sound apart adds.
        let clock = [
            "-copyts",
            "-itsoffset",
            "-noaccurate_seek",
            "-seek_timestamp",
        ];
        for (start_cs, from) in feeds {
            let single = OutputInputs::Single { from };
            for video in [VideoTreatment::Copy, sync_check::software_encode()] {
                let args = build_fragmented_args(&job(single.clone(), start_cs, video));
                for added in clock {
                    assert!(!args.contains(&added.to_string()), "{added}: {args:?}");
                }
                assert!(!args.iter().any(|arg| arg.contains("atrim")), "{args:?}");
            }
        }
    }

    #[test]
    fn stdin_seek_goes_after_the_input() {
        let dir = tempfile::tempdir().unwrap();
        let (_writer, growing) =
            crate::growing::growing_file(dir.path().join("spool.mp4")).unwrap();
        let args = build_fragmented_args(&job(
            OutputInputs::Single {
                from: InputFeed::Stdin(growing),
            },
            1250,
            VideoTreatment::Copy,
        ));
        assert!(window(&args, &["-i", "pipe:0"]));
        assert!(
            position(&args, "-ss") > position(&args, "pipe:0"),
            "{args:?}"
        );
        assert_eq!(args.iter().filter(|arg| *arg == "-ss").count(), 1);
    }

    #[test]
    fn a_stdin_video_with_a_file_audio_seeks_after_both_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let (_writer, growing) =
            crate::growing::growing_file(dir.path().join("spool.mp4")).unwrap();
        let args = build_fragmented_args(&job(
            OutputInputs::Split {
                video: InputFeed::Stdin(growing),
                audio: PathBuf::from("a.m4a"),
                origin_us: 0,
            },
            500,
            VideoTreatment::Copy,
        ));
        assert_eq!(args.iter().filter(|arg| *arg == "-ss").count(), 1);
        assert!(
            position(&args, "-ss") > position(&args, "a.m4a"),
            "{args:?}"
        );
        assert!(
            position(&args, "-ss") > position(&args, "pipe:0"),
            "{args:?}"
        );
    }

    const CUT: FragmentCut = FragmentCut {
        header_len: 4,
        offset: 10,
        start_us: 66_667,
    };

    /// Arguments of a window in a growing source, alone then with its audio
    /// apart.
    fn source_args(feed: impl Fn(GrowingFile) -> InputFeed) -> [Vec<String>; 2] {
        let dir = tempfile::tempdir().unwrap();
        let (_writer, file) = crate::growing::growing_file(dir.path().join("spool")).unwrap();
        let alone = OutputInputs::Single {
            from: feed(file.clone()),
        };
        let apart = OutputInputs::Split {
            video: feed(file),
            audio: PathBuf::from("a.m4a"),
            origin_us: CUT.start_us,
        };
        [alone, apart].map(|inputs| build_fragmented_args(&job(inputs, 1250, VideoTreatment::Copy)))
    }

    /// The audio of a source still has to get its volume.
    fn encodes_its_audio(args: &[String]) -> bool {
        window(args, &["-c:a", "aac", "-b:a", "192k", "-af"])
    }

    /// ffmpeg skips inside the pipe as it does in a file, on the dates of both
    /// files when the sound is apart.
    #[test]
    fn an_indexed_source_is_seeked_before_its_input() {
        let [alone, apart] = source_args(InputFeed::Indexed);
        assert!(
            window(&alone, &["-ss", "12.50", "-i", "pipe:0", "-map"]),
            "{alone:?}"
        );
        assert!(!alone.contains(&"-copyts".to_string()), "{alone:?}");
        let sought = |input| {
            [
                "-noaccurate_seek",
                "-seek_timestamp",
                "1",
                "-ss",
                "12.566667",
                "-itsoffset",
                "-0.066667",
                "-i",
                input,
            ]
        };
        let both = [
            &["-copyts"][..],
            &sought("pipe:0"),
            &sought("a.m4a"),
            &["-ss", "12.50", "-map"],
        ]
        .concat();
        assert!(window(&apart, &both), "{apart:?}");
        assert!(encodes_its_audio(&alone) && encodes_its_audio(&apart));
    }

    /// The dates of the source are kept: the audio file is placed on them too.
    #[test]
    fn a_cut_source_keeps_its_dates() {
        let [alone, apart] = source_args(|file| InputFeed::Cut { file, cut: CUT });
        assert!(
            window(
                &alone,
                &[
                    "-copyts",
                    "-itsoffset",
                    "-0.066667",
                    "-i",
                    "pipe:0",
                    "-ss",
                    "12.50",
                    "-map",
                    "0:v:0"
                ]
            ),
            "{alone:?}"
        );
        // The sound is sought on the dates of both files.
        let both = [
            "-copyts",
            "-itsoffset",
            "-0.066667",
            "-i",
            "pipe:0",
            "-noaccurate_seek",
            "-seek_timestamp",
            "1",
            "-ss",
            "12.566667",
            "-itsoffset",
            "-0.066667",
            "-i",
            "a.m4a",
            "-ss",
            "12.50",
            "-map",
        ];
        assert!(window(&apart, &both), "{apart:?}");
        assert!(encodes_its_audio(&alone) && encodes_its_audio(&apart));
    }

    /// Arguments of a window that enters a growing output.
    fn cut_args(start_cs: u64, video: VideoTreatment) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let (_writer, output) = crate::growing::growing_file(dir.path().join("out.mp4")).unwrap();
        let inputs = OutputInputs::Normalized { output, cut: CUT };
        build_fragmented_args(&job(inputs, start_cs, video))
    }

    /// ffmpeg is fed from the middle: the dates of its input are kept, and the
    /// position is counted on them.
    #[test]
    fn a_cut_keeps_the_dates_of_the_output_it_enters() {
        let args = cut_args(1250, VideoTreatment::Copy);
        assert!(
            window(
                &args,
                &[
                    "-copyts",
                    "-itsoffset",
                    "-0.066667",
                    "-i",
                    "pipe:0",
                    "-ss",
                    "12.50"
                ]
            ),
            "{args:?}"
        );
        assert!(window(&args, &["-map", "0:v:0", "-map", "0:a:0?"]));
        assert_eq!(args.iter().filter(|arg| *arg == "-ss").count(), 1);
        assert!(!build_fragmented_args(&file_job(1250)).contains(&"-copyts".to_string()));
    }

    /// The audio of that output already has the decided volume.
    #[test]
    fn a_cut_copies_the_audio() {
        let args = cut_args(1250, VideoTreatment::Copy);
        assert!(window(&args, &["-c:a", "copy"]), "{args:?}");
        for audio in ["-af", "-b:a", "aac"] {
            assert!(!args.iter().any(|arg| arg == audio), "{audio} in {args:?}");
        }
    }

    #[test]
    fn a_cut_is_decoded_by_the_gpu() {
        let video = VideoTreatment::Encode {
            encoder: NVENC_ENCODER.to_string(),
            preset: "p1".to_string(),
            scale: None,
            source_codec: Some("h264".to_string()),
        };
        let args = cut_args(1250, video);
        let decode = nvenc_decode_args(Some("h264"));
        assert!(!decode.is_empty());
        let before: Vec<&str> = decode
            .iter()
            .map(String::as_str)
            .chain(["-itsoffset", "-0.066667", "-i", "pipe:0"])
            .collect();
        assert!(window(&args, &before), "{args:?}");
        assert!(position(&args, "-copyts") < position(&args, &decode[0]));
        assert!(window(&args, &["-c:v", NVENC_ENCODER, "-preset", "p1"]));
    }

    /// Only a fragment that starts with a keyframe can be entered, and only one
    /// that finds its data from itself.
    #[test]
    fn every_keyframe_starts_a_fragment() {
        let args = build_fragmented_args(&file_job(0));
        let flags = &args[position(&args, "-movflags") + 1];
        for needed in ["frag_keyframe", "default_base_moof"] {
            assert!(
                flags.split('+').any(|flag| flag == needed),
                "{needed}: {args:?}"
            );
        }
    }

    /// The header comes before any fragment, but only once the first one is
    /// known: it tells when each track starts, so that a picture or a sound that
    /// starts late stays late. Without it, ffmpeg moves the first sample of each
    /// track to zero.
    #[test]
    fn the_header_waits_to_tell_when_each_track_starts() {
        for job in [file_job(0), file_job(1_234)] {
            let args = build_fragmented_args(&job);
            let flags = &args[position(&args, "-movflags") + 1];
            for needed in ["empty_moov", "delay_moov"] {
                assert!(
                    flags.split('+').any(|flag| flag == needed),
                    "{needed}: {args:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_cut_feeds_the_header_then_the_rest_as_it_grows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut writer, output) =
            crate::growing::growing_file(dir.path().join("out.mp4")).expect("output");
        writer.append(b"HEAD--skip").await.expect("append");
        let source = InputFeed::Cut {
            file: output.clone(),
            cut: CUT,
        };
        let cuts = [
            OutputInputs::Normalized { output, cut: CUT },
            OutputInputs::Split {
                video: source.clone(),
                audio: PathBuf::from("a.m4a"),
                origin_us: CUT.start_us,
            },
            OutputInputs::Single { from: source },
        ];
        let collectors = cuts.map(|inputs| {
            let mut reader = inputs.reader().expect("a piped input");
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes).await.map(|_| bytes)
            })
        });
        writer.append(b"key").await.expect("append");
        writer.append(b"frame").await.expect("append");
        writer.complete();
        for collector in collectors {
            let bytes = tokio::time::timeout(Duration::from_secs(5), collector)
                .await
                .expect("the reader ends")
                .expect("collector")
                .expect("read");
            assert_eq!(bytes, b"HEADkeyframe");
        }
    }

    #[tokio::test]
    async fn a_source_is_piped_whole_and_a_file_is_not() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut writer, source) =
            crate::growing::growing_file(dir.path().join("source.mp4")).expect("source");
        writer.append(b"whole source").await.expect("append");
        writer.complete();
        for from in [InputFeed::Stdin(source.clone()), InputFeed::Indexed(source)] {
            let inputs = OutputInputs::Single { from };
            let mut bytes = Vec::new();
            let mut reader = inputs.reader().expect("a piped input");
            reader.read_to_end(&mut bytes).await.expect("read");
            assert_eq!(bytes, b"whole source");
        }
        assert!(file_input().reader().is_none());
    }

    /// Each file is sought to the window on the dates of both, where the
    /// picture starts plus the position, and only trimmed there by the output
    /// seek, on the clock of the picture.
    #[test]
    fn two_file_inputs_are_both_seeked_before_their_input() {
        let args = build_fragmented_args(&job(
            OutputInputs::Split {
                video: InputFeed::File(PathBuf::from("v.mp4")),
                audio: PathBuf::from("a.m4a"),
                origin_us: 1_400_000,
            },
            500,
            VideoTreatment::Copy,
        ));
        let sought = |file| {
            [
                "-noaccurate_seek",
                "-seek_timestamp",
                "1",
                "-ss",
                "6.400000",
                "-itsoffset",
                "-1.400000",
                "-i",
                file,
            ]
        };
        assert!(window(&args, &sought("v.mp4")), "{args:?}");
        assert!(window(&args, &sought("a.m4a")), "{args:?}");
        assert!(window(&args, &["a.m4a", "-ss", "5.00", "-map"]), "{args:?}");
        assert_eq!(args.iter().filter(|arg| *arg == "-copyts").count(), 1);
    }

    #[test]
    fn audio_only_outputs_mp3() {
        let args = build_fragmented_args(&job(
            OutputInputs::Single {
                from: InputFeed::File(PathBuf::from("in.m4a")),
            },
            0,
            VideoTreatment::NoVideo,
        ));
        assert!(window(&args, &["-f", "mp3", "pipe:1"]));
        assert!(window(&args, &["-c:a", "libmp3lame", "-b:a", "192k"]));
        assert!(args.contains(&"-vn".to_string()));
        assert!(!args.iter().any(|arg| arg == "-movflags"));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    }

    #[test]
    fn keep_level_adds_no_audio_filter() {
        let mut keep = file_job(0);
        keep.level = AudioLevel::Keep;
        let args = build_fragmented_args(&keep);
        assert!(!args.iter().any(|arg| arg == "-af"));
        assert!(window(&args, &["-c:a", "aac"]));
    }

    #[test]
    fn hevc_is_encoded_and_h264_is_copied() {
        let config = MediaConfig::default();
        let mut probed = ProbeInfo {
            duration_sec: Some(10.0),
            width: Some(1280),
            height: Some(720),
            format_name: Some("mov,mp4".into()),
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            pixel_format: Some("yuv420p".into()),
            has_video: true,
            has_audio: true,
            cover: None,
            start_sec: None,
        };
        assert_eq!(
            plan_video_treatment(&probed, &config, false),
            VideoTreatment::Copy
        );
        probed.video_codec = Some("hevc".into());
        assert!(matches!(
            plan_video_treatment(&probed, &config, false),
            VideoTreatment::Encode { ref encoder, .. } if encoder == "libx264"
        ));
        probed.has_video = false;
        assert_eq!(
            plan_video_treatment(&probed, &config, false),
            VideoTreatment::NoVideo
        );
    }

    #[test]
    fn a_vertical_h264_stream_is_copied() {
        let config = MediaConfig::default();
        let probed = probed(1_280, "h264");
        assert_eq!(probed.width, Some(720));
        assert_eq!(
            plan_video_treatment(&probed, &config, false),
            VideoTreatment::Copy
        );
    }

    /// The picture must not shrink when a play jumps into a copied video.
    #[test]
    fn a_copied_window_keeps_the_size_of_the_copied_picture() {
        let config = MediaConfig::default();
        let probed = probed(1_920, "h264");
        let treatment = window_video_treatment(&VideoTreatment::Copy, &probed, &config, true)
            .expect("NVENC window");
        assert_eq!(
            treatment,
            VideoTreatment::Encode {
                encoder: NVENC_ENCODER.to_string(),
                preset: config.video.nvenc_preset,
                scale: Some("scale=trunc(iw/2)*2:trunc(ih/2)*2".to_string()),
                source_codec: Some("h264".to_string()),
            }
        );
    }

    #[test]
    fn a_software_encoded_window_is_reencoded_with_nvenc() {
        let config = MediaConfig::default();
        let probed = probed(1_440, "hevc");
        let first = plan_video_treatment(&probed, &config, false);
        let treatment =
            window_video_treatment(&first, &probed, &config, true).expect("NVENC window");
        assert_eq!(
            treatment,
            VideoTreatment::Encode {
                encoder: NVENC_ENCODER.to_string(),
                preset: config.video.nvenc_preset.clone(),
                scale: Some(format!(
                    "scale=-2:{}:force_original_aspect_ratio=decrease,scale=trunc(iw/2)*2:trunc(ih/2)*2",
                    config.video.max_height
                )),
                source_codec: Some("hevc".to_string()),
            }
        );
    }

    #[test]
    fn a_copied_window_without_nvenc_is_refused() {
        let config = MediaConfig::default();
        let probed = probed(720, "h264");
        let error = window_video_treatment(&VideoTreatment::Copy, &probed, &config, false)
            .expect_err("a window without NVENC must be refused");
        assert!(error.is(MediaErrorCode::UnsupportedSource), "{error:?}");
        assert!(error.message().contains("NVENC"), "{error:?}");
    }

    #[test]
    fn an_audio_window_keeps_no_video() {
        let config = MediaConfig::default();
        let mut probed = probed(720, "h264");
        probed.has_video = false;
        assert_eq!(
            window_video_treatment(&VideoTreatment::NoVideo, &probed, &config, false)
                .expect("audio window"),
            VideoTreatment::NoVideo
        );
    }

    #[test]
    fn an_nvenc_window_keeps_its_treatment() {
        let config = MediaConfig::default();
        let probed = probed(720, "h264");
        let first = VideoTreatment::Encode {
            encoder: NVENC_ENCODER.to_string(),
            preset: "p1".to_string(),
            scale: None,
            source_codec: Some("h264".to_string()),
        };
        assert_eq!(
            window_video_treatment(&first, &probed, &config, false).expect("NVENC window"),
            first
        );
    }

    #[test]
    fn a_window_of_a_cpu_encode_moves_to_nvenc() {
        let config = MediaConfig::default();
        let probed = probed(720, "hevc");
        let first = plan_video_treatment(&probed, &config, false);
        assert!(matches!(
            &first,
            VideoTreatment::Encode { encoder, .. } if encoder == "libx264"
        ));
        assert!(matches!(
            window_video_treatment(&first, &probed, &config, true).expect("NVENC window"),
            VideoTreatment::Encode { encoder, .. } if encoder == NVENC_ENCODER
        ));
        assert!(window_video_treatment(&first, &probed, &config, false).is_err());
    }

    /// The output entered is already H.264 at the right size.
    #[test]
    fn a_cut_only_keeps_the_encoder_of_its_window() {
        let window = VideoTreatment::Encode {
            encoder: NVENC_ENCODER.to_string(),
            preset: "p1".to_string(),
            scale: Some("scale=-2:720".to_string()),
            source_codec: Some("hevc".to_string()),
        };
        assert_eq!(
            cut_video_treatment(window),
            VideoTreatment::Encode {
                encoder: NVENC_ENCODER.to_string(),
                preset: "p1".to_string(),
                scale: None,
                source_codec: Some("h264".to_string()),
            }
        );
        for kept in [VideoTreatment::Copy, VideoTreatment::NoVideo] {
            assert_eq!(cut_video_treatment(kept.clone()), kept);
        }
    }

    fn mp4_box(kind: [u8; 4], payload: usize) -> Vec<u8> {
        let mut bytes = ((payload + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(&kind);
        bytes.extend(std::iter::repeat_n(0xAB, payload));
        bytes
    }

    #[test]
    fn the_scanner_finds_a_moof_across_any_chunking() {
        let mut stream = mp4_box(*b"ftyp", 20);
        stream.extend(mp4_box(*b"moov", 300));
        stream.extend(mp4_box(*b"moof", 40));
        for chunk in [1, 3, 7, 64, 1000] {
            let mut scanner = MoofScanner::default();
            let seen = stream.chunks(chunk).any(|part| scanner.feed(part));
            assert!(seen, "chunk size {chunk}");
        }
    }

    #[test]
    fn the_scanner_ignores_a_moof_lookalike_inside_a_box() {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(b"moof");
        let mut stream = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        stream.extend_from_slice(b"mdat");
        stream.extend(payload);
        let mut scanner = MoofScanner::default();
        assert!(!scanner.feed(&stream));
        assert!(scanner.feed(&mp4_box(*b"moof", 8)));
    }

    #[test]
    fn the_scanner_passes_an_empty_box_and_stops_at_a_broken_size() {
        let moof = mp4_box(*b"moof", 4);
        let empty = [mp4_box(*b"free", 0), moof.clone()].concat();
        assert!(MoofScanner::default().feed(&empty));
        // A size under its own header, and a box open until the end.
        for size in [2u32, 0] {
            let mut broken = size.to_be_bytes().to_vec();
            broken.extend_from_slice(b"mdat");
            broken.extend_from_slice(&moof);
            assert!(!MoofScanner::default().feed(&broken), "size {size}");
        }
    }

    #[test]
    fn the_scanner_reads_a_64_bit_box_size() {
        let mut stream = 1u32.to_be_bytes().to_vec();
        stream.extend_from_slice(b"mdat");
        stream.extend_from_slice(&(16u64 + 10).to_be_bytes());
        stream.extend(std::iter::repeat_n(0u8, 10));
        stream.extend(mp4_box(*b"moof", 4));
        let mut scanner = MoofScanner::default();
        assert!(stream.chunks(5).any(|part| scanner.feed(part)));
    }

    fn limits(stall_ms: u64, max_bytes: u64) -> OutputLimits {
        OutputLimits {
            stall: Duration::from_millis(stall_ms),
            max_bytes,
        }
    }

    /// Pumps `bytes`; tells whether the output started.
    async fn started(bytes: &[u8], mp3: bool) -> bool {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut writer, _file) =
            crate::growing::growing_file(dir.path().join("out")).expect("output spool");
        let (fragment, state) = watch::channel(None);
        pump(bytes, &mut writer, mp3, &limits(5_000, u64::MAX), &fragment)
            .await
            .expect("pumped");
        let started = matches!(*state.borrow(), Some(Ok(())));
        started
    }

    #[tokio::test]
    async fn an_output_starts_with_its_first_64_kib_of_sound_or_its_first_fragment() {
        assert!(!started(&vec![7u8; 65_535], true).await);
        assert!(started(&vec![7u8; 65_536], true).await);
        let header = mp4_box(*b"ftyp", 100_000);
        assert!(!started(&header, false).await);
        let with_fragment = [header, mp4_box(*b"moof", 40)].concat();
        assert!(started(&with_fragment, false).await);
    }

    #[test]
    fn an_output_is_whole_only_if_everything_went_well() {
        let exited = |success| Outcome::Exited {
            success,
            tail: "le journal".to_string(),
        };
        let cut = || Err(failure("source coupée"));
        assert!(output_end(exited(true), Ok(()), true).is_ok());
        for (outcome, input, playable, message) in [
            (exited(true), Ok(()), false, "aucun fragment"),
            (exited(true), cut(), true, "source coupée"),
            (exited(false), Ok(()), true, "le journal"),
            (
                Outcome::WriteFailed(failure("disque plein")),
                Ok(()),
                true,
                "disque plein",
            ),
            (Outcome::Stopped, Ok(()), true, "interrompue"),
        ] {
            let error = output_end(outcome, input, playable).expect_err(message);
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[tokio::test]
    async fn the_log_tail_keeps_the_last_lines_shortened() {
        let mut log: String = (0..12).map(|line| format!("line {line}\n\n")).collect();
        log.push_str(&"x".repeat(400));
        let tail = read_log_tail(log.as_bytes()).await;
        let lines: Vec<&str> = tail.split(" | ").collect();
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[0], "line 5");
        assert_eq!(lines[7], "x".repeat(300));
    }

    async fn pumped(
        stdout: impl AsyncRead + Unpin,
        limits: &OutputLimits,
    ) -> (MediaResult<()>, u64) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut writer, file) =
            crate::growing::growing_file(dir.path().join("out.mp3")).expect("output spool");
        let (fragment, _state) = watch::channel(None);
        let result = pump(stdout, &mut writer, true, limits, &fragment).await;
        (result, file.received())
    }

    #[tokio::test]
    async fn an_output_at_the_size_limit_is_kept() {
        let (result, received) = pumped(&[7u8; 100][..], &limits(5_000, 100)).await;
        result.expect("the limit itself is allowed");
        assert_eq!(received, 100);
    }

    #[tokio::test]
    async fn an_output_over_the_size_limit_fails() {
        let (result, received) = pumped(&[7u8; 101][..], &limits(5_000, 100)).await;
        let error = result.expect_err("over the limit");
        assert!(error.to_string().contains("volumineuse"), "{error}");
        assert_eq!(received, 0);
    }

    #[tokio::test]
    async fn a_silent_ffmpeg_fails_instead_of_blocking() {
        let (_never_written, silent) = tokio::io::duplex(16);
        let bounds = limits(50, 100);
        let (result, _) = tokio::time::timeout(Duration::from_secs(10), pumped(silent, &bounds))
            .await
            .expect("the pump gives up");
        let error = result.expect_err("stalled");
        assert!(error.to_string().contains("répond plus"), "{error}");
    }

    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn a_source_aborted_after_its_end_does_not_complete_the_output() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.mp4");
        make_source(&config, &source, false).await;
        let bytes = std::fs::read(&source).expect("read source");
        let (mut source_writer, source_file) =
            crate::growing::growing_file(dir.path().join("spool.mp4")).expect("source spool");
        let (out_writer, out_file) =
            crate::growing::growing_file(dir.path().join("out.mp4")).expect("output spool");
        let output = FragmentedOutput::spawn(
            &config,
            copy_job(source_file.clone(), AudioLevel::Keep),
            out_writer,
        )
        .expect("spawn");
        let split = bytes.len() * 6 / 10;
        source_writer.append(&bytes[..split]).await.expect("append");
        tokio::time::timeout(Duration::from_secs(30), output.first_fragment())
            .await
            .expect("a fragment before the abort")
            .expect("first fragment");
        // The download ends whole, but the rest is removed before ffmpeg reads
        // it: nothing is awaited between the last publish and the abort.
        source_writer.append(&bytes[split..]).await.expect("append");
        source_writer.complete();
        source_file.abort();
        assert!(source_file.wait_finished().await.is_ok());
        let ended = tokio::time::timeout(Duration::from_secs(30), out_file.wait_finished())
            .await
            .expect("output ends");
        assert!(ended.is_err(), "a truncated output must not complete");
    }

    async fn ffmpeg(config: &MediaConfig, args: &[&str]) -> Vec<u8> {
        let output = tokio::process::Command::new(&config.tools.ffmpeg)
            .args(["-hide_banner", "-nostats", "-loglevel", "error", "-y"])
            .args(args)
            .output()
            .await
            .expect("ffmpeg runs");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// First frame dated `seconds` or later in `path`, decoded from its start:
    /// 64×36, one byte of grey for each pixel.
    async fn frame_at(config: &MediaConfig, path: &std::path::Path, seconds: &str) -> Vec<u8> {
        let path = path.to_str().expect("utf-8 path");
        let args = [
            "-copyts",
            "-i",
            path,
            "-ss",
            seconds,
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-vf",
            "scale=64:36",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "pipe:1",
        ];
        ffmpeg(config, &args).await
    }

    fn difference(left: &[u8], right: &[u8]) -> f64 {
        assert_eq!(left.len(), 64 * 36);
        assert_eq!(left.len(), right.len());
        let total: f64 = left
            .iter()
            .zip(right)
            .map(|(a, b)| (f64::from(*a) - f64::from(*b)).powi(2))
            .sum();
        total / left.len() as f64
    }

    /// Dates of the clicks in the sound of `path`.
    async fn clicks(config: &MediaConfig, path: &std::path::Path) -> Vec<f64> {
        let path = path.to_str().expect("utf-8 path");
        // Silence up to the first sample: its date counts too.
        let dated = "aresample=async=1:first_pts=0";
        let args = [
            "-copyts", "-i", path, "-map", "0:a:0", "-af", dated, "-f", "s16le", "-ac", "1", "-ar",
            "48000", "pipe:1",
        ];
        let sound = ffmpeg(config, &args).await;
        let mut clicks: Vec<f64> = Vec::new();
        for (index, pair) in sound.as_chunks::<2>().0.iter().enumerate() {
            let seconds = index as f64 / 48_000.0;
            if i16::from_le_bytes([pair[0], pair[1]]).unsigned_abs() > 6_000
                && clicks.last().is_none_or(|last| seconds - last > 0.5)
            {
                clicks.push(seconds);
            }
        }
        clicks
    }

    /// Searches 17.43 s from `start_us`, where the file starts.
    fn entry(path: &std::path::Path, received: usize, start_us: i64) -> CutState {
        let mut file = std::fs::File::open(path).expect("open");
        CutSearch::new(1_743, start_us).advance(&mut file, received as u64, false)
    }

    /// A video with a keyframe every 4.5 s and a click at each whole second, 40 s
    /// long. Its picture starts `picture_late` seconds after its sound.
    async fn make_clicks(config: &MediaConfig, path: &std::path::Path, picture_late: f64) {
        let click = "aevalsrc=if(lt(mod(t\\,1)\\,0.02)\\,sin(2*PI*1000*t)\\,0):s=48000:d=40";
        let mut picture = "testsrc2=size=320x180:rate=30:duration=40".to_string();
        let mut args = vec![];
        if picture_late > 0.0 {
            picture = format!(
                "testsrc2=size=320x180:rate=30:duration={},setpts=PTS+{picture_late}/TB",
                40.0 - picture_late
            );
            // Keeps the late start of the picture.
            args.push("-copyts");
        }
        args.extend([
            "-f",
            "lavfi",
            "-i",
            &picture,
            "-f",
            "lavfi",
            "-i",
            click,
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-pix_fmt",
            "yuv420p",
            "-bf",
            "2",
            "-g",
            "135",
            "-keyint_min",
            "135",
            "-sc_threshold",
            "0",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
            path.to_str().expect("utf-8 path"),
        ]);
        ffmpeg(config, &args).await;
    }

    /// Opens the window at 17.43 s of `bytes`, a file that starts at `start_us`,
    /// while a third of them still arrives, and checks its pictures and its
    /// sound against the whole `source`. The window shows the picture of the
    /// file from 17.43 s after its start; its sound is the one of the same
    /// dates, as late against the source as the file starts late.
    async fn check_window(
        config: &MediaConfig,
        bytes: &[u8],
        start_us: i64,
        inputs: impl FnOnce(GrowingFile, CutState) -> OutputInputs,
        source: &std::path::Path,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let received = bytes.len() * 2 / 3;
        let (mut writer, growing) =
            crate::growing::growing_file(dir.path().join("growing.mp4")).expect("growing");
        writer.append(&bytes[..received]).await.expect("append");
        let state = entry(growing.path(), received, start_us);
        let (window_writer, window) =
            crate::growing::growing_file(dir.path().join("window.mp4")).expect("window");
        let job = FragmentedJob {
            inputs: inputs(growing, state),
            start_cs: 1_743,
            video: VideoTreatment::Encode {
                encoder: "libx264".to_string(),
                // Without B-frames, as NVENC is set.
                preset: "ultrafast".to_string(),
                scale: None,
                source_codec: Some("h264".to_string()),
            },
            level: AudioLevel::Keep,
            card: None,
        };
        let output = FragmentedOutput::spawn(config, job, window_writer).expect("spawn");
        tokio::time::timeout(Duration::from_secs(30), output.first_fragment())
            .await
            .expect("a fragment while the file grows")
            .expect("first fragment");
        assert!(!window.is_finished());
        writer.append(&bytes[received..]).await.expect("append");
        writer.complete();
        tokio::time::timeout(Duration::from_secs(60), window.wait_finished())
            .await
            .expect("the window ends")
            .expect("window");

        // The same pictures, at the start and later.
        for (in_window, in_file) in [("0", "17.43"), ("12", "29.43")] {
            let shown = frame_at(config, window.path(), in_window).await;
            let expected = frame_at(config, source, in_file).await;
            let error = difference(&shown, &expected);
            assert!(error < 30.0, "{in_window} s: {error}");
        }
        // The check sees a picture two frames early.
        let early = frame_at(config, source, "17.36").await;
        let expected = frame_at(config, source, "17.43").await;
        assert!(difference(&early, &expected) > 100.0);

        // The same sound, within two blocks of audio (43 ms): the clicks of the
        // seconds 18 to 39 are heard 17.43 s earlier, and as much earlier
        // again as the file starts late.
        let heard = clicks(config, window.path()).await;
        let expected = clicks(config, source).await;
        assert_eq!(expected.len(), 40, "{expected:?}");
        assert_eq!(heard.len(), 22, "{heard:?}");
        let start = start_us as f64 / 1_000_000.0;
        for (heard, expected) in heard.iter().zip(&expected[18..]) {
            let late = heard - (expected - 17.43 - start);
            assert!(late.abs() < 0.045, "{heard} s: {late} s late");
        }
        let limit = Duration::from_secs(30);
        let probed = crate::probe::probe(&config.tools.ffprobe, window.path(), limit)
            .await
            .expect("probe window");
        let duration = probed.duration_sec.expect("duration");
        assert!((duration - 22.57).abs() <= 0.2, "duration {duration}");
    }

    /// A growing output is entered at the keyframe before the position, and the
    /// window starts exactly there, with its sound still in time. The dates of
    /// the output are its positions, even when the picture of its source starts
    /// late.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn a_fragmented_output_is_entered_while_it_grows() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        for picture_late in [0.0, 0.5] {
            let source = dir.path().join(format!("source-{picture_late}.mp4"));
            make_clicks(&config, &source, picture_late).await;
            let whole = dir.path().join(format!("whole-{picture_late}.mp4"));
            let (out_writer, whole) = crate::growing::growing_file(whole).expect("output");
            let first = FragmentedJob {
                inputs: OutputInputs::Single {
                    from: InputFeed::File(source.clone()),
                },
                start_cs: 0,
                video: VideoTreatment::Copy,
                level: AudioLevel::Keep,
                card: None,
            };
            let _first = FragmentedOutput::spawn(&config, first, out_writer).expect("spawn");
            whole.wait_finished().await.expect("first output");
            let bytes = std::fs::read(whole.path()).expect("read output");
            let inputs = |output, state| match state {
                CutState::Found(cut) => OutputInputs::Normalized { output, cut },
                other => panic!("{other:?}"),
            };
            println!("picture {picture_late} s late");
            // The dates of an output are its positions.
            check_window(&config, &bytes, 0, inputs, &source).await;
        }
    }

    /// A browser shows each picture at its date and plays the sound from its
    /// first date on: a picture or a sound that starts late stays late.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn an_output_keeps_its_sound_in_time_with_its_picture() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        for (picture_late, sound_late) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0)] {
            let name = |kind: &str| {
                dir.path()
                    .join(format!("{picture_late}-{sound_late}-{kind}"))
            };
            let source = name("source.mp4");
            sync_check::make_signal_source(&config, &source, picture_late, sound_late).await;
            let lag = sync_check::picture_lag(&config, &source).await;
            assert!(lag.abs() <= 0.005, "the source is in time: {lag} s");
            let treatments = [VideoTreatment::Copy, sync_check::software_encode()];
            for (index, video) in treatments.into_iter().enumerate() {
                let output = name(&format!("output-{index}.mp4"));
                sync_check::write_output(&config, &source, &output, video.clone()).await;
                let lag = sync_check::picture_lag(&config, &output).await;
                let late = format!("picture {picture_late} s and sound {sound_late} s late");
                assert!(
                    lag.abs() <= 0.02,
                    "{late}, {video:?}: the picture comes {lag} s after the sound"
                );
            }
        }
    }

    /// A picture and a sound in two files, as YouTube's, play as their dates
    /// say, whatever each file starts with: the first output, copied or
    /// encoded, a window in the whole file, decoded from the start of a pipe or
    /// entered at a keyframe, and the file finalized from it. Positions count
    /// from the start of the picture: each window shows the flash where the
    /// picture has it.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn a_sound_apart_keeps_its_time_with_the_picture() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        for (picture_late, sound_late) in [(0.0, 0.0), (0.0, 0.08), (0.0, 1.0), (1.0, 0.0)] {
            let late = format!("picture {picture_late} s and sound {sound_late} s late");
            let path = |kind: &str| {
                dir.path()
                    .join(format!("{picture_late}-{sound_late}-{kind}"))
            };
            let source = path("source.mp4");
            sync_check::make_signal_source(&config, &source, picture_late, sound_late).await;
            let source = source.to_str().expect("utf-8 path");
            // Each track in its own file, keeping its dates, as YouTube's.
            let (video, audio, dash) = (path("video.mp4"), path("audio.m4a"), path("dash.mp4"));
            let fragmented = "dash+frag_keyframe+empty_moov+delay_moov+default_base_moof";
            for (streams, movflags, file) in [
                ("0:v", "+faststart", &video),
                ("0:a", "+faststart", &audio),
                ("0:v", fragmented, &dash),
            ] {
                let file = file.to_str().expect("utf-8 path");
                let copy = ["-copyts", "-i", source, "-map", streams, "-c", "copy"];
                ffmpeg(
                    &config,
                    &[&copy[..], &["-movflags", movflags, file]].concat(),
                )
                .await;
            }
            // As the server, positions count from the start of the picture.
            let limit = Duration::from_secs(30);
            let start = crate::probe::probe(&config.tools.ffprobe, &dash, limit)
                .await
                .expect("probe the picture")
                .start_sec
                .expect("start of the picture");
            let start_us = (start * 1_000_000.0).round() as i64;
            // A window on the grid of the pictures, past a keyframe of the
            // picture, before its flash.
            let window_cs = if picture_late > 0.0 { 40 } else { 120 };
            let spooled = |name: &str| {
                let (from, to) = (dash.clone(), path(name));
                async move {
                    let (mut writer, file) = crate::growing::growing_file(to).expect("spool");
                    let bytes = std::fs::read(from).expect("picture");
                    writer.append(&bytes).await.expect("append");
                    writer.complete();
                    file
                }
            };
            let entered = spooled("entered.mp4").await;
            let mut reader = std::fs::File::open(entered.path()).expect("spool");
            let received = entered.received();
            let cut = match CutSearch::new(window_cs, start_us).advance(&mut reader, received, true)
            {
                CutState::Found(cut) => cut,
                other => panic!("{late}: the picture cannot be entered: {other:?}"),
            };
            let apart = |video| OutputInputs::Split {
                video,
                audio: audio.clone(),
                origin_us: start_us,
            };
            let file = || InputFeed::File(video.clone());
            let encode = sync_check::software_encode;
            let first = path("first.mp4");
            let jobs = [
                (
                    "first output, copied",
                    first.clone(),
                    apart(file()),
                    0,
                    VideoTreatment::Copy,
                ),
                (
                    "first output, encoded",
                    path("encoded.mp4"),
                    apart(file()),
                    0,
                    encode(),
                ),
                (
                    "window in the whole file",
                    path("file.mp4"),
                    apart(file()),
                    window_cs,
                    encode(),
                ),
                (
                    "window decoded from the start of a pipe",
                    path("pipe.mp4"),
                    apart(InputFeed::Stdin(spooled("piped.mp4").await)),
                    window_cs,
                    encode(),
                ),
                (
                    "window entered at a keyframe",
                    path("cut.mp4"),
                    apart(InputFeed::Cut { file: entered, cut }),
                    window_cs,
                    encode(),
                ),
            ];
            for (case, output, inputs, start_cs, video) in jobs {
                let (writer, written) =
                    crate::growing::growing_file(output.clone()).expect("output");
                let job = FragmentedJob {
                    inputs,
                    start_cs,
                    video,
                    level: AudioLevel::Keep,
                    card: None,
                };
                let _running = FragmentedOutput::spawn(&config, job, writer).expect("spawn");
                tokio::time::timeout(Duration::from_secs(60), written.wait_finished())
                    .await
                    .expect("the output ends")
                    .expect("output");
                let at = start + start_cs as f64 / 100.0;
                check_apart(&config, &output, at, &format!("{late}, {case}")).await;
            }
            // The sound of the source again, at the exact level.
            let finalized = path("finalized.mp4");
            let apart = Some(audio.as_path());
            crate::finalize::finalize_estimated(&config, &first, &video, apart, true, &finalized)
                .await
                .expect("estimated finalization");
            check_apart(&config, &finalized, start, &format!("{late}, finalized")).await;
        }
    }

    /// Checks that `path`, which starts at `at` seconds of its source, shows
    /// the flash of the source where it has it, plays the beep with it, and
    /// nothing of the sound before its start but the priming of the encoder:
    /// its earliest packet, as the file dates it, whatever start ffprobe gives
    /// the stream.
    async fn check_apart(config: &MediaConfig, path: &std::path::Path, at: f64, name: &str) {
        let lag = sync_check::picture_lag(config, path).await;
        let flash = sync_check::flash_date(config, path).await;
        let sound = sync_check::first_sound_packet(config, path).await;
        println!(
            "{name}: flash at {flash:.4} s, sound from {sound:.4} s, \
             the picture {lag:+.4} s after the sound"
        );
        assert!(
            sound >= -0.03,
            "{name}: the sound starts at {sound} s, before the window"
        );
        assert!(
            lag.abs() <= 0.02,
            "{name}: the picture comes {lag} s after the sound"
        );
        // Half a picture, for its rounding.
        let expected = sync_check::SIGNAL_SEC - at;
        assert!(
            (flash - expected).abs() <= 0.02,
            "{name}: the flash at {flash} s, not at {expected} s"
        );
    }

    /// The same inside a source, plain or fragmented as YouTube's, with its
    /// audio or apart from it.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn a_growing_source_is_entered_at_its_position() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let both = dir.path().join("both.mp4");
        make_clicks(&config, &both, 0.0).await;
        let path = |name: &str| dir.path().join(name);
        let copy = |streams: &'static str, movflags: &'static str, name: &'static str| {
            let (config, from, to) = (&config, both.clone(), path(name));
            async move {
                let from = from.to_str().expect("utf-8 path");
                let args = [
                    "-i",
                    from,
                    "-map",
                    streams,
                    "-c",
                    "copy",
                    "-movflags",
                    movflags,
                    to.to_str().expect("utf-8 path"),
                ];
                ffmpeg(config, &args).await;
            }
        };
        // ffmpeg's own DASH muxer keeps the edit lists of the tracks. Without
        // them, the picture of dash.mp4 starts two frames late, and so does the
        // file: next to its sound apart, it plays two frames late, as its dates
        // say.
        let fragmented = "dash+frag_keyframe+empty_moov+default_base_moof+global_sidx";
        let edited = "dash+frag_keyframe+empty_moov+delay_moov+default_base_moof+global_sidx";
        copy("0:a", "+faststart", "audio.m4a").await;
        copy("0:v", "+faststart", "plain.mp4").await;
        copy("0:v", fragmented, "dash.mp4").await;
        copy("0", edited, "both-dash.mp4").await;
        for (name, apart) in [
            ("both.mp4", false),
            ("plain.mp4", true),
            ("both-dash.mp4", false),
            ("dash.mp4", true),
        ] {
            // As the server, the position counts from the start of the file.
            let limit = Duration::from_secs(30);
            let probed = crate::probe::probe(&config.tools.ffprobe, &path(name), limit)
                .await
                .expect("probe source");
            let start = probed.start_sec.expect("start of the file");
            let late = name == "dash.mp4";
            assert_eq!(start > 0.05, late, "{name} starts at {start} s");
            let start_us = (start * 1_000_000.0).round() as i64;
            let audio = path("audio.m4a");
            let bytes = std::fs::read(path(name)).expect("source");
            let inputs = |file, state| {
                let feed = match state {
                    CutState::Found(cut) if name.contains("dash") => InputFeed::Cut { file, cut },
                    CutState::Indexed if !name.contains("dash") => InputFeed::Indexed(file),
                    other => panic!("{name}: {other:?}"),
                };
                if apart {
                    OutputInputs::Split {
                        video: feed,
                        audio,
                        origin_us: start_us,
                    }
                } else {
                    OutputInputs::Single { from: feed }
                }
            };
            println!("{name}");
            check_window(&config, &bytes, start_us, inputs, &both).await;
        }
    }

    async fn make_source(config: &MediaConfig, path: &std::path::Path, with_audio: bool) {
        let mut args = vec![
            "-hide_banner",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25:duration=20",
        ];
        if with_audio {
            args.extend([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=20:sample_rate=48000",
                "-c:a",
                "aac",
            ]);
        }
        args.extend([
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            // One keyframe in the whole clip: only `-frag_duration` can cut
            // the output before the end.
            "-g",
            "500",
            "-keyint_min",
            "500",
            "-sc_threshold",
            "0",
            "-movflags",
            "+faststart",
            path.to_str().expect("utf-8 path"),
        ]);
        let output = tokio::process::Command::new(&config.tools.ffmpeg)
            .args(args)
            .output()
            .await
            .expect("ffmpeg runs");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn copy_job(source: GrowingFile, level: AudioLevel) -> FragmentedJob {
        FragmentedJob {
            inputs: OutputInputs::Single {
                from: InputFeed::Stdin(source),
            },
            start_cs: 0,
            video: VideoTreatment::Copy,
            level,
            card: None,
        }
    }

    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn writes_a_playable_fragment_before_the_end() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.mp4");
        make_source(&config, &source, true).await;
        let bytes = std::fs::read(&source).expect("read source");
        let (mut source_writer, source_file) =
            crate::growing::growing_file(dir.path().join("spool.mp4")).expect("source spool");
        let (out_writer, out_file) =
            crate::growing::growing_file(dir.path().join("out.mp4")).expect("output spool");
        let level = AudioLevel::Gain {
            gain_db: 6.0,
            limit: 0.89,
        };
        let output =
            FragmentedOutput::spawn(&config, copy_job(source_file.clone(), level), out_writer)
                .expect("spawn");

        // The first part of the source arrives; the rest is held back.
        let split = bytes.len() * 6 / 10;
        for chunk in bytes[..split].chunks(32 * 1024) {
            source_writer.append(chunk).await.expect("append");
        }
        tokio::time::timeout(Duration::from_secs(30), output.first_fragment())
            .await
            .expect("a fragment before the end of the source")
            .expect("first fragment");
        assert!(
            !source_file.is_finished(),
            "the source was complete before the first fragment"
        );
        assert!(!out_file.is_finished());

        for chunk in bytes[split..].chunks(32 * 1024) {
            source_writer.append(chunk).await.expect("append");
        }
        source_writer.complete();
        tokio::time::timeout(Duration::from_secs(60), out_file.wait_finished())
            .await
            .expect("output ends")
            .expect("output complete");

        let probed = crate::probe::probe(
            &config.tools.ffprobe,
            out_file.path(),
            Duration::from_secs(30),
        )
        .await
        .expect("probe output");
        assert_eq!(probed.video_codec.as_deref(), Some("h264"));
        assert_eq!(probed.audio_codec.as_deref(), Some("aac"));
        let duration = probed.duration_sec.expect("duration");
        assert!((duration - 20.0).abs() <= 0.2, "duration {duration}");
    }

    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn an_aborted_source_ends_the_output_as_failed() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.mp4");
        make_source(&config, &source, false).await;
        let bytes = std::fs::read(&source).expect("read source");
        let (mut source_writer, source_file) =
            crate::growing::growing_file(dir.path().join("spool.mp4")).expect("source spool");
        let (out_writer, out_file) =
            crate::growing::growing_file(dir.path().join("out.mp4")).expect("output spool");
        let output = FragmentedOutput::spawn(
            &config,
            copy_job(source_file.clone(), AudioLevel::Keep),
            out_writer,
        )
        .expect("spawn");
        let split = bytes.len() * 6 / 10;
        source_writer.append(&bytes[..split]).await.expect("append");
        tokio::time::timeout(Duration::from_secs(30), output.first_fragment())
            .await
            .expect("a fragment before the abort")
            .expect("first fragment");
        source_file.abort();
        let ended = tokio::time::timeout(Duration::from_secs(30), out_file.wait_finished())
            .await
            .expect("output ends");
        assert!(ended.is_err(), "an aborted source must not complete");
    }

    /// A sound shorter than the first-bytes threshold only starts at its end.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn a_short_sound_is_whole_and_playable() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.wav");
        let made = tokio::process::Command::new(&config.tools.ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i", "sine=duration=1"])
            .arg(&source)
            .status()
            .await
            .expect("ffmpeg runs");
        assert!(made.success());
        let (out_writer, out_file) =
            crate::growing::growing_file(dir.path().join("out.mp3")).expect("output spool");
        let from = InputFeed::File(source);
        let sound = job(OutputInputs::Single { from }, 0, VideoTreatment::NoVideo);
        let output = FragmentedOutput::spawn(&config, sound, out_writer).expect("spawn");
        tokio::time::timeout(Duration::from_secs(30), output.first_fragment())
            .await
            .expect("first_fragment resolves")
            .expect("playable");
        let size = out_file.wait_finished().await.expect("whole output");
        assert!((1..65_536).contains(&size), "{size} bytes");
    }

    /// Aborting or dropping an output stops its ffmpeg, which would otherwise
    /// wait for a source that never ends.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn a_stopped_output_ends_as_failed() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        for dropped in [false, true] {
            let (_source_writer, source_file) =
                crate::growing::growing_file(dir.path().join(format!("in-{dropped}")))
                    .expect("source spool");
            let (out_writer, out_file) =
                crate::growing::growing_file(dir.path().join(format!("out-{dropped}")))
                    .expect("output spool");
            let output = FragmentedOutput::spawn(
                &config,
                copy_job(source_file, AudioLevel::Keep),
                out_writer,
            )
            .expect("spawn");
            let running = if dropped {
                drop(output);
                None
            } else {
                output.abort();
                Some(output)
            };
            let ended = tokio::time::timeout(Duration::from_secs(30), out_file.wait_finished())
                .await
                .expect("output ends");
            assert!(ended.is_err(), "dropped: {dropped}");
            drop(running);
        }
    }

    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn first_fragment_reports_an_ffmpeg_that_fails_early() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let (out_writer, out_file) =
            crate::growing::growing_file(dir.path().join("out.mp4")).expect("output spool");
        let output = FragmentedOutput::spawn(
            &config,
            job(
                OutputInputs::Single {
                    from: InputFeed::File(dir.path().join("missing.mp4")),
                },
                0,
                VideoTreatment::Copy,
            ),
            out_writer,
        )
        .expect("spawn");
        let result = tokio::time::timeout(Duration::from_secs(30), output.first_fragment())
            .await
            .expect("first_fragment resolves");
        let error = result.expect_err("no fragment");
        assert!(error.to_string().contains("ffmpeg"), "{error}");
        assert!(out_file.wait_finished().await.is_err());
    }

    fn probed(height: u32, codec: &str) -> ProbeInfo {
        ProbeInfo {
            duration_sec: Some(10.0),
            width: Some(height * 9 / 16),
            height: Some(height),
            format_name: Some("mov,mp4".into()),
            video_codec: Some(codec.into()),
            audio_codec: Some("aac".into()),
            pixel_format: Some("yuv420p".into()),
            has_video: true,
            has_audio: true,
            cover: None,
            start_sec: None,
        }
    }

    fn encode_args(probed: &ProbeInfo, nvenc: bool, inputs: OutputInputs) -> Vec<String> {
        let config = MediaConfig::default();
        let video = plan_video_treatment(probed, &config, nvenc);
        assert!(matches!(video, VideoTreatment::Encode { .. }), "{video:?}");
        build_fragmented_args(&job(inputs, 0, video))
    }

    fn file_input() -> OutputInputs {
        OutputInputs::Single {
            from: InputFeed::File(PathBuf::from("in.mp4")),
        }
    }

    #[test]
    fn a_source_above_the_limit_is_scaled_to_the_maximum_height() {
        let max = MediaConfig::default().video.max_height;
        let args = encode_args(&probed(max + 360, "hevc"), false, file_input());
        let filter = &args[position(&args, "-vf") + 1];
        assert!(filter.starts_with(&format!("scale=-2:{max}")), "{filter}");
    }

    #[test]
    fn a_source_within_the_limit_keeps_the_even_dimension_scale() {
        let args = encode_args(&probed(720, "hevc"), false, file_input());
        assert!(
            window(&args, &["-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2"]),
            "{args:?}"
        );
        assert!(window(&args, &["-pix_fmt", "yuv420p"]));
    }

    #[test]
    fn nvenc_decodes_on_the_gpu_for_the_video_input_only() {
        let args = encode_args(
            &probed(720, "hevc"),
            true,
            OutputInputs::Split {
                video: InputFeed::File(PathBuf::from("v.mp4")),
                audio: PathBuf::from("a.m4a"),
                origin_us: 0,
            },
        );
        assert!(window(&args, &["-c:v", "h264_nvenc"]), "{args:?}");
        let hwaccel = position(&args, "-hwaccel");
        assert!(hwaccel < position(&args, "v.mp4"), "{args:?}");
        assert!(position(&args, "v.mp4") < position(&args, "a.m4a"));
        assert_eq!(args.iter().filter(|arg| *arg == "-hwaccel").count(), 1);
        let video = ["-hwaccel", "cuda", "-itsoffset", "0.000000", "-i", "v.mp4"];
        assert!(window(&args, &video), "{args:?}");
    }

    #[test]
    fn software_encoding_adds_no_gpu_decoder() {
        let args = encode_args(&probed(720, "hevc"), false, file_input());
        assert!(!args.iter().any(|arg| arg == "-hwaccel"));
    }

    /// An encoded picture keeps a constant frame rate: a picture that starts
    /// after the window is repeated from its start, as the overlay expects
    /// (tests/window_form_ffmpeg.rs). A copy or a sound alone asks for nothing.
    #[test]
    fn an_encoded_picture_asks_for_a_constant_frame_rate() {
        for nvenc in [false, true] {
            let args = encode_args(&probed(720, "hevc"), nvenc, file_input());
            assert!(
                window(&args, &["-fps_mode", "cfr"]),
                "nvenc {nvenc}: {args:?}"
            );
        }
        for treatment in [VideoTreatment::Copy, VideoTreatment::NoVideo] {
            let args = build_fragmented_args(&job(file_input(), 0, treatment.clone()));
            assert!(
                !args.iter().any(|arg| arg == "-fps_mode"),
                "{treatment:?}: {args:?}"
            );
        }
    }

    #[test]
    fn only_nvenc_takes_the_nvenc_quality_options() {
        let quality = nvenc_quality_args();
        let quality: Vec<&str> = quality.iter().map(AsRef::as_ref).collect();
        assert!(!quality.is_empty());
        let nvenc = encode_args(&probed(720, "hevc"), true, file_input());
        assert!(window(&nvenc, &quality), "{nvenc:?}");
        let cpu = encode_args(&probed(720, "hevc"), false, file_input());
        assert!(!window(&cpu, &quality), "{cpu:?}");
    }

    /// A card of 400 × 600 whose parent slot shows the video at (40, 100),
    /// 320 × 240; written under `dir`.
    fn card(dir: &std::path::Path) -> Arc<CardOverlay> {
        let mut pixmap = tiny_skia::Pixmap::new(400, 600).expect("pixmap");
        pixmap.fill(tiny_skia::Color::from_rgba8(0, 0, 255, 255));
        let rendered = crate::tweet_card::RenderedCard {
            png: pixmap.encode_png().expect("png"),
            video_slots: vec![crate::tweet_card::CardVideoSlot {
                x: 40,
                y: 100,
                width: 320,
                height: 240,
                radius: 0,
                target: crate::tweet_card::CardVideoTarget::Parent,
            }],
        };
        Arc::new(
            CardOverlay::write(
                &rendered,
                crate::tweet_card::CardVideoTarget::Parent,
                1080,
                dir,
            )
            .expect("card"),
        )
    }

    fn nvenc_encode() -> VideoTreatment {
        VideoTreatment::Encode {
            encoder: NVENC_ENCODER.to_string(),
            preset: "p4".to_string(),
            scale: Some("scale=trunc(iw/2)*2:trunc(ih/2)*2".to_string()),
            source_codec: Some("h264".to_string()),
        }
    }

    /// The card is laid over the source: its two pictures are inputs, the
    /// graph replaces the height cap, and the composed video is mapped.
    #[test]
    fn a_card_is_laid_over_an_encoded_source() {
        let dir = tempfile::tempdir().unwrap();
        let (_writer, growing) =
            crate::growing::growing_file(dir.path().join("spool.mp4")).unwrap();
        let card = card(dir.path());
        let mut job = job(
            OutputInputs::Single {
                from: InputFeed::Stdin(growing),
            },
            1250,
            nvenc_encode(),
        );
        job.card = Some(Arc::clone(&card));

        let args = build_fragmented_args(&job);

        let inputs = card.input_args();
        let pair: Vec<&str> = inputs.iter().map(String::as_str).collect();
        assert!(window(&args, &pair), "{args:?}");
        // The pictures follow the source, and the output seek follows them:
        // placed before them, it would seek inside the card picture.
        assert!(position(&args, &inputs[1]) > position(&args, "pipe:0"));
        assert!(
            position(&args, "-ss") > position(&args, &inputs[3]),
            "{args:?}"
        );
        // Only the source is decoded on the GPU.
        assert_eq!(args.iter().filter(|arg| *arg == "-hwaccel").count(), 1);
        assert!(position(&args, "-hwaccel") < position(&args, "pipe:0"));
        let graph = &args[position(&args, "-filter_complex") + 1];
        assert_eq!(*graph, card.filter_graph(0, 1));
        assert!(window(&args, &["-map", CARD_VIDEO_LABEL, "-map", "0:a:0?"]));
        assert!(!args.iter().any(|arg| arg == "-vf"), "{args:?}");
        assert!(!args.iter().any(|arg| arg == "0:v:0"), "{args:?}");
    }

    /// A split source has its audio as input 1: the card pictures come next.
    #[test]
    fn a_card_over_a_split_source_follows_its_audio() {
        let dir = tempfile::tempdir().unwrap();
        let card = card(dir.path());
        let mut job = job(
            OutputInputs::Split {
                video: InputFeed::File(PathBuf::from("v.mp4")),
                audio: PathBuf::from("a.m4a"),
                origin_us: 0,
            },
            0,
            nvenc_encode(),
        );
        job.card = Some(Arc::clone(&card));

        let args = build_fragmented_args(&job);

        assert!(position(&args, &card.input_args()[1]) > position(&args, "a.m4a"));
        let graph = &args[position(&args, "-filter_complex") + 1];
        assert_eq!(*graph, card.filter_graph(0, 2));
        assert!(window(&args, &["-map", CARD_VIDEO_LABEL, "-map", "1:a:0"]));
    }

    /// A normalized output already shows the card, and a copied video cannot
    /// be drawn on: neither takes it.
    #[test]
    fn a_card_is_left_out_of_a_normalized_or_copied_video() {
        let dir = tempfile::tempdir().unwrap();
        let card = card(dir.path());
        let (_writer, output) = crate::growing::growing_file(dir.path().join("out.mp4")).unwrap();
        let cut = FragmentCut {
            header_len: 100,
            offset: 200,
            start_us: 0,
        };
        let mut normalized = job(
            OutputInputs::Normalized { output, cut },
            1250,
            cut_video_treatment(nvenc_encode()),
        );
        normalized.card = Some(Arc::clone(&card));
        let mut copied = file_job(0);
        copied.card = Some(Arc::clone(&card));

        for job in [normalized, copied] {
            let args = build_fragmented_args(&job);
            assert!(!args.iter().any(|arg| arg == "-filter_complex"), "{args:?}");
            let inputs = card.input_args();
            let pair: Vec<&str> = inputs.iter().map(String::as_str).collect();
            assert!(!window(&args, &pair), "{args:?}");
            assert!(window(&args, &["-map", "0:v:0"]), "{args:?}");
        }
    }

    /// A card is always encoded, without the height cap; a source without
    /// video cannot be shown in one.
    #[test]
    fn a_card_source_is_always_encoded() {
        let config = MediaConfig::default();
        let mut normalized = probed(720, "h264");
        assert!(video_stream_is_normalized(&normalized, &config.video));
        assert_eq!(
            plan_video_treatment(&normalized, &config, true),
            VideoTreatment::Copy
        );
        let treatment = card_video_treatment(&normalized, &config, true).unwrap();
        assert_eq!(
            treatment,
            VideoTreatment::Encode {
                encoder: NVENC_ENCODER.to_string(),
                preset: resolve_video_encoder(&config.video, true).1,
                scale: None,
                source_codec: Some("h264".to_string()),
            }
        );
        let cpu = card_video_treatment(&normalized, &config, false).unwrap();
        assert!(
            matches!(&cpu, VideoTreatment::Encode { encoder, .. } if encoder != NVENC_ENCODER),
            "{cpu:?}"
        );
        normalized.has_video = false;
        let error = card_video_treatment(&normalized, &config, true).expect_err("no video");
        assert!(error.is(MediaErrorCode::UnsupportedSource));
    }

    /// The composed video has the size of the card, shows the source in its
    /// slot and the card around it, and keeps the length of the source.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn a_card_is_drawn_around_the_growing_source() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.mp4");
        // A red source, so the slot is told from the blue card.
        ffmpeg(
            &config,
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=red:size=640x480:rate=25:duration=4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
                "-movflags",
                "+faststart",
                source.to_str().expect("utf-8 path"),
            ],
        )
        .await;
        let bytes = std::fs::read(&source).expect("read source");
        let (mut source_writer, source_file) =
            crate::growing::growing_file(dir.path().join("spool.mp4")).expect("source spool");
        let (out_writer, out_file) =
            crate::growing::growing_file(dir.path().join("out.mp4")).expect("output spool");
        let mut job = job(
            OutputInputs::Single {
                from: InputFeed::Stdin(source_file),
            },
            0,
            VideoTreatment::Encode {
                encoder: "libx264".to_string(),
                preset: "ultrafast".to_string(),
                scale: None,
                source_codec: Some("h264".to_string()),
            },
        );
        job.level = AudioLevel::Keep;
        job.card = Some(card(dir.path()));
        let output = FragmentedOutput::spawn(&config, job, out_writer).expect("spawn");
        let half = bytes.len() / 2;
        source_writer.append(&bytes[..half]).await.expect("append");
        source_writer.append(&bytes[half..]).await.expect("append");
        source_writer.complete();
        tokio::time::timeout(Duration::from_secs(30), output.first_fragment())
            .await
            .expect("a fragment")
            .expect("first fragment");
        tokio::time::timeout(Duration::from_secs(60), out_file.wait_finished())
            .await
            .expect("the output ends")
            .expect("output");

        let limit = Duration::from_secs(30);
        let probed = crate::probe::probe(&config.tools.ffprobe, out_file.path(), limit)
            .await
            .expect("probe output");
        assert_eq!((probed.width, probed.height), (Some(400), Some(600)));
        assert!(probed.has_audio, "the sound of the source is kept");
        let duration = probed.duration_sec.expect("duration");
        assert!((duration - 4.0).abs() <= 0.2, "duration {duration}");

        // One RGB pixel of the frame at 2 s, at (x, y) of the 400 × 600 card.
        let path = out_file.path().to_str().expect("utf-8 path").to_string();
        let frame = ffmpeg(
            &config,
            &[
                "-i",
                &path,
                "-ss",
                "2",
                "-frames:v",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "pipe:1",
            ],
        )
        .await;
        assert_eq!(frame.len(), 400 * 600 * 3);
        let pixel = |x: usize, y: usize| {
            let at = (y * 400 + x) * 3;
            (frame[at], frame[at + 1], frame[at + 2])
        };
        let red = |(r, g, b): (u8, u8, u8)| r > 180 && g < 80 && b < 80;
        let blue = |(r, g, b): (u8, u8, u8)| b > 180 && r < 80 && g < 80;
        // Inside the slot (40..360, 100..340): the source.
        for (x, y) in [(200, 220), (45, 105), (355, 335)] {
            assert!(red(pixel(x, y)), "slot ({x}, {y}): {:?}", pixel(x, y));
        }
        // Around it: the card.
        for (x, y) in [(10, 10), (200, 50), (200, 400), (20, 220), (380, 220)] {
            assert!(blue(pixel(x, y)), "card ({x}, {y}): {:?}", pixel(x, y));
        }
    }
}
