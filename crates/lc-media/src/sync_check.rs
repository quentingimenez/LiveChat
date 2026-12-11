//! Test helpers: whether the picture and the sound of a file are in time, as a
//! browser plays them.
//!
//! A browser shows each picture at its date. It starts the sound at the date of
//! its first sample, then plays its samples one after the other: a gap between
//! their dates is not heard as a silence.
#![allow(clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::time::Duration;

use tokio::process::Command;

use crate::config::MediaConfig;
use crate::fragmented::{FragmentedJob, FragmentedOutput, InputFeed, OutputInputs, VideoTreatment};
use crate::transcode::AudioLevel;

/// When the picture flashes and the sound beeps, seconds from the start of a
/// source.
pub(crate) const SIGNAL_SEC: f64 = 2.0;
/// Samples per second of the sound.
const SOUND_RATE: u32 = 48_000;
/// Least peak of a beep, made at full scale: far above any noise.
const MIN_BEEP_PEAK: u16 = 3_000;

/// Runs ffmpeg or ffprobe, failing with its log; returns its standard output.
pub(crate) async fn run(program: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new(program)
        .args(args)
        .output()
        .await
        .expect("the tool runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// Writes a source whose picture flashes white while its sound beeps, 2 s after
/// the start of the file. Its picture starts `picture_late` seconds after that
/// start, its sound `sound_late` seconds after it.
pub(crate) async fn make_signal_source(
    config: &MediaConfig,
    path: &Path,
    picture_late: f64,
    sound_late: f64,
) {
    let flash = SIGNAL_SEC - picture_late;
    let beep = SIGNAL_SEC - sound_late;
    // One picture of 40 ms is white.
    let picture = format!(
        "color=black:s=320x180:r=25:d=4,\
         drawbox=c=white:t=fill:enable='between(t,{flash},{flash}+0.03)',\
         setpts=PTS+{picture_late}/TB"
    );
    let sound = format!(
        "aevalsrc='if(between(t,{beep},{beep}+0.1),sin(2*PI*1000*t),0)':s={SOUND_RATE}:d=4,\
         asetpts=PTS+{sound_late}/TB"
    );
    let path = path.to_str().expect("utf-8 path");
    // `-copyts` keeps the late start of each input.
    let args = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-copyts",
        "-f",
        "lavfi",
        "-i",
        &picture,
        "-f",
        "lavfi",
        "-i",
        &sound,
        // With B-frames, as most sources: the first picture is decoded early.
        "-c:v",
        "libx264",
        "-g",
        "25",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-movflags",
        "+faststart",
        path,
    ];
    run(&config.tools.ffmpeg, &args).await;
}

/// Writes the normalized output of `source` into `dest`, as a first play does.
pub(crate) async fn write_output(
    config: &MediaConfig,
    source: &Path,
    dest: &Path,
    video: VideoTreatment,
) {
    let (writer, output) = crate::growing::growing_file(dest.to_path_buf()).expect("output");
    let job = FragmentedJob {
        inputs: OutputInputs::Single {
            from: InputFeed::File(source.to_path_buf()),
        },
        start_cs: 0,
        video,
        level: AudioLevel::Keep,
        card: None,
    };
    let _running = FragmentedOutput::spawn(config, job, writer).expect("spawn");
    tokio::time::timeout(Duration::from_secs(60), output.wait_finished())
        .await
        .expect("the output ends")
        .expect("output");
}

/// An H.264 encode with B-frames, as the first output of a source that is not
/// normalized.
pub(crate) fn software_encode() -> VideoTreatment {
    VideoTreatment::Encode {
        encoder: "libx264".to_string(),
        preset: "veryfast".to_string(),
        scale: None,
        source_codec: Some("h264".to_string()),
    }
}

/// How long after the beep the flash is seen in `path`, seconds.
pub(crate) async fn picture_lag(config: &MediaConfig, path: &Path) -> f64 {
    flash_date(config, path).await - beep_date(config, path).await
}

/// Date of the first white picture.
pub(crate) async fn flash_date(config: &MediaConfig, path: &Path) -> f64 {
    let path = path.to_str().expect("utf-8 path");
    // `showinfo` logs the date and the mean brightness of each picture.
    let args = [
        "-hide_banner",
        "-nostats",
        "-copyts",
        "-i",
        path,
        "-map",
        "0:v:0",
        "-vf",
        "showinfo",
        "-f",
        "null",
        "-",
    ];
    let output = Command::new(&config.tools.ffmpeg)
        .args(args)
        .output()
        .await
        .expect("ffmpeg runs");
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    let value = |line: &str, field: &str| -> Option<f64> {
        line.split(field)
            .nth(1)?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    };
    log.lines()
        .filter_map(|line| Some((value(line, "pts_time:")?, value(line, "mean:[")?)))
        .find(|(_, brightness)| *brightness > 128.0)
        .map(|(date, _)| date)
        .unwrap_or_else(|| panic!("no white picture in {path}"))
}

/// Date of the first sample of the sound of `path`, as ffprobe reads it.
pub(crate) async fn sound_start(config: &MediaConfig, path: &Path) -> f64 {
    let path = path.to_str().expect("utf-8 path");
    let start = [
        "-v",
        "error",
        "-select_streams",
        "a:0",
        "-show_entries",
        "stream=start_time",
        "-of",
        "csv=p=0",
        path,
    ];
    let start = run(&config.tools.ffprobe, &start).await;
    String::from_utf8_lossy(&start)
        .trim()
        .parse()
        .expect("date of the first sample")
}

/// Date of the earliest packet of the sound of `path`, as dated in the file:
/// a sound left before zero shows there, where the start ffprobe gives the
/// stream may not see it.
pub(crate) async fn first_sound_packet(config: &MediaConfig, path: &Path) -> f64 {
    let path = path.to_str().expect("utf-8 path");
    let packets = [
        "-v",
        "error",
        "-select_streams",
        "a:0",
        "-show_entries",
        "packet=pts_time",
        "-of",
        "csv=p=0",
        path,
    ];
    let packets = run(&config.tools.ffprobe, &packets).await;
    String::from_utf8_lossy(&packets)
        .lines()
        .filter_map(|line| line.trim().trim_end_matches(',').parse::<f64>().ok())
        .reduce(f64::min)
        .unwrap_or_else(|| panic!("no dated sound packet in {path}"))
}

/// Date of the beep: the date of the first sample, then one sample after the
/// other.
async fn beep_date(config: &MediaConfig, path: &Path) -> f64 {
    let start = sound_start(config, path).await;
    let path = path.to_str().expect("utf-8 path");
    let rate = SOUND_RATE.to_string();
    let samples = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        path,
        "-map",
        "0:a:0",
        "-f",
        "s16le",
        "-ac",
        "1",
        "-ar",
        &rate,
        "pipe:1",
    ];
    let sound = run(&config.tools.ffmpeg, &samples).await;
    let levels: Vec<u16> = sound
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair).unsigned_abs())
        .collect();
    // The level may have changed the volume: the beep is above half its peak.
    let peak = levels.iter().copied().max().unwrap_or(0);
    assert!(peak > MIN_BEEP_PEAK, "no beep in {path}: peak {peak}");
    let first = levels
        .iter()
        .position(|level| *level > peak / 2)
        .expect("the peak itself");
    start + first as f64 / f64::from(SOUND_RATE)
}
