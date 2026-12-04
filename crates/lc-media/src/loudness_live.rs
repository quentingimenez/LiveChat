//! Live loudness reading and gain decision for progressive normalized play.
//!
//! A running `ebur128` filter prints one verbose frame line per 100 ms. This
//! module parses those lines and decides, from the latest reading, whether the
//! gain can already be chosen, only estimated, or must wait. Everything here
//! is pure: the process that feeds it lives next to it.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

use crate::config::{LoudnormTargets, MediaConfig};
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::growing::GrowingFile;
use crate::transcode::{
    level_for, limiter_ceiling, parse_loudness, AudioLevel, Loudness, SILENCE_LUFS,
};

/// One parsed verbose `ebur128` frame line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameReading {
    /// Position in the track the reading is about, seconds.
    pub t_sec: f64,
    /// Integrated loudness so far, LUFS.
    pub integrated_lufs: f64,
    /// Loudest channel sample peak so far, dBFS (absent when not reported).
    pub sample_peak_dbfs: Option<f64>,
}

/// Text following `label`, which must start a whitespace-delimited word.
fn after_label<'a>(line: &'a str, label: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(found) = line[from..].find(label) {
        let start = from + found;
        let boundary = line[..start]
            .chars()
            .next_back()
            .is_none_or(|before| before.is_whitespace() || before == ']');
        if boundary {
            return Some(&line[start + label.len()..]);
        }
        from = start + label.len();
    }
    None
}

fn first_number(text: &str) -> Option<f64> {
    text.split_whitespace().next()?.parse().ok()
}

/// Reads one verbose `ebur128` frame line.
///
/// Returns `None` for anything else (summary lines, other filters, noise).
pub fn parse_frame_line(line: &str) -> Option<FrameReading> {
    let t_sec = first_number(after_label(line, "t:")?)?;
    let integrated_lufs = first_number(after_label(line, "I:")?)?;
    if !t_sec.is_finite() || !integrated_lufs.is_finite() {
        return None;
    }
    let sample_peak_dbfs = after_label(line, "SPK:").and_then(|rest| {
        rest.split_whitespace()
            .map_while(|word| word.parse::<f64>().ok())
            .filter(|peak| peak.is_finite())
            .reduce(f64::max)
    });
    Some(FrameReading {
        t_sec,
        integrated_lufs,
        sample_peak_dbfs,
    })
}

/// What the live measurement knows so far.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoudnessProgress {
    /// Audio measured so far, seconds.
    pub measured_sec: f64,
    /// Latest integrated loudness, LUFS.
    pub integrated_lufs: Option<f64>,
    /// Latest sample peak, dBFS.
    pub sample_peak_dbfs: Option<f64>,
    /// The whole track has been measured.
    pub complete: bool,
    /// The measurement failed and will not finish.
    pub failed: bool,
}

/// When the gain may be estimated instead of exact.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GainPolicy {
    /// How long a single-source track waits for the exact measurement.
    pub budget: Duration,
    /// Audio needed before an estimate is trusted, seconds.
    pub min_estimate_sec: f64,
    /// Largest boost an estimate may apply, dB.
    pub max_estimated_boost_db: f64,
}

impl GainPolicy {
    /// Production policy: 4 s budget, 20 s of audio, +6 dB at most.
    pub const DEFAULT: Self = Self {
        budget: Duration::from_secs(4),
        min_estimate_sec: 20.0,
        max_estimated_boost_db: 6.0,
    };
}

/// Outcome of [`decide_gain`].
#[derive(Clone, Debug, PartialEq)]
pub enum GainDecision {
    /// Not enough yet: ask again later.
    Wait,
    /// The whole track was measured.
    Exact(AudioLevel),
    /// Decided from a part of the track, boost capped.
    Estimated(AudioLevel),
    /// The measurement failed: fall back to the full ingestion.
    Unmeasurable,
}

