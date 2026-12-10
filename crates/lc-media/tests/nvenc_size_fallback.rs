//! A render NVENC writes past the size limit.
//!
//! What this file protects: NVENC holds its constant-quality VBR to the size
//! cap's peak less tightly than libx264. When its render of an edit or a
//! montage goes past the size limit (`-fs` cuts it just past), the render is
//! tried again with libx264, as after a failed NVENC encode, instead of being
//! refused as too large. A libx264 render past the limit is not tried again:
//! the size check refuses it.
//!
//! The stand-in ffmpeg lists NVENC and passes its test, then writes a file
//! of a set size for each encoder to its last argument. Unix only: the
//! stand-in is a shell script.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use lc_media::compose::{apply_compose, ComposeClip, ComposeRecipe, ComposeSource, ComposeTrack};
use lc_media::edit::{apply_edit, EditRecipe, EditSource};
use lc_media::{MediaConfig, MediaKind, VideoEncoder};

const LIMIT: u64 = 1_000;

/// A stand-in ffmpeg in a folder of its own (kept alive by the caller),
/// writing `nvenc_bytes` for an NVENC render and `x264_bytes` for a libx264
/// one, and logging the encoder of each render.
fn stand_in(nvenc_bytes: u64, x264_bytes: u64) -> (MediaConfig, tempfile::TempDir) {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let ffmpeg = dir.path().join("ffmpeg");
    let log = dir.path().join("renders.log");
    let script = format!(
        r#"#!/bin/sh
case " $* " in
  *" -encoders "*) echo " V....D h264_nvenc           NVIDIA NVENC H.264 encoder"; exit 0 ;;
esac
for last; do :; done
[ "$last" = "-" ] && exit 0
case " $* " in
  *" h264_nvenc "*) echo nvenc >> "{log}"; bytes={nvenc_bytes} ;;
  *" libx264 "*) echo libx264 >> "{log}"; bytes={x264_bytes} ;;
  *) bytes=10 ;;
esac
head -c "$bytes" /dev/zero > "$last"
"#,
        log = log.display()
    );
    std::fs::write(&ffmpeg, script).unwrap();
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = MediaConfig::default();
    config.tools.ffmpeg = ffmpeg;
    config.video.encoder = VideoEncoder::H264Nvenc;
    config.download.max_size_bytes = LIMIT;
    (config, dir)
}

/// The encoders of the renders, in order.
fn renders(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("renders.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

async fn edit(config: &MediaConfig, output: &Path) -> lc_media::MediaResult<()> {
    let source = EditSource {
        kind: MediaKind::Video,
        duration_sec: 20.0,
        has_audio: true,
        width: Some(1920),
        height: Some(1080),
    };
    let recipe: EditRecipe = serde_json::from_str(r#"{"segments":[[0,8]]}"#).unwrap();
    let plan = recipe.plan(&source).unwrap();
    apply_edit(&PathBuf::from("in.mp4"), None, output, &plan, config).await
}

async fn montage(config: &MediaConfig, output: &Path) -> lc_media::MediaResult<()> {
    let sources = [ComposeSource {
        path: PathBuf::from("in.mp4"),
        kind: MediaKind::Video,
        duration_sec: 20.0,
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
            out_sec: 8.0,
            ..ComposeClip::default()
        }],
        normalize: false,
    }
    .plan(&sources, 1080)
    .unwrap();
    apply_compose(&sources, output, &plan, config).await
}

fn size(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

#[tokio::test]
async fn an_edit_nvenc_writes_past_the_limit_is_encoded_again_with_libx264() {
    let (config, ffmpeg_dir) = stand_in(LIMIT + 1, LIMIT / 2);
    let output = tempfile::tempdir().unwrap();
    let path = output.path().join("edit.mp4");
    edit(&config, &path).await.expect("the libx264 render fits");
    assert_eq!(renders(ffmpeg_dir.path()), ["nvenc", "libx264"]);
    assert_eq!(
        size(&path),
        LIMIT / 2,
        "the libx264 render replaces the cut one"
    );
}

#[tokio::test]
async fn a_montage_nvenc_writes_past_the_limit_is_encoded_again_with_libx264() {
    let (config, ffmpeg_dir) = stand_in(LIMIT + 1, LIMIT / 2);
    let output = tempfile::tempdir().unwrap();
    let path = output.path().join("montage.mp4");
    montage(&config, &path)
        .await
        .expect("the libx264 render fits");
    assert_eq!(renders(ffmpeg_dir.path()), ["nvenc", "libx264"]);
    assert_eq!(size(&path), LIMIT / 2);
}

/// A render of exactly the limit fits: kept, NVENC is not left for it.
#[tokio::test]
async fn an_nvenc_render_within_the_limit_is_kept() {
    let (config, ffmpeg_dir) = stand_in(LIMIT, LIMIT / 2);
    let output = tempfile::tempdir().unwrap();
    let edited = output.path().join("edit.mp4");
    edit(&config, &edited).await.unwrap();
    assert_eq!(size(&edited), LIMIT);
    let composed = output.path().join("montage.mp4");
    montage(&config, &composed).await.unwrap();
    assert_eq!(size(&composed), LIMIT);
    assert_eq!(renders(ffmpeg_dir.path()), ["nvenc", "nvenc"]);
}

/// libx264 past the limit too: not tried a third time, the size check of
/// the render refuses it.
#[tokio::test]
async fn a_libx264_render_past_the_limit_is_not_tried_again() {
    let (config, ffmpeg_dir) = stand_in(LIMIT + 1, LIMIT + 1);
    let output = tempfile::tempdir().unwrap();
    let edited = output.path().join("edit.mp4");
    edit(&config, &edited).await.unwrap();
    let composed = output.path().join("montage.mp4");
    montage(&config, &composed).await.unwrap();
    assert_eq!(
        renders(ffmpeg_dir.path()),
        ["nvenc", "libx264", "nvenc", "libx264"]
    );
    assert_eq!(size(&edited), LIMIT + 1);
    let (mut x264, x264_dir) = stand_in(LIMIT + 1, LIMIT + 1);
    x264.video.encoder = VideoEncoder::LibX264;
    edit(&x264, &edited).await.unwrap();
    assert_eq!(renders(x264_dir.path()), ["libx264"]);
}
