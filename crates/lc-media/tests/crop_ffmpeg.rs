//! Black borders read for real with ffmpeg on generated samples.
//!
//! Protects the two readings of `lc_media::crop`: a finished file (its
//! keyframes) and a source still arriving (its first seconds), on a letterbox,
//! a full picture, a scene dark at first and a video turned by its metadata.
//!
//! Ignored by default (needs `ffmpeg` on the PATH):
//! `cargo test -p lc-media --test crop_ffmpeg -- --ignored --nocapture`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use lc_domain::VideoCrop;
use lc_media::crop::{detect_in_file, CropDetector, CropVerdict};
use lc_media::growing::growing_file;
use lc_media::MediaConfig;

fn ffmpeg(config: &MediaConfig, args: &[&str]) {
    let output = std::process::Command::new(&config.tools.ffmpeg)
        .args(args)
        .output()
        .expect("ffmpeg started");
    assert!(
        output.status.success(),
        "ffmpeg failed: {args:?}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 6 s of a moving pattern, H.264 yuv420p, a keyframe each second, `filter`
/// applied to a `size` source.
fn sample(config: &MediaConfig, directory: &Path, name: &str, size: &str, filter: &str) -> PathBuf {
    sample_with_keyframes(config, directory, name, size, filter, "30")
}

/// [`sample`] with a keyframe every `gop` frames.
fn sample_with_keyframes(
    config: &MediaConfig,
    directory: &Path,
    name: &str,
    size: &str,
    filter: &str,
    gop: &str,
) -> PathBuf {
    let path = directory.join(name);
    let source = format!("testsrc2=duration=6:size={size}:rate=30");
    ffmpeg(
        config,
        &[
            "-y",
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &source,
            "-vf",
            filter,
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-g",
            gop,
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
            path.to_str().unwrap(),
        ],
    );
    path
}

/// A 16:9 picture inside a 720×1280 frame: rows 437 to 841 hold the picture.
fn letterbox(config: &MediaConfig, directory: &Path) -> PathBuf {
    sample(
        config,
        directory,
        "letterbox.mp4",
        "720x405",
        "pad=720:1280:0:437:black",
    )
}

/// The crop of a 720×1280 letterbox (bands of 437 and 438 rows, on either
/// side once turned), within a few rows of each band: the encoder blurs the
/// edges of the picture.
fn assert_letterbox(verdict: CropVerdict) {
    let crop = verdict
        .crop()
        .unwrap_or_else(|| panic!("no crop: {verdict:?}"));
    assert_eq!((crop.left, crop.right), (0, 0), "{crop:?}");
    // A row of 1280 is about 8 ten-thousandths: 437 rows are 3414, 438 are 3421.
    assert!((3_380..=3_440).contains(&crop.top), "{crop:?}");
    assert!((3_380..=3_440).contains(&crop.bottom), "{crop:?}");
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_letterboxed_file_hides_its_bands_and_a_full_one_hides_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let config = MediaConfig::default();

    assert_letterbox(
        detect_in_file(&config, &letterbox(&config, directory.path()))
            .await
            .unwrap(),
    );

    let full = sample(&config, directory.path(), "full.mp4", "720x1280", "null");
    assert_eq!(
        detect_in_file(&config, &full).await.unwrap(),
        CropVerdict::Uncropped
    );
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_scene_dark_at_first_does_not_hide_what_comes_later() {
    let directory = tempfile::tempdir().unwrap();
    let config = MediaConfig::default();
    // A fade from black, then 3 s where only rows 540 to 740 of the picture
    // are lit: those frames alone would hide a quarter of the picture on each
    // side. The later frames show it whole, so only the bands go. Every frame
    // is a keyframe: the reading sees 120 of them, the whole of its log counts.
    let darkened = sample_with_keyframes(
        &config,
        directory.path(),
        "darkened.mp4",
        "720x405",
        concat!(
            "pad=720:1280:0:437:black,",
            "drawbox=x=0:y=430:w=720:h=110:color=black:t=fill:enable='lt(t,3)',",
            "drawbox=x=0:y=741:w=720:h=101:color=black:t=fill:enable='lt(t,3)',",
            "fade=in:st=0:d=1.5",
        ),
        "1",
    );
    assert_letterbox(detect_in_file(&config, &darkened).await.unwrap());
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_video_turned_by_its_metadata_is_judged_as_it_is_shown() {
    let directory = tempfile::tempdir().unwrap();
    let config = MediaConfig::default();
    // Stored as a 1280×720 pillarbox, shown turned a quarter: a 720×1280
    // letterbox.
    let stored = sample(
        &config,
        directory.path(),
        "stored.mp4",
        "405x720",
        "pad=1280:720:437:0:black",
    );
    let turned = directory.path().join("turned.mp4");
    let turned_arg = turned.to_str().unwrap();
    let stored_arg = stored.to_str().unwrap();
    // ffmpeg 6 sets the display matrix with `-display_rotation`, ffmpeg 5.1
    // (production) with the `rotate` tag.
    let modern = std::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-display_rotation:v:0",
            "90",
            "-i",
            stored_arg,
            "-c",
            "copy",
            turned_arg,
        ])
        .output()
        .unwrap();
    if !modern.status.success() {
        ffmpeg(
            &config,
            &[
                "-y",
                "-v",
                "error",
                "-i",
                stored_arg,
                "-c",
                "copy",
                "-metadata:s:v:0",
                "rotate=90",
                turned_arg,
            ],
        );
    }
    assert_letterbox(detect_in_file(&config, &turned).await.unwrap());
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_source_still_arriving_is_judged_on_its_first_seconds() {
    let directory = tempfile::tempdir().unwrap();
    let config = MediaConfig::default();
    // A letterbox whose first second lights only rows 540 to 740 of the
    // picture: the reading keeps the log of all its frames (about 90 lines),
    // so the frames after that second widen the picture to its bands.
    let darkened = sample(
        &config,
        directory.path(),
        "darkened.mp4",
        "720x405",
        concat!(
            "pad=720:1280:0:437:black,",
            "drawbox=x=0:y=430:w=720:h=110:color=black:t=fill:enable='lt(t,1)',",
            "drawbox=x=0:y=741:w=720:h=101:color=black:t=fill:enable='lt(t,1)'",
        ),
    );
    let bytes = std::fs::read(darkened).unwrap();
    let (mut writer, file) = growing_file(directory.path().join("spool.mp4")).unwrap();
    let detector = CropDetector::spawn(&config, file).unwrap();

    // The bytes arrive in pieces, as from a download, and the download never
    // ends: the reading must not wait for the whole file.
    for chunk in bytes.chunks(64 * 1024) {
        writer.append(chunk).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let verdict = tokio::time::timeout(Duration::from_secs(20), detector.verdict())
        .await
        .expect("a verdict before the end of the download");
    assert_letterbox(verdict);
    drop(writer);
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_stopped_reading_decides_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let config = MediaConfig::default();
    let (writer, file) = growing_file(directory.path().join("spool.mp4")).unwrap();
    let detector = CropDetector::spawn(&config, file).unwrap();
    // Nothing arrives; the reading is stopped.
    detector.abort();
    let verdict = tokio::time::timeout(Duration::from_secs(10), detector.verdict())
        .await
        .expect("a stopped reading ends");
    assert_eq!(verdict, CropVerdict::Undecided);
    assert_eq!(verdict.crop(), None::<VideoCrop>);
    drop(writer);
}