/// Decides the gain of a track from its live measurement.
///
/// `split` is true when the source is split into several streams measured one
/// after the other: only the whole track gives a trustworthy level then.
pub fn decide_gain(
    progress: &LoudnessProgress,
    elapsed: Duration,
    track_sec: Option<f64>,
    split: bool,
    policy: &GainPolicy,
    targets: &LoudnormTargets,
) -> GainDecision {
    if progress.failed {
        return GainDecision::Unmeasurable;
    }
    let level = || match progress.integrated_lufs {
        Some(integrated_lufs) => level_for(
            Loudness {
                integrated_lufs,
                // The sample peak only gates the "already at target" shortcut.
                true_peak_dbtp: progress.sample_peak_dbfs.unwrap_or(f64::NEG_INFINITY),
            },
            targets,
        ),
        None => AudioLevel::Keep,
    };
    if progress.complete {
        return GainDecision::Exact(level());
    }
    if split || elapsed < policy.budget {
        return GainDecision::Wait;
    }
    // An estimate needs a real, non-silent reading: after a silent intro the
    // loud rest of the track would otherwise play with no gain and no limiter.
    if !progress
        .integrated_lufs
        .is_some_and(|lufs| lufs.is_finite() && lufs > SILENCE_LUFS)
    {
        return GainDecision::Wait;
    }
    let track_sec = track_sec.filter(|sec| sec.is_finite() && *sec > 0.0);
    let needed = policy
        .min_estimate_sec
        .min(track_sec.unwrap_or(f64::INFINITY));
    // A NaN measurement keeps waiting.
    if progress.measured_sec.is_nan() || progress.measured_sec < needed {
        return GainDecision::Wait;
    }
    let level = match level() {
        AudioLevel::Gain { gain_db, limit } => AudioLevel::Gain {
            gain_db: gain_db.min(policy.max_estimated_boost_db),
            limit,
        },
        // Only the measured part is at the target: the rest may be louder.
        AudioLevel::Keep => AudioLevel::Gain {
            gain_db: 0.0,
            limit: limiter_ceiling(targets),
        },
        other => other,
    };
    GainDecision::Estimated(level)
}

/// ffmpeg arguments of the live meter: the input arrives on stdin and the
/// `ebur128` filter logs one verbose frame line per 100 ms.
pub fn meter_args() -> Vec<String> {
    [
        "-hide_banner",
        "-nostats",
        "-loglevel",
        "verbose",
        "-i",
        "pipe:0",
        "-map",
        "0:a:0",
        "-af",
        "ebur128=peak=sample:framelog=verbose",
        "-f",
        "null",
        "-",
    ]
    .map(String::from)
    .to_vec()
}

/// A running measurement of a [`GrowingFile`].
///
/// The file is piped into ffmpeg while it is still being written. Dropping the
/// meter stops the measurement, like [`LoudnessMeter::abort`].
pub struct LoudnessMeter {
    progress: watch::Receiver<LoudnessProgress>,
    stop: watch::Sender<bool>,
}

impl LoudnessMeter {
    /// Starts measuring `input` from its first byte. Needs a tokio runtime.
    pub fn spawn(config: &MediaConfig, input: GrowingFile) -> MediaResult<Self> {
        let program = config.tools.ffmpeg.display().to_string();
        let mut child = Command::new(&config.tools.ffmpeg)
            .args(meter_args())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                MediaError::new(
                    MediaErrorCode::TranscodeFailed,
                    format!("impossible de lancer {program} : {error}"),
                )
            })?;
        let unavailable = |what: &str| {
            MediaError::new(
                MediaErrorCode::TranscodeFailed,
                format!("{what} de {program} indisponible"),
            )
        };
        let stdin = child.stdin.take().ok_or_else(|| unavailable("entrée"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| unavailable("sortie d'erreur"))?;

        let (progress_tx, progress) = watch::channel(LoudnessProgress {
            measured_sec: 0.0,
            integrated_lufs: None,
            sample_peak_dbfs: None,
            complete: false,
            failed: false,
        });
        let (stop, mut stopped) = watch::channel(false);
        tokio::spawn(async move {
            let feeder = tokio::spawn(feed(input.clone(), stdin));
            let run = run_meter(child, stderr, &progress_tx);
            let outcome = tokio::select! {
                outcome = run => outcome,
                // A dropped meter closes the channel: stop in that case too.
                _ = stopped.wait_for(|stop| *stop) => None,
            };
            let input_whole = end_of_input(feeder, &input).await.is_ok();
            progress_tx.send_modify(|state| state.end(outcome, input_whole));
        });
        Ok(Self { progress, stop })
    }

    /// Live reading of the measurement.
    pub fn progress(&self) -> watch::Receiver<LoudnessProgress> {
        self.progress.clone()
    }

    /// Stops ffmpeg; the measurement ends as failed unless already complete.
    pub fn abort(&self) {
        self.stop.send_replace(true);
    }
}

