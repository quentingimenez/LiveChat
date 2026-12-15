//! The time given to the ffmpeg runs of an edit and of a montage.
//!
//! What this file protects: a long edit or montage is not stopped at the
//! download timeout (180 s by default, far too short to encode an hour of
//! video); its ffmpeg runs get the budget of the media they go through, like
//! a normalization. A montage's mix measurement too: given up, the mix would
//! fall back to a single `loudnorm` pass. And each piece of a reversed video,
//! which reads the source across the cuts it spans.
//!
//! The stand-in ffmpeg (`fixtures/fake-ffmpeg-slow.sh`) takes one second; the
//! download timeout is set shorter. Unix only: the stand-in is a shell
//! script. It runs from a copy made executable here: a copied tree (cargo
//! mutants) does not keep the mode of the committed file. The copy is written
//! by `support::write_script`, so that running it never fails with "Text file
//! busy" when the tests run as threads of one process (`cargo test`).

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use lc_media::compose::{
    apply_compose, measure_compose_level, ComposeClip, ComposeRecipe, ComposeSource, ComposeTrack,
    MAX_PROJECT_SEC,
};
use lc_media::edit::{apply_edit, EditRecipe, EditSource};
use lc_media::transcode::AudioLevel;
use lc_media::{MediaConfig, MediaKind, VideoEncoder};

/// 65 minutes: past the hour the reports were about.
const LONG_SEC: f64 = 3_900.0;

/// The configuration of a slow ffmpeg, and the folder of its stand-in (kept
/// alive by the caller).
fn slow_config() -> (MediaConfig, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let ffmpeg = dir.path().join("ffmpeg");
    let script = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-ffmpeg-slow.sh"),
    )
    .unwrap();
    support::write_script(&ffmpeg, &script);
    let mut config = MediaConfig::default();
    config.tools.ffmpeg = ffmpeg;
    config.video.encoder = VideoEncoder::LibX264;
    config.download.timeout = Duration::from_millis(300);
    (config, dir)
}

#[tokio::test]
async fn a_long_edit_is_not_stopped_at_the_download_timeout() {
    let source = EditSource {
        kind: MediaKind::Video,
        duration_sec: LONG_SEC,
        has_audio: true,
        width: Some(1920),
        height: Some(1080),
    };
    // A cut and a speed change, the edit of the reports.
    let recipe: EditRecipe =
        serde_json::from_str(r#"{"segments":[[0,1800],[2100,3900]],"speed":1.25}"#).unwrap();
    let plan = recipe.plan(&source).unwrap();
    let (config, _ffmpeg_dir) = slow_config();
    apply_edit(
        &PathBuf::from("long.mp4"),
        None,
        &PathBuf::from("edit.mp4"),
        &plan,
        &config,
    )
    .await
    .expect("the edit runs to its end");
}

#[tokio::test]
async fn a_long_montage_is_measured_and_rendered_past_the_download_timeout() {
    let sources = [ComposeSource {
        path: PathBuf::from("long.mp4"),
        kind: MediaKind::Video,
        duration_sec: LONG_SEC,
        width: Some(1920),
        height: Some(1080),
        has_audio: true,
    }];
    let plan = ComposeRecipe {
        clips: vec![ComposeClip {
            source: 0,
            track: ComposeTrack::Video,
            start_sec: 0.0,
            in_sec: 0.0,
            // The longest montage: an hour.
            out_sec: MAX_PROJECT_SEC,
            ..ComposeClip::default()
        }],
        normalize: true,
    }
    .plan(&sources, 1080)
    .unwrap();
    let (config, _ffmpeg_dir) = slow_config();
    let level = measure_compose_level(&sources, &plan, &config).await;
    assert!(
        matches!(level, AudioLevel::Gain { .. }),
        "the mix is measured, not given up for a single loudnorm pass: {level:?}"
    );
    apply_compose(&sources, Path::new("montage.mp4"), &plan, &config)
        .await
        .expect("the montage runs to its end");
}

/// A reversed video is reversed in pieces of a few kept seconds, but a piece
/// that spans a cut reads the source across it: the piece runs get the
/// budget of what they read, not the download timeout.
#[tokio::test]
async fn a_reversed_piece_across_a_long_cut_is_not_stopped_at_the_download_timeout() {
    let source = EditSource {
        kind: MediaKind::Video,
        duration_sec: LONG_SEC,
        has_audio: true,
        width: Some(1920),
        height: Some(1080),
    };
    // Eight seconds kept, the second piece spanning almost the whole source.
    let recipe: EditRecipe =
        serde_json::from_str(r#"{"segments":[[0,3],[3895,3900]],"reverse":true}"#).unwrap();
    let plan = recipe.plan(&source).unwrap();
    assert!(plan.reverses_in_pieces());
    let (config, _ffmpeg_dir) = slow_config();
    let output = tempfile::tempdir().unwrap();
    apply_edit(
        &PathBuf::from("long.mp4"),
        None,
        &output.path().join("edit.mp4"),
        &plan,
        &config,
    )
    .await
    .expect("every piece runs to its end");
}
