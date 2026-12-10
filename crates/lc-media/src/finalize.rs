//! Finalization of a normalized progressive stream.
//!
//! A progressive source writes its normalized output into a growing spool
//! while the overlay plays it (see the server's `NormalizingSource`). When the
//! stream ends, the server must store a final file in the media cache without
//! normalizing the media a second time:
//!
//! - an exact-level stream already has the right levels: its output
//!   only needs the `moov` atom moved in front of the data (`faststart`) so a
//!   plain HTTP read can start before the end of the file;
//! - an estimated stream measured only part of the track: the whole track is
//!   measured again and its exact level rendered on top of the existing
//!   (already encoded) video, so only the audio is encoded a second time.
//!
//! The argument builders are pure functions, unit-tested without ffmpeg; the
//! runners execute them with the configured binaries.

use std::path::Path;

use crate::config::MediaConfig;
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::probe;
use crate::process;
use crate::transcode::{self, AudioLevel, AUDIO_BITRATE};

/// A temporary directory holding a file while it is finalized.
///
/// The directory and its content are removed when the value is dropped.
pub struct FinalizeTempDir {
    directory: tempfile::TempDir,
}

impl FinalizeTempDir {
    /// Creates an empty temporary directory.
    pub fn new() -> MediaResult<Self> {
        let directory = tempfile::TempDir::new().map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::TranscodeFailed,
                "création du dossier de finalisation progressif",
                &error,
            )
        })?;
        Ok(Self { directory })
    }

    /// Path of the directory.
    pub fn path(&self) -> &Path {
        self.directory.path()
    }
}

/// Arguments of a remux moving the movie index in front of the media data.
///
/// Every stream is copied: the video and audio are already normalized, only
/// the container layout changes.
pub fn faststart_remux_args(output: &Path, dest: &Path) -> Vec<String> {
    let mut args = base_args();
    args.extend([
        "-i".to_string(),
        output.display().to_string(),
        "-map".to_string(),
        "0".to_string(),
        "-c".to_string(),
        "copy".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        dest.display().to_string(),
    ]);
    args
}

/// Arguments rendering the exact audio level on an already encoded output.
///
/// With a video output, the picture is copied from `video` and the audio is
/// taken from `audio_source` (the whole acquisition, whose level is measured),
/// then encoded to AAC. The output counts its dates from `origin_us`, on the
/// dates of `audio_source`: where the source starts, or where the picture of a
/// split source starts. The sound is moved back by as much, and both keep
/// their dates; the sound before zero is not played, as in the output. Left to
/// ffmpeg, each file would count from the start it reads in it, and ffmpeg 5.1
/// starts a fragmented output at the priming of its sound. Without a video,
/// `audio_source` is encoded to MP3.
pub fn exact_level_render_args(
    video: Option<&Path>,
    audio_source: &Path,
    origin_us: i64,
    level: &AudioLevel,
    dest: &Path,
) -> Vec<String> {
    let mut args = base_args();
    if let Some(video) = video {
        let offset = origin_us.saturating_neg() as f64 / 1_000_000.0;
        args.extend([
            "-copyts".to_string(),
            "-i".to_string(),
            video.display().to_string(),
            "-itsoffset".to_string(),
            format!("{offset:.6}"),
            "-i".to_string(),
            audio_source.display().to_string(),
            "-map".to_string(),
            "0:v:0".to_string(),
            "-c:v".to_string(),
            "copy".to_string(),
            "-map".to_string(),
            "1:a:0".to_string(),
        ]);
        transcode::push_audio_level_from_zero(&mut args, level);
        args.extend([
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            AUDIO_BITRATE.to_string(),
            "-movflags".to_string(),
            "+faststart".to_string(),
        ]);
    } else {
        args.extend([
            "-i".to_string(),
            audio_source.display().to_string(),
            "-map".to_string(),
            "0:a:0".to_string(),
            "-vn".to_string(),
        ]);
        transcode::push_audio_level(&mut args, level);
        args.extend([
            "-c:a".to_string(),
            "libmp3lame".to_string(),
            "-b:a".to_string(),
            AUDIO_BITRATE.to_string(),
        ]);
    }
    args.push(dest.display().to_string());
    args
}