impl LoudnessProgress {
    /// Records the end of ffmpeg: `None` when it failed, else the summary it
    /// printed.
    ///
    /// A measurement of nothing is a failure: ffmpeg ends well, without decoding
    /// anything, on a piped MP4 whose index comes last.
    fn end(&mut self, outcome: Option<Option<Loudness>>, input_whole: bool) {
        match outcome {
            Some(summary) if input_whole && self.measured_sec > 0.0 => {
                self.complete = true;
                if let Some(summary) = summary {
                    self.integrated_lufs = Some(summary.integrated_lufs);
                    self.sample_peak_dbfs = Some(summary.true_peak_dbtp);
                }
            }
            _ => self.failed = true,
        }
    }
}

/// Pipes the input into ffmpeg's stdin, then closes it.
///
/// Fails when the input could not be read to its end: ffmpeg then sees a clean
/// end of file and exits 0 on a truncated source.
pub(crate) async fn feed(
    input: GrowingFile,
    mut stdin: tokio::process::ChildStdin,
) -> MediaResult<()> {
    let mut reader = input.reader(0);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            // A write error means ffmpeg is gone: the exit status reports it.
            Ok(read) => {
                if stdin.write_all(&buffer[..read]).await.is_err() {
                    return Ok(());
                }
            }
            // No await between this read and the end of the task: the result is
            // recorded before ffmpeg can see its input closed and exit.
            Err(error) => {
                return Err(MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("source interrompue avant la fin : {error}"),
                ));
            }
        }
    }
    let _closed = stdin.shutdown().await;
    Ok(())
}

/// Whether ffmpeg, which ended, was fed `input` to its end.
///
/// It sees a clean end of file on an aborted or failed input: only an input
/// that was read whole makes its result whole. A [`feed`] task still running is
/// stopped.
pub(crate) async fn end_of_input(
    feeder: tokio::task::JoinHandle<MediaResult<()>>,
    input: &GrowingFile,
) -> MediaResult<()> {
    feeder.abort();
    feeder.await.unwrap_or(Ok(()))?;
    if !input.is_finished() {
        return Err(MediaError::new(
            MediaErrorCode::DownloadFailed,
            "source interrompue avant la fin",
        ));
    }
    input.wait_finished().await.map(|_| ())
}

/// Reads ffmpeg's log until it exits.
///
/// Returns `None` when ffmpeg failed, else the final summary when it printed one.
async fn run_meter(
    mut child: tokio::process::Child,
    stderr: tokio::process::ChildStderr,
    progress: &watch::Sender<LoudnessProgress>,
) -> Option<Option<Loudness>> {
    let summary = read_log(BufReader::new(stderr), progress).await;
    let status = child.wait().await.ok()?;
    status.success().then(|| parse_loudness(&summary))
}

