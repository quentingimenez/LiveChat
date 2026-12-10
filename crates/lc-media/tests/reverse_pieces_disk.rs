//! The disk taken by the reversed pieces of an edit.
//!
//! What this file protects: a reversed video is reversed in pieces that all
//! wait on disk for the join. Together they never take more than twice the
//! size limit (`MEDIA_MAX_SIZE_MB`): past that, the edit stops at once,
//! refused as too large like a render over the limit, and its pieces are
//! removed.
//!
//! The stand-in ffmpeg writes a file of a set size to its last argument.
//! Unix only: the stand-in is a shell script.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use lc_media::edit::{
    apply_edit, EditRecipe, EditSource, EDIT_TOO_LARGE_MESSAGE, REVERSE_PIECES_SIZE_FACTOR,
};
use lc_media::{MediaConfig, MediaErrorCode, MediaKind, VideoEncoder};

const LIMIT: u64 = 1_000;

/// A stand-in ffmpeg writing `bytes` bytes to its output, in `dir`.
fn stand_in(dir: &Path, bytes: u64) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join("ffmpeg");
    std::fs::write(
        &path,
        format!("#!/bin/sh\nfor last; do :; done\nhead -c {bytes} /dev/zero > \"$last\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Reverses a 20 s video (four pieces) with pieces of `piece_bytes` each.
async fn reverse_with_pieces_of(piece_bytes: u64) -> (lc_media::MediaResult<()>, Vec<String>) {
    let tools = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut config = MediaConfig::default();
    config.tools.ffmpeg = stand_in(tools.path(), piece_bytes);
    config.video.encoder = VideoEncoder::LibX264;
    config.download.max_size_bytes = LIMIT;
    let source = EditSource {
        kind: MediaKind::Video,
        duration_sec: 20.0,
        has_audio: true,
        width: Some(1920),
        height: Some(1080),
    };
    let recipe: EditRecipe = serde_json::from_str(r#"{"reverse":true}"#).unwrap();
    let plan = recipe.plan(&source).unwrap();
    assert!(plan.reverses_in_pieces());
    let result = apply_edit(
        Path::new("long.mp4"),
        None,
        &work.path().join("edit.mp4"),
        &plan,
        &config,
    )
    .await;
    let mut left: Vec<String> = std::fs::read_dir(work.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    (result, left)
}

#[tokio::test]
async fn pieces_within_twice_the_limit_are_joined() {
    assert_eq!(REVERSE_PIECES_SIZE_FACTOR, 2);
    // Four pieces of 500 bytes: exactly twice the limit.
    let (result, left) = reverse_with_pieces_of(2 * LIMIT / 4).await;
    result.expect("the pieces fit");
    assert_eq!(left, ["edit.mp4"], "the pieces are removed after the join");
}

#[tokio::test]
async fn pieces_past_twice_the_limit_stop_the_edit() {
    // Four pieces of 501 bytes: the fourth goes past twice the limit.
    let (result, left) = reverse_with_pieces_of(2 * LIMIT / 4 + 1).await;
    let error = result.expect_err("refused as too large");
    assert_eq!(error.code(), MediaErrorCode::FileTooLarge);
    assert_eq!(error.message(), EDIT_TOO_LARGE_MESSAGE);
    assert!(left.is_empty(), "no piece nor output left: {left:?}");
}