/// Finalizes an exact-level output: an MP3 is copied as is, an MP4 is remuxed
/// with `faststart`.
pub async fn finalize_exact(config: &MediaConfig, output: &Path, dest: &Path) -> MediaResult<()> {
    if output
        .extension()
        .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("mp3"))
    {
        tokio::fs::copy(output, dest).await.map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::TranscodeFailed,
                "copie du flux progressif MP3 finalisé",
                &error,
            )
        })?;
        return Ok(());
    }
    let duration = probe::probe(&config.tools.ffprobe, output, config.download.timeout)
        .await
        .ok()
        .and_then(|probed| probed.duration_sec);
    process::run_command(
        &config.tools.ffmpeg,
        &faststart_remux_args(output, dest),
        transcode::transcode_budget(config, duration),
        MediaErrorCode::TranscodeFailed,
    )
    .await?;
    Ok(())
}

/// Renders the exact level of the whole track on an estimated-level output.
///
/// The measured level is returned: the caller logs how far the live estimate
/// was from the final measurement.
pub async fn finalize_estimated(
    config: &MediaConfig,
    output: &Path,
    main: &Path,
    audio: Option<&Path>,
    has_video: bool,
    dest: &Path,
) -> MediaResult<AudioLevel> {
    let audio_source = audio.unwrap_or(main);
    let limit = config.download.timeout;
    let probed = probe::probe(&config.tools.ffprobe, audio_source, limit)
        .await
        .ok();
    let level = transcode::measure_audio_level(audio_source, probed.as_ref(), config).await;
    // Where the output counted its dates from: the start of `main`, the
    // picture when the sound is apart, on the dates the sound shares.
    let main_probed = match audio {
        Some(_) => probe::probe(&config.tools.ffprobe, main, limit).await.ok(),
        None => probed.clone(),
    };
    let origin_us = main_probed
        .and_then(|probed| probed.start_sec)
        .map_or(0, |start| (start * 1_000_000.0).round() as i64);
    let video = has_video.then_some(output);
    let args = exact_level_render_args(video, audio_source, origin_us, &level, dest);
    let duration = probed.as_ref().and_then(|probed| probed.duration_sec);
    process::run_command(
        &config.tools.ffmpeg,
        &args,
        transcode::transcode_budget(config, duration),
        MediaErrorCode::TranscodeFailed,
    )
    .await?;
    Ok(level)
}

