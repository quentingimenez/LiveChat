//! A small, bounded log in `%ProgramData%\LiveChat\MicApo\apo.log`.
//!
//! Lifecycle events only (creation, format, lock, section): never called on
//! the real-time path. The setup helper creates the folder with write access
//! for LocalService (audiodg) and read-only access for users, so nobody else
//! can plant a file or a link there. Without the folder nothing is written.

/// Size at which the log moves to `apo.old.log` and starts over.
pub const MAX_LOG_BYTES: u64 = 1 << 20;

/// True when a log of `len` bytes must start over.
pub fn needs_rotation(len: u64) -> bool {
    len >= MAX_LOG_BYTES
}

/// One line: `[unix ms] pid=<pid> <message>`.
pub fn line(unix_ms: u128, pid: u32, message: &str) -> String {
    format!("[{unix_ms}] pid={pid} {message}")
}

/// Appends one line; errors are ignored (a log must never break audio).
#[cfg(windows)]
pub(crate) fn log(message: &str) {
    use lc_mic_ring::install::DATA_DIR;

    if let Some(base) = std::env::var_os("ProgramData") {
        append(&std::path::PathBuf::from(base).join(DATA_DIR), message);
    }
}

/// Appends one line to the log in `dir`, only when `dir` exists (the log
/// never creates the protected folder), moving a full log aside first.
#[cfg(windows)]
fn append(dir: &std::path::Path, message: &str) {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    use lc_mic_ring::install::APO_LOG;

    if !dir.is_dir() {
        return;
    }
    let path = dir.join(APO_LOG);
    if fs::metadata(&path).is_ok_and(|meta| needs_rotation(meta.len())) {
        drop(fs::rename(&path, dir.join(OLD_LOG)));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        drop(writeln!(file, "{}", line(now, std::process::id(), message)));
    }
}

/// Name of the previous log.
#[cfg(windows)]
const OLD_LOG: &str = "apo.old.log";

// Two attributes, not `all(test, windows)`: cargo-mutants skips a module
// marked `#[cfg(test)]` only.
#[cfg(test)]
#[cfg(windows)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::fs;

    use lc_mic_ring::install::APO_LOG;

    use super::{append, MAX_LOG_BYTES, OLD_LOG};

    fn lines(path: &std::path::Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn the_log_is_written_only_in_a_folder_that_exists() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        append(&missing, "lost");
        assert!(!missing.exists(), "the log created its folder");

        append(root.path(), "created");
        append(root.path(), "locked");
        let written = lines(&root.path().join(APO_LOG));
        let tag = format!(" pid={} ", std::process::id());
        assert_eq!(written.len(), 2, "{written:?}");
        assert!(written[0].starts_with('[') && written[0].contains(&tag));
        assert!(written[0].ends_with("created") && written[1].ends_with("locked"));
    }

    #[test]
    fn a_full_log_moves_aside_and_starts_over() {
        let root = tempfile::tempdir().unwrap();
        let full = vec![b'x'; usize::try_from(MAX_LOG_BYTES).unwrap()];
        fs::write(root.path().join(APO_LOG), &full).unwrap();
        append(root.path(), "after");
        let old = fs::metadata(root.path().join(OLD_LOG)).unwrap();
        assert_eq!(old.len(), MAX_LOG_BYTES);
        assert_eq!(lines(&root.path().join(APO_LOG)).len(), 1);
    }
}