/// Drains ffmpeg's log to its end, publishing each frame line.
///
/// Returns the text from the final `Summary:` on. Bytes that are not UTF-8
/// (the verbose log echoes the source's tags) are replaced, never fatal: the
/// pipe must keep being read or ffmpeg blocks on its own stderr.
async fn read_log<R: tokio::io::AsyncBufRead + Unpin>(
    mut log: R,
    progress: &watch::Sender<LoudnessProgress>,
) -> String {
    let mut summary = String::new();
    let mut in_summary = false;
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match log.read_until(b'\n', &mut raw).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end_matches(['\r', '\n']);
        if in_summary || line.contains("Summary:") {
            in_summary = true;
            summary.push_str(line);
            summary.push('\n');
        } else if let Some(reading) = parse_frame_line(line) {
            progress.send_modify(|state| {
                state.measured_sec = reading.t_sec;
                state.integrated_lufs = Some(reading.integrated_lufs);
                state.sample_peak_dbfs = reading.sample_peak_dbfs;
            });
        }
    }
    summary
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::config::MediaConfig;

    const LINE: &str = "[Parsed_ebur128_0 @ 0000023902fd4d40] t: 12.3  TARGET:-23 LUFS  M: -19.1 S: -18.7  I: -18.9 LUFS  LRA: 3.1 LU  SPK: -2.1 -2.4 dBFS";

    fn progress(measured_sec: f64, lufs: f64) -> LoudnessProgress {
        LoudnessProgress {
            measured_sec,
            integrated_lufs: Some(lufs),
            sample_peak_dbfs: None,
            complete: false,
            failed: false,
        }
    }

    fn decide(
        progress: &LoudnessProgress,
        elapsed_sec: f64,
        track_sec: Option<f64>,
        split: bool,
    ) -> GainDecision {
        decide_gain(
            progress,
            Duration::from_secs_f64(elapsed_sec),
            track_sec,
            split,
            &GainPolicy::DEFAULT,
            &LoudnormTargets::default(),
        )
    }

    fn gain(decision: GainDecision) -> f64 {
        match decision {
            GainDecision::Estimated(AudioLevel::Gain { gain_db, .. })
            | GainDecision::Exact(AudioLevel::Gain { gain_db, .. }) => gain_db,
            other => panic!("not a gain: {other:?}"),
        }
    }

    #[test]
    fn parses_a_verbose_frame_line() {
        let reading = parse_frame_line(LINE).expect("frame line");
        assert_eq!(reading.t_sec, 12.3);
        assert_eq!(reading.integrated_lufs, -18.9);
        assert_eq!(reading.sample_peak_dbfs, Some(-2.1));
    }

    #[test]
    fn parses_the_real_mono_line_of_ffmpeg() {
        let line = "[Parsed_ebur128_0 @ 0000023902fd4d40] t: 0.199977   TARGET:-23 LUFS    M:-120.7 S:-120.7     I: -70.0 LUFS       LRA:   0.0 LU  SPK: -18.1 dBFS";
        let reading = parse_frame_line(line).expect("frame line");
        assert_eq!(reading.t_sec, 0.199977);
        assert_eq!(reading.integrated_lufs, -70.0);
        assert_eq!(reading.sample_peak_dbfs, Some(-18.1));
    }

    #[test]
    fn ignores_summary_and_unrelated_lines() {
        assert_eq!(parse_frame_line("  I:  -18.7 LUFS"), None);
        assert_eq!(parse_frame_line(""), None);
        assert_eq!(parse_frame_line("frame=  10 fps"), None);
    }

    #[test]
    fn a_label_starts_a_word() {
        assert_eq!(after_label("[ebur128]t: 5", "t:"), Some(" 5"));
        assert_eq!(after_label("start: 9 t: 5", "t:"), Some(" 5"));
        assert_eq!(after_label("t: 5", "t:"), Some(" 5"));
        assert_eq!(after_label("start: 9", "t:"), None);
    }

    #[test]
    fn a_reading_without_a_number_is_ignored() {
        for line in ["t: nan I: -20.0", "t: 5.0 I: nan", "t: inf I: -20.0"] {
            assert_eq!(parse_frame_line(line), None, "{line}");
        }
    }

    #[test]
    fn the_peak_is_the_loudest_readable_channel() {
        for (peaks, expected) in [
            ("SPK: -3.0 -1.5 dBFS", Some(-1.5)),
            ("SPK: nan -4.0 dBFS", Some(-4.0)),
            ("SPK: -inf nan dBFS", None),
            ("", None),
        ] {
            let line = format!("t: 1 I: -20 LUFS {peaks}");
            let reading = parse_frame_line(&line).expect("frame line");
            assert_eq!(reading.sample_peak_dbfs, expected, "{peaks}");
        }
    }

    #[tokio::test]
    async fn the_summary_is_read_to_its_end() {
        let log = format!("{LINE}\n[x] Summary:\n  I:  -18.7 LUFS\n{LINE}\n");
        let (tx, rx) = watch::channel(progress(0.0, 0.0));
        let summary = read_log(BufReader::new(log.as_bytes()), &tx).await;
        assert_eq!(summary, log[LINE.len() + 1..]);
        assert_eq!(rx.borrow().measured_sec, 12.3);
    }

    #[test]
    fn complete_measurement_is_exact() {
        let mut done = progress(60.0, -24.0);
        done.complete = true;
        assert!(matches!(
            decide(&done, 0.0, Some(60.0), false),
            GainDecision::Exact(AudioLevel::Gain { gain_db, .. }) if gain_db == 6.0
        ));
    }

    #[test]
    fn split_source_waits_for_the_whole_track() {
        assert_eq!(
            decide(&progress(60.0, -21.0), 10.0, Some(600.0), true),
            GainDecision::Wait
        );
    }

    #[test]
    fn single_source_waits_within_the_budget() {
        assert_eq!(
            decide(&progress(60.0, -21.0), 3.9, Some(600.0), false),
            GainDecision::Wait
        );
    }

    #[test]
    fn estimates_after_the_budget_with_enough_audio() {
        let decision = decide(&progress(20.0, -21.0), 4.0, Some(600.0), false);
        assert!(matches!(decision, GainDecision::Estimated(_)));
        assert_eq!(gain(decision), 3.0);
    }

    #[test]
    fn keeps_waiting_without_enough_audio() {
        assert_eq!(
            decide(&progress(19.9, -21.0), 30.0, Some(600.0), false),
            GainDecision::Wait
        );
    }

    #[test]
    fn a_short_track_is_estimated_on_what_exists() {
        assert!(matches!(
            decide(&progress(12.0, -21.0), 4.0, Some(12.0), false),
            GainDecision::Estimated(_)
        ));
    }

    #[test]
    fn estimated_boost_is_capped_at_six_db() {
        assert_eq!(
            gain(decide(&progress(30.0, -40.0), 5.0, Some(600.0), false)),
            6.0
        );
    }

    #[test]
    fn estimated_cut_is_not_capped() {
        assert_eq!(
            gain(decide(&progress(30.0, -2.0), 5.0, Some(600.0), false)),
            -16.0
        );
    }

    #[tokio::test]
    async fn only_an_input_read_to_its_end_is_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fed = |result: MediaResult<()>| tokio::spawn(std::future::ready(result));
        let cut = || MediaError::new(MediaErrorCode::DownloadFailed, "network cut");

        // Still downloaded: neither the feeder nor the end is waited for.
        let (writer, file) = crate::growing::growing_file(dir.path().join("a")).expect("spool");
        let endless = tokio::spawn(std::future::pending());
        let early = tokio::time::timeout(Duration::from_secs(10), end_of_input(endless, &file))
            .await
            .expect("a running input is not awaited")
            .expect_err("stopped early");
        assert!(early.to_string().contains("avant la fin"), "{early}");

        writer.complete();
        assert!(end_of_input(fed(Ok(())), &file).await.is_ok());
        let unread = fed(Err(cut()));
        while !unread.is_finished() {
            tokio::task::yield_now().await;
        }
        let failed = end_of_input(unread, &file).await.expect_err("not read");
        assert!(failed.to_string().contains("network cut"), "{failed}");

        let (writer, file) = crate::growing::growing_file(dir.path().join("b")).expect("spool");
        writer.fail(cut());
        let failed = end_of_input(fed(Ok(())), &file).await.expect_err("failed");
        assert!(failed.to_string().contains("network cut"), "{failed}");
    }

    #[test]
    fn an_estimate_at_the_target_still_limits_the_rest() {
        // The measured part needs no gain, but the rest of the track is
        // unknown: it must not play without a limiter.
        assert_eq!(
            decide(&progress(30.0, -18.0), 5.0, Some(600.0), false),
            GainDecision::Estimated(AudioLevel::Gain {
                gain_db: 0.0,
                limit: 0.841,
            })
        );
    }

    #[test]
    fn silence_keeps_the_level() {
        let mut done = progress(30.0, -70.0);
        done.complete = true;
        assert_eq!(
            decide(&done, 0.0, Some(30.0), false),
            GainDecision::Exact(AudioLevel::Keep)
        );
    }

    /// Its volume is unknown, not silent.
    #[test]
    fn a_measurement_of_nothing_is_a_failure() {
        let silence = Some(Loudness {
            integrated_lufs: -70.0,
            true_peak_dbtp: 0.0,
        });
        let ended = |measured_sec: f64, outcome: Option<Option<Loudness>>, whole: bool| {
            let mut state = progress(measured_sec, -20.0);
            state.end(outcome, whole);
            assert_ne!(state.complete, state.failed);
            state
        };
        assert!(ended(0.0, Some(silence), true).failed);
        assert!(ended(0.0, Some(None), true).failed);
        assert!(ended(30.0, None, true).failed);
        assert!(ended(30.0, Some(silence), false).failed);
        let measured = ended(0.1, Some(silence), true);
        assert!(measured.complete);
        assert_eq!(measured.integrated_lufs, Some(-70.0));
        assert_eq!(measured.sample_peak_dbfs, Some(0.0));
        assert_eq!(ended(0.1, Some(None), true).integrated_lufs, Some(-20.0));
    }

    #[test]
    fn missing_integrated_loudness_keeps_the_level() {
        let mut done = progress(30.0, 0.0);
        done.integrated_lufs = None;
        done.complete = true;
        assert_eq!(
            decide(&done, 0.0, Some(30.0), false),
            GainDecision::Exact(AudioLevel::Keep)
        );
    }

    #[test]
    fn a_silent_intro_waits_instead_of_estimating() {
        assert_eq!(
            decide(&progress(30.0, -70.0), 10.0, Some(600.0), false),
            GainDecision::Wait
        );
        let mut none = progress(30.0, 0.0);
        none.integrated_lufs = None;
        assert_eq!(decide(&none, 10.0, Some(600.0), false), GainDecision::Wait);
    }

    #[test]
    fn nan_or_negative_durations_wait() {
        assert_eq!(
            decide(&progress(f64::NAN, -21.0), 10.0, Some(600.0), false),
            GainDecision::Wait
        );
        for track in [f64::NAN, -5.0, 0.0] {
            assert_eq!(
                decide(&progress(5.0, -21.0), 10.0, Some(track), false),
                GainDecision::Wait
            );
        }
    }

    #[test]
    fn failed_measurement_is_unmeasurable() {
        let mut failed = progress(30.0, -21.0);
        failed.failed = true;
        assert_eq!(
            decide(&failed, 30.0, Some(60.0), false),
            GainDecision::Unmeasurable
        );
    }

    #[test]
    fn meter_args_read_stdin_and_sample_peak() {
        let expected: Vec<String> = [
            "-hide_banner",
            "-nostats",
            "-loglevel",
            "verbose",
            "-i",
            "pipe:0",
            "-map",
            "0:a:0",
            "-af",
            "ebur128=peak=sample:framelog=verbose",
            "-f",
            "null",
            "-",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(meter_args(), expected);
    }

    async fn run_ffmpeg(config: &MediaConfig, args: &[&str]) -> String {
        let output = tokio::process::Command::new(&config.tools.ffmpeg)
            .args(args)
            .output()
            .await
            .expect("ffmpeg runs");
        assert!(output.status.success(), "ffmpeg failed");
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn measures_a_generated_tone_while_it_is_written() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let tone = dir.path().join("tone.wav");
        let tone_arg = tone.to_str().expect("utf-8 path");
        run_ffmpeg(
            &config,
            &[
                "-hide_banner",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:duration=30:sample_rate=48000",
                "-af",
                "volume=-21dB,aformat=channel_layouts=stereo",
                tone_arg,
            ],
        )
        .await;
        let reference = crate::transcode::parse_loudness(
            &run_ffmpeg(
                &config,
                &[
                    "-hide_banner",
                    "-nostats",
                    "-i",
                    tone_arg,
                    "-af",
                    "ebur128=peak=sample",
                    "-f",
                    "null",
                    "-",
                ],
            )
            .await,
        )
        .expect("reference loudness");
        let bytes = std::fs::read(&tone).expect("read tone");

        let (mut writer, growing) =
            crate::growing::growing_file(dir.path().join("spool.wav")).expect("growing file");
        let meter = LoudnessMeter::spawn(&config, growing).expect("spawn meter");
        let mut progress = meter.progress();
        let feeder = tokio::spawn(async move {
            for chunk in bytes.chunks(64 * 1024) {
                writer.append(chunk).await.expect("append");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            writer.complete();
        });

        let mut measured_while_writing = false;
        let last = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let current = *progress.borrow_and_update();
                if current.measured_sec > 0.0 && !feeder.is_finished() {
                    measured_while_writing = true;
                }
                if current.complete || current.failed {
                    return current;
                }
                progress.changed().await.expect("meter alive");
            }
        })
        .await
        .expect("measurement ends");
        feeder.await.expect("feeder");

        assert!(measured_while_writing, "no reading before the writer ended");
        assert!(last.complete && !last.failed, "{last:?}");
        let measured = last.integrated_lufs.expect("integrated loudness");
        assert!(
            (measured - reference.integrated_lufs).abs() <= 0.5,
            "{measured} vs {}",
            reference.integrated_lufs
        );
    }

    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn an_aborted_input_is_never_complete() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        // A valid file that never finishes (long enough to get past ffmpeg's
        // probing, which waits for more data): ffmpeg sees a clean end of input
        // after the abort and exits 0, which must not count as complete.
        let tone = dir.path().join("tone.wav");
        run_ffmpeg(
            &config,
            &[
                "-hide_banner",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:duration=40:sample_rate=48000",
                "-af",
                "aformat=channel_layouts=stereo",
                tone.to_str().expect("utf-8 path"),
            ],
        )
        .await;
        let (mut writer, growing) =
            crate::growing::growing_file(dir.path().join("spool.wav")).expect("growing file");
        writer
            .append(&std::fs::read(&tone).expect("read tone"))
            .await
            .expect("append");
        let meter = LoudnessMeter::spawn(&config, growing.clone()).expect("spawn meter");
        let mut progress = meter.progress();
        tokio::time::timeout(Duration::from_secs(30), async {
            while progress.borrow_and_update().measured_sec <= 0.0 {
                progress.changed().await.expect("meter alive");
            }
        })
        .await
        .expect("first reading");
        growing.abort();
        let last = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let current = *progress.borrow_and_update();
                if current.complete || current.failed {
                    return current;
                }
                progress.changed().await.expect("meter alive");
            }
        })
        .await
        .expect("measurement ends");
        assert!(last.failed && !last.complete, "{last:?}");
    }

    /// The whole file is here, but its index cannot be read first in a pipe.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn an_index_at_the_end_cannot_be_measured() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, flags, measured) in [("end", "0", false), ("start", "+faststart", true)] {
            let sample = dir.path().join(format!("{name}.mp4"));
            run_ffmpeg(
                &config,
                &[
                    "-hide_banner",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=320x240:rate=25:duration=4",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=4:sample_rate=48000",
                    "-pix_fmt",
                    "yuv420p",
                    "-movflags",
                    flags,
                    sample.to_str().expect("utf-8 path"),
                ],
            )
            .await;
            let (mut writer, file) =
                crate::growing::growing_file(dir.path().join(format!("in-{name}"))).expect("spool");
            writer
                .append(&std::fs::read(&sample).expect("sample"))
                .await
                .expect("append");
            writer.complete();
            let meter = LoudnessMeter::spawn(&config, file).expect("spawn");
            let mut progress = meter.progress();
            let ended = tokio::time::timeout(
                Duration::from_secs(30),
                progress.wait_for(|state| state.complete || state.failed),
            )
            .await
            .expect("measurement ends")
            .expect("published end")
            .to_owned();
            assert_eq!(
                (ended.complete, ended.failed),
                (measured, !measured),
                "{name}"
            );
        }
    }

    /// Aborting or dropping a meter stops its ffmpeg, which would otherwise
    /// wait for a source that never ends.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn a_stopped_meter_ends_as_failed() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        for dropped in [false, true] {
            let (_writer, file) =
                crate::growing::growing_file(dir.path().join(format!("in-{dropped}")))
                    .expect("spool");
            let meter = LoudnessMeter::spawn(&config, file).expect("spawn");
            let mut progress = meter.progress();
            let running = if dropped {
                drop(meter);
                None
            } else {
                meter.abort();
                Some(meter)
            };
            let ended = tokio::time::timeout(
                Duration::from_secs(30),
                progress.wait_for(|state| state.complete || state.failed),
            )
            .await
            .expect("measurement ends")
            .expect("published end")
            .to_owned();
            assert!(ended.failed && !ended.complete, "{ended:?}");
            drop(running);
        }
    }

    #[tokio::test]
    async fn invalid_utf8_in_the_log_does_not_stop_the_reading() {
        let mut log = b"  title: caf\xE9 \xFF\xFE\n".to_vec();
        log.extend_from_slice(LINE.as_bytes());
        log.extend_from_slice(b"\n");
        let (tx, rx) = watch::channel(LoudnessProgress {
            measured_sec: 0.0,
            integrated_lufs: None,
            sample_peak_dbfs: None,
            complete: false,
            failed: false,
        });
        read_log(BufReader::new(log.as_slice()), &tx).await;
        let state = *rx.borrow();
        assert_eq!(state.measured_sec, 12.3);
        assert_eq!(state.integrated_lufs, Some(-18.9));
    }
}
