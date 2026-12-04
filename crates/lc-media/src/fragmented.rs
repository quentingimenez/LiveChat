//! Normalized output written while the source still arrives.
//!
//! One ffmpeg process reads the source (stdin while it is still downloading, a
//! file once it is complete), applies the decided gain and writes a fragmented
//! MP4 (an MP3 for audio-only sources) to its stdout. That stream is pumped
//! into a [`GrowingWriter`], so playback can start at the first fragment.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::watch;

use crate::config::MediaConfig;
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::growing::{GrowingFile, GrowingWriter};
use crate::loudness_live::{end_of_input, feed};
use crate::probe::ProbeInfo;
use crate::transcode::{
    nvenc_decode_args, nvenc_quality_args, push_audio_level, resolve_video_encoder, scale_filter,
    video_stream_is_normalized, AudioLevel, AUDIO_BITRATE, NVENC_ENCODER,
};

/// MP3 bytes after which the output is considered started.
const MP3_FIRST_BYTES: u64 = 64 * 1024;
/// Lines of ffmpeg's log kept for the error message.
const LOG_TAIL_LINES: usize = 8;

/// Where an input of the output process comes from.
#[derive(Clone)]
pub enum InputFeed {
    /// A source still being written, piped into ffmpeg's stdin.
    Stdin(GrowingFile),
    /// A complete file on disk.
    File(PathBuf),
}

/// The inputs of one output process (at most one of them is a `Stdin`).
#[derive(Clone)]
pub enum OutputInputs {
    /// One source carrying the video and the audio.
    Single {
        /// The source.
        from: InputFeed,
    },
    /// Separate video and audio sources (the video is input 0, the audio 1).
    Split {
        /// The video source.
        video: InputFeed,
        /// The audio track, always complete.
        audio: PathBuf,
    },
}

impl OutputInputs {
    fn stdin(&self) -> Option<&GrowingFile> {
        match self {
            Self::Single {
                from: InputFeed::Stdin(file),
            }
            | Self::Split {
                video: InputFeed::Stdin(file),
                ..
            } => Some(file),
            _ => None,
        }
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

/// ffmpeg arguments writing the normalized output to stdout.
///
/// `-ss` goes before a file input (fast seek). A piped input cannot be seeked,
/// so with one the seek is an output option, after every input: it then also
/// keeps a file audio aligned with the piped video.
pub fn build_fragmented_args(job: &FragmentedJob) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostats", "-loglevel", "error"]
        .map(String::from)
        .to_vec();
    let seek = (job.start_cs > 0).then(|| format!("{:.2}", job.start_cs as f64 / 100.0));
    let seek_before_inputs = job.inputs.stdin().is_none();
    // With NVENC the GPU decodes too: those options belong to the video input only.
    let decode = match &job.video {
        VideoTreatment::Encode {
            encoder,
            source_codec,
            ..
        } if encoder == NVENC_ENCODER => nvenc_decode_args(source_codec.as_deref()),
        _ => Vec::new(),
    };
    let input = |args: &mut Vec<String>,
                 feed: Option<&InputFeed>,
                 path: Option<&PathBuf>,
                 decode: &[String]| {
        args.extend_from_slice(decode);
        if seek_before_inputs {
            if let Some(seek) = &seek {
                args.extend(["-ss".to_string(), seek.clone()]);
            }
        }
        args.push("-i".to_string());
        args.push(match (feed, path) {
            (Some(InputFeed::File(path)), _) | (_, Some(path)) => path.display().to_string(),
            _ => "pipe:0".to_string(),
        });
    };
    let audio_map = match &job.inputs {
        OutputInputs::Single { from } => {
            input(&mut args, Some(from), None, &decode);
            "0:a:0?"
        }
        OutputInputs::Split { video, audio } => {
            input(&mut args, Some(video), None, &decode);
            input(&mut args, None, Some(audio), &[]);
            "1:a:0"
        }
    };
    if !seek_before_inputs {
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
        VideoTreatment::Encode { .. } => {
            to_args(&mut args, &["-map", "0:v:0", "-map", audio_map]);
        }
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
            if encoder == NVENC_ENCODER {
                args.extend(nvenc_quality_args());
            }
            to_args(&mut args, &["-pix_fmt", "yuv420p"]);
            if let Some(scale) = scale {
                to_args(&mut args, &["-vf", scale]);
            }
        }
        VideoTreatment::NoVideo => {}
    }
    if job.video == VideoTreatment::NoVideo {
        to_args(&mut args, &["-c:a", "libmp3lame"]);
    } else {
        to_args(&mut args, &["-c:a", "aac"]);
    }
    args.extend(["-b:a".to_string(), AUDIO_BITRATE.to_string()]);
    push_audio_level(&mut args, &job.level);
    if job.video == VideoTreatment::NoVideo {
        to_args(&mut args, &["-f", "mp3", "pipe:1"]);
    } else {
        to_args(
            &mut args,
            &[
                "-movflags",
                "empty_moov+default_base_moof",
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
        let input = job.inputs.stdin().cloned();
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
        tokio::spawn(async move {
            let mut out = out;
            let feeder = match (input, stdin) {
                (Some(input), Some(stdin)) => {
                    Some((tokio::spawn(feed(input.clone(), stdin)), input))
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

    #[test]
    fn copy_split_args_map_video_and_gained_audio() {
        let args = build_fragmented_args(&job(
            OutputInputs::Split {
                video: InputFeed::File(PathBuf::from("v.mp4")),
                audio: PathBuf::from("a.m4a"),
            },
            0,
            VideoTreatment::Copy,
        ));
        assert!(window(
            &args,
            &["-map", "0:v:0", "-map", "1:a:0", "-c:v", "copy"]
        ));
        assert!(window(
            &args,
            &[
                "-af",
                "volume=6dB,alimiter=limit=0.89:level=false:latency=true"
            ]
        ));
        assert!(window(&args, &["-c:a", "aac", "-b:a", "192k"]));
        assert!(window(
            &args,
            &["-movflags", "empty_moov+default_base_moof"]
        ));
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

    #[test]
    fn two_file_inputs_are_both_seeked_before_their_input() {
        let args = build_fragmented_args(&job(
            OutputInputs::Split {
                video: InputFeed::File(PathBuf::from("v.mp4")),
                audio: PathBuf::from("a.m4a"),
            },
            500,
            VideoTreatment::Copy,
        ));
        assert!(window(&args, &["-ss", "5.00", "-i", "v.mp4"]), "{args:?}");
        assert!(window(&args, &["-ss", "5.00", "-i", "a.m4a"]), "{args:?}");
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
            },
        );
        assert!(window(&args, &["-c:v", "h264_nvenc"]), "{args:?}");
        let hwaccel = position(&args, "-hwaccel");
        assert!(hwaccel < position(&args, "v.mp4"), "{args:?}");
        assert!(position(&args, "v.mp4") < position(&args, "a.m4a"));
        assert_eq!(args.iter().filter(|arg| *arg == "-hwaccel").count(), 1);
        assert!(
            window(&args, &["-hwaccel", "cuda", "-i", "v.mp4"]),
            "{args:?}"
        );
    }

    #[test]
    fn software_encoding_adds_no_gpu_decoder() {
        let args = encode_args(&probed(720, "hevc"), false, file_input());
        assert!(!args.iter().any(|arg| arg == "-hwaccel"));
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
}
