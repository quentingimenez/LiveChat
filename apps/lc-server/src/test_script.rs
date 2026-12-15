//! Writing the stand-in tools (shell scripts) the tests run in place of
//! ffmpeg, ffprobe or yt-dlp. Unix only: on Windows a `.cmd` needs no mode
//! and its file is not locked the same way.
//!
//! Also compiled into `tests/forced_refresh.rs`, by path.

#![allow(clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::Command;

/// Writes `content` to `path` as an executable script.
///
/// The file is written by a child `sh`, never by this process. The tests run
/// as threads of one process: were the script written here, a process another
/// test starts at that moment would inherit the descriptor open for writing
/// and keep it until its own `exec`, and running the script meanwhile fails
/// with `ETXTBSY` ("Text file busy"). Written by a child that has ended, the
/// script is open for writing nowhere when this returns.
pub fn write_script(path: &Path, content: &str) {
    let status = Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$1" > "$2" && chmod 755 "$2""#, "sh"])
        .arg(content)
        .arg(path)
        .status()
        .expect("sh runs");
    assert!(status.success(), "the script is written: {status}");
}