/// Common prefix of the ffmpeg runs of this module.
fn base_args() -> Vec<String> {
    ["-hide_banner", "-nostats", "-loglevel", "error", "-y"]
        .map(str::to_string)
        .to_vec()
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

    #[test]
    fn faststart_remux_copies_every_stream_into_a_new_index() {
        let args = faststart_remux_args(Path::new("in.mp4"), Path::new("out.mp4"));
        assert_eq!(
            args,
            [
                "-hide_banner",
                "-nostats",
                "-loglevel",
                "error",
                "-y",
                "-i",
                "in.mp4",
                "-map",
                "0",
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                "out.mp4",
            ]
            .map(str::to_string)
        );
    }

    /// The output counts its dates from where its source starts: the sound
    /// taken again from the source is moved back by as much, and both keep
    /// their dates, whatever start ffmpeg reads in each file. The sound before
    /// zero is not played, as in the output.
    #[test]
    fn exact_level_with_video_keeps_the_picture_and_reencodes_the_audio() {
        let args = exact_level_render_args(
            Some(Path::new("picture.mp4")),
            Path::new("audio-source.mp4"),
            1_400_000,
            &AudioLevel::Keep,
            Path::new("final.mp4"),
        );
        assert_eq!(
            args,
            [
                "-hide_banner",
                "-nostats",
                "-loglevel",
                "error",
                "-y",
                "-copyts",
                "-i",
                "picture.mp4",
                "-itsoffset",
                "-1.400000",
                "-i",
                "audio-source.mp4",
                "-map",
                "0:v:0",
                "-c:v",
                "copy",
                "-map",
                "1:a:0",
                "-af",
                "atrim=start=0",
                "-c:a",
                "aac",
                "-b:a",
                AUDIO_BITRATE,
                "-movflags",
                "+faststart",
                "final.mp4",
            ]
            .map(str::to_string)
        );
        // A source that starts before zero, as ffmpeg 5.1 reads a fragmented
        // file whose sound has priming samples, or at zero.
        for (start_us, offset) in [(-21_333, "0.021333"), (0, "0.000000")] {
            let args = exact_level_render_args(
                Some(Path::new("picture.mp4")),
                Path::new("audio-source.mp4"),
                start_us,
                &AudioLevel::Keep,
                Path::new("final.mp4"),
            );
            let moved = ["-itsoffset", offset, "-i", "audio-source.mp4"];
            assert!(args.windows(4).any(|items| items == moved), "{args:?}");
        }
    }

    #[test]
    fn exact_level_with_video_applies_the_gain_filter_before_the_aac_encoder() {
        let args = exact_level_render_args(
            Some(Path::new("picture.mp4")),
            Path::new("audio-source.mp3"),
            0,
            &gain(),
            Path::new("final.mp4"),
        );
        let filter = args
            .windows(2)
            .position(|pair| {
                pair[0] == "-af"
                    && pair[1]
                        == "atrim=start=0,volume=6dB,alimiter=limit=0.89:level=false:latency=true"
            })
            .expect("gain filter");
        let codec = args
            .windows(2)
            .position(|pair| pair[0] == "-c:a" && pair[1] == "aac")
            .expect("AAC encoder");
        assert!(filter < codec, "filter before the encoder: {args:?}");
        assert_eq!(args.last().map(String::as_str), Some("final.mp4"));
    }

    #[test]
    fn exact_level_without_video_writes_an_mp3_from_the_audio_source() {
        let args = exact_level_render_args(
            None,
            Path::new("audio-source.mp4"),
            0,
            &gain(),
            Path::new("final.mp3"),
        );
        assert_eq!(
            args,
            [
                "-hide_banner",
                "-nostats",
                "-loglevel",
                "error",
                "-y",
                "-i",
                "audio-source.mp4",
                "-map",
                "0:a:0",
                "-vn",
                "-af",
                "volume=6dB,alimiter=limit=0.89:level=false:latency=true",
                "-c:a",
                "libmp3lame",
                "-b:a",
                AUDIO_BITRATE,
                "final.mp3",
            ]
            .map(str::to_string)
        );
    }

    #[test]
    fn exact_level_without_video_keeps_a_kept_audio_untouched() {
        let args = exact_level_render_args(
            None,
            Path::new("audio-source.mp4"),
            0,
            &AudioLevel::Keep,
            Path::new("final.mp3"),
        );
        assert!(!args.iter().any(|arg| arg == "-af"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-c:a" && pair[1] == "libmp3lame"));
    }

    // --- Ignored tests: real ffmpeg/ffprobe. ---------------------------------

    use std::io::{Read, Seek, SeekFrom};

    use crate::fragmented::VideoTreatment;
    use crate::sync_check;

    /// Arguments of a test ffmpeg run.
    fn arguments(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    /// Runs ffmpeg on the arguments, failing with its stderr.
    async fn run_ffmpeg(config: &MediaConfig, args: &[String]) {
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

    /// Kinds of the top-level MP4 boxes, in file order.
    fn top_level_boxes(path: &Path) -> Vec<[u8; 4]> {
        let mut file = std::fs::File::open(path).expect("MP4 file");
        let length = file.metadata().expect("MP4 metadata").len();
        let mut position = 0_u64;
        let mut boxes = Vec::new();
        while position + 8 <= length {
            file.seek(SeekFrom::Start(position))
                .expect("seek to the box header");
            let mut header = [0_u8; 8];
            file.read_exact(&mut header).expect("box header");
            let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
            let mut kind = [0_u8; 4];
            kind.copy_from_slice(&header[4..]);
            boxes.push(kind);
            let box_size = match size {
                // A zero size means "up to the end of the file".
                0 => break,
                1 => {
                    // A size of 1 means the real size follows on 8 bytes.
                    let mut large = [0_u8; 8];
                    file.read_exact(&mut large).expect("64-bit box size");
                    u64::from_be_bytes(large)
                }
                size => u64::from(size),
            };
            if box_size < 8 || position.saturating_add(box_size) > length {
                break;
            }
            position += box_size;
        }
        boxes
    }

    /// Integrated loudness of a file, measured by ffmpeg.
    async fn integrated_loudness(config: &MediaConfig, path: &Path) -> f64 {
        let output = process::run_command(
            &config.tools.ffmpeg,
            &transcode::loudness_args(path),
            std::time::Duration::from_secs(120),
            MediaErrorCode::TranscodeFailed,
        )
        .await
        .expect("ebur128 measurement");
        transcode::parse_loudness(&output.stderr)
            .expect("ebur128 summary")
            .integrated_lufs
    }

    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn finalized_exact_output_is_faststart() {
        let config = MediaConfig::default();
        let directory = tempfile::tempdir().expect("tempdir");
        let fragmented = directory.path().join("fragmented.mp4");
        let destination = directory.path().join("final.mp4");

        let path = fragmented.display().to_string();
        run_ffmpeg(
            &config,
            &arguments(&[
                "-hide_banner",
                "-nostats",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=25:duration=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=3:sample_rate=48000",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-movflags",
                "empty_moov+default_base_moof",
                "-frag_duration",
                "500000",
                &path,
            ]),
        )
        .await;
        let before = top_level_boxes(&fragmented);
        assert!(
            before.iter().any(|kind| kind == b"moof"),
            "the input must be fragmented: {before:?}"
        );

        finalize_exact(&config, &fragmented, &destination)
            .await
            .expect("exact finalization");

        let boxes = top_level_boxes(&destination);
        let moov = boxes
            .iter()
            .position(|kind| kind == b"moov")
            .expect("moov box");
        let mdat = boxes
            .iter()
            .position(|kind| kind == b"mdat")
            .expect("mdat box");
        assert!(
            moov < mdat,
            "the index must come before the data: {boxes:?}"
        );
        assert!(
            !boxes.iter().any(|kind| kind == b"moof"),
            "a finalized file is not fragmented: {boxes:?}"
        );
    }

    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn finalized_estimated_output_reaches_the_exact_level() {
        let config = MediaConfig::default();
        let directory = tempfile::tempdir().expect("tempdir");
        let source = directory.path().join("source.mp4");
        let estimated = directory.path().join("estimated.mp4");
        let destination = directory.path().join("final.mp4");

        // The whole track is 12 dB quieter on its first half: an estimate taken
        // from that half cannot match the exact level of the whole track.
        let source_path = source.display().to_string();
        run_ffmpeg(
            &config,
            &arguments(&[
                "-hide_banner",
                "-nostats",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=25:duration=40",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=40:sample_rate=48000",
                "-filter:a",
                "volume=-12dB:enable='lt(t,20)'",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                &source_path,
            ]),
        )
        .await;

        // What a live stream with a wrong gain wrote.
        let estimated_path = estimated.display().to_string();
        run_ffmpeg(
            &config,
            &arguments(&[
                "-hide_banner",
                "-nostats",
                "-loglevel",
                "error",
                "-y",
                "-i",
                &source_path,
                "-filter:a",
                "volume=6dB",
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-movflags",
                "empty_moov+default_base_moof",
                "-frag_duration",
                "500000",
                &estimated_path,
            ]),
        )
        .await;

        let level = finalize_estimated(&config, &estimated, &source, None, true, &destination)
            .await
            .expect("estimated finalization");
        assert!(
            matches!(level, AudioLevel::Gain { .. }),
            "the measured level must need a gain, got {level:?}"
        );

        let measured = integrated_loudness(&config, &destination).await;
        let target = config.video.loudnorm.integrated_lufs;
        assert!(
            (measured - target).abs() <= 0.5,
            "final loudness {measured:.2} LUFS is not within 0.5 LU of the target {target:.2}"
        );
    }

    /// The picture of a finalized file is the one of the output. Its sound is the
    /// one of the output too, or comes again from the source at the exact level:
    /// in both cases it stays in time with the picture, even when it starts late,
    /// or when the whole source starts after zero.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn a_finalized_file_keeps_its_sound_in_time_with_its_picture() {
        let config = MediaConfig::default();
        let directory = tempfile::tempdir().expect("tempdir");
        for (picture_late, sound_late) in [(0.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let late = format!("{picture_late}-{sound_late}");
            let source = directory.path().join(format!("source-{late}.mp4"));
            sync_check::make_signal_source(&config, &source, picture_late, sound_late).await;
            let treatments = [VideoTreatment::Copy, sync_check::software_encode()];
            for (index, video) in treatments.into_iter().enumerate() {
                let path = |kind: &str| {
                    let name = format!("{late}-{index}-{kind}.mp4");
                    directory.path().join(name)
                };
                let output = path("output");
                sync_check::write_output(&config, &source, &output, video.clone()).await;
                let exact = path("exact");
                finalize_exact(&config, &output, &exact)
                    .await
                    .expect("exact finalization");
                let estimated = path("estimated");
                finalize_estimated(&config, &output, &source, None, true, &estimated)
                    .await
                    .expect("estimated finalization");
                for (kind, file) in [("exact", &exact), ("estimated", &estimated)] {
                    let lag = sync_check::picture_lag(&config, file).await;
                    assert!(
                        lag.abs() <= 0.02,
                        "{kind} file of {video:?}, picture {picture_late} s and sound \
                         {sound_late} s late: \
                         the picture comes {lag} s after the sound"
                    );
                }
            }
        }
    }
}
