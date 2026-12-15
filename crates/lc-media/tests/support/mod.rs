//! Helpers shared by the test files that run a stand-in tool (a shell
//! script) in place of ffmpeg. Unix only, like those files.

use std::path::Path;
use std::process::Command;

/// Writes `content` to `path` as an executable script.
///
/// The file is written by a child `sh`, never by this process. The tests of
/// a file run as threads of one process: were the script written here, a
/// process another test starts at that moment would inherit the descriptor
/// open for writing and keep it until its own `exec`, and running the script
/// meanwhile fails with `ETXTBSY` ("Text file busy"). Written by a child that
/// has ended, the script is open for writing nowhere when this returns.
pub fn write_script(path: &Path, content: &str) {
    let status = Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$1" > "$2" && chmod 755 "$2""#, "sh"])
        .arg(content)
        .arg(path)
        .status()
        .expect("sh runs");
    assert!(status.success(), "the script is written: {status}");
}
