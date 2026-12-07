//! The `lc-mic-setup` executable itself, as the overlay and the uninstaller
//! run it: its exit code is the whole answer of an elevated run, and
//! `status` (no elevation) prints what the overlay reads back.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::{Command, Output};

use lc_mic_setup::cli::{Exit, USAGE};

fn helper(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lc-mic-setup"))
        .args(args)
        .output()
        .unwrap()
}

fn exit(output: &Output) -> Option<Exit> {
    output.status.code().and_then(Exit::from_code)
}

#[test]
fn a_bad_command_line_exits_with_the_usage() {
    for args in [
        &[][..],
        &["install"],
        &["status", "--extra"],
        &["format", "C:"],
    ] {
        let output = helper(args);
        assert_eq!(exit(&output), Some(Exit::Usage), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(USAGE.trim()), "{args:?}: {stderr}");
    }
}

/// Reads this PC's state without changing anything: whatever is installed,
/// the text parses and the exit code says whether something is there.
#[cfg(windows)]
#[test]
fn status_prints_the_state_and_exits_by_presence() {
    use lc_mic_setup::status::Status;

    let output = helper(&["status"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let status = Status::parse(&stdout).unwrap_or_else(|| panic!("unreadable status: {stdout}"));
    assert_eq!(status.bundled_version, lc_mic_ring::install::APO_VERSION);
    let expected = if status.present() {
        Exit::Ok
    } else {
        Exit::NotInstalled
    };
    assert_eq!(exit(&output), Some(expected), "{stdout}");
}

#[cfg(not(windows))]
#[test]
fn other_systems_are_refused() {
    let output = helper(&["status"]);
    assert_eq!(exit(&output), Some(Exit::Usage));
    assert!(String::from_utf8_lossy(&output.stderr).contains("only runs on Windows"));
}
