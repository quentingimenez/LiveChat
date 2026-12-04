//! Durable log file of the overlay shell and of its two pages.
//!
//! The release build has no console: without a file, nothing survives an
//! incident on a member's PC. [`layer`] writes the shell's `tracing` events
//! here, and the pages report their errors through `overlay_log` and
//! `overlay_report_error` ([`LogHandle::page_report`]).
//!
//! Rules enforced here, each one covered by a test:
//! - bounded size: no file ever exceeds its byte limit and only
//!   [`KEPT_ARCHIVES`] older files are kept ([`RotatingFile`]);
//! - nothing secret reaches the disk: every line goes through [`sanitize`];
//! - one event is one line: control characters never reach the file;
//! - a page cannot flood the file: [`PageBudget`];
//! - logging never stops the app: an I/O error drops the line and the next
//!   line tries again.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;
use time::format_description::BorrowedFormatItem;
use time::macros::format_description;
use time::OffsetDateTime;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::{Filtered, Targets};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

/// Name of the file being written.
pub const LOG_FILE_NAME: &str = "overlay.log";
/// Size limit of each file. With [`KEPT_ARCHIVES`], the folder never holds
/// more than 3 MiB.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Older files kept next to the active one: `overlay.1.log` (most recent) to
/// `overlay.2.log`.
pub const KEPT_ARCHIVES: u32 = 2;
/// Length limit of the text of one line, in characters.
pub const MAX_LINE_CHARS: usize = 4_000;
/// Length limit of a message sent by a page, in characters.
pub const MAX_PAGE_MESSAGE_CHARS: usize = 2_000;
/// Lines a page may write in a burst.
pub const PAGE_BURST: u32 = 30;
/// Time a page waits to earn one more line once its burst is spent.
pub const PAGE_REFILL: Duration = Duration::from_secs(10);
/// Folder of the installed app, under `%LOCALAPPDATA%\<identifier>`.
pub const LOG_DIR_NAME: &str = "logs";
/// Folder of a debug build: it shares the identifier of the stable app.
pub const DEV_LOG_DIR_NAME: &str = "logs-dev";

/// Targets of the shell's own code: their `info` lines tell the playback
/// story (connection, play, stop). Other crates only log from `warn`.
const SHELL_TARGET: &str = "lc_overlay";
const SHELL_SOURCE: &str = "shell";
const REDACTED: &str = "***";
const MAX_LABEL_CHARS: usize = 64;
const DEFAULT_PAGE_CODE: &str = "page_log";

const TIMESTAMP: &[BorrowedFormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");

/// Folder of the log files of this product.
///
/// An isolated instance (`LIVECHAT_CONFIG_PATH`) keeps its log next to its
/// configuration. Otherwise the folder sits under the Tauri identifier, which
/// differs between the stable app (`com.livechat`) and the beta
/// (`com.livechat.next`), next to the WebView data of the same product. A
/// debug build uses the stable identifier, hence its own folder name.
pub fn resolve_log_dir(
    config_override: Option<&Path>,
    local_appdata: Option<&Path>,
    temp_dir: &Path,
    identifier: &str,
    dev_build: bool,
) -> PathBuf {
    if let Some(config_dir) = config_override.and_then(Path::parent) {
        return config_dir.join(LOG_DIR_NAME);
    }
    let folder = if dev_build {
        DEV_LOG_DIR_NAME
    } else {
        LOG_DIR_NAME
    };
    local_appdata
        .unwrap_or(temp_dir)
        .join(identifier)
        .join(folder)
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// [`resolve_log_dir`] for the running process.
pub fn log_dir_from_env(identifier: &str) -> PathBuf {
    resolve_log_dir(
        env_path(crate::config::CONFIG_PATH_ENV).as_deref(),
        env_path("LOCALAPPDATA").as_deref(),
        &std::env::temp_dir(),
        identifier,
        cfg!(debug_assertions),
    )
}

/// Opens the log folder in the file manager (tray entry).
pub fn open_folder(dir: &Path) -> io::Result<()> {
    let opener = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    fs::create_dir_all(dir)?;
    Command::new(opener).arg(dir).spawn().map(|_child| ())
}

/// `line` followed by a line feed, cut on a character boundary so that the
/// record never exceeds `max_bytes`.
fn fit_record(line: &str, max_bytes: u64) -> String {
    let room = usize::try_from(max_bytes.saturating_sub(1)).unwrap_or(usize::MAX);
    let mut end = line.len().min(room);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let mut record = String::with_capacity(end + 1);
    record.push_str(&line[..end]);
    record.push('\n');
    record
}

/// Size-bounded log file: `overlay.log`, then `overlay.1.log` …
/// `overlay.<kept>.log` from the most recent to the oldest.
struct RotatingFile {
    dir: PathBuf,
    max_bytes: u64,
    /// Number of older files kept, at least one.
    kept: u32,
    file: Option<File>,
}

impl RotatingFile {
    fn new(dir: PathBuf, max_bytes: u64, kept: u32) -> Self {
        Self {
            dir,
            max_bytes,
            kept,
            file: None,
        }
    }

    fn active_path(&self) -> PathBuf {
        self.dir.join(LOG_FILE_NAME)
    }

    fn archive_path(&self, index: u32) -> PathBuf {
        self.dir.join(format!("overlay.{index}.log"))
    }

    /// Appends one line. An I/O error (missing rights, full disk, folder
    /// removed) drops the line, and the next one opens the file again.
    fn write_line(&mut self, line: &str) {
        if self.try_write(line).is_err() {
            self.file = None;
        }
    }

    fn try_write(&mut self, line: &str) -> io::Result<()> {
        let record = fit_record(line, self.max_bytes);
        // The size is read from the disk each time: another process (a second
        // instance about to quit) may have written to the same file.
        let size = self.opened()?.metadata()?.len();
        if size.saturating_add(record.len() as u64) > self.max_bytes {
            self.rotate()?;
        }
        self.opened()?.write_all(record.as_bytes())
    }

    fn opened(&mut self) -> io::Result<&mut File> {
        match self.file {
            Some(ref mut file) => Ok(file),
            None => {
                fs::create_dir_all(&self.dir)?;
                let file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.active_path())?;
                Ok(self.file.insert(file))
            }
        }
    }

    /// Starts a new active file: each file takes the place of the next older
    /// one, and the oldest is overwritten. An older file that cannot move
    /// (locked, or replaced by a folder) is left behind. When the active file
    /// itself cannot move, it is emptied instead: the size limit holds either
    /// way.
    fn rotate(&mut self) -> io::Result<()> {
        // Windows does not rename a file that is still open here.
        self.file = None;
        for index in (1..self.kept).rev() {
            fs::rename(self.archive_path(index), self.archive_path(index + 1)).ok();
        }
        if fs::rename(self.active_path(), self.archive_path(1)).is_err() {
            File::create(self.active_path())?;
        }
        Ok(())
    }
}

fn is_url_end(character: char) -> bool {
    character.is_whitespace() || character.is_control() || matches!(character, '"' | '<' | '>')
}

/// Removes what a URL may carry as a secret: its user and password, its query
/// (signed media URLs, tokens) and its fragment. Host and path are kept.
fn redact_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_end) = rest.find("://") {
        let (before, after) = rest.split_at(scheme_end + 3);
        out.push_str(before);
        let (url, tail) = after.split_at(after.find(is_url_end).unwrap_or(after.len()));
        let (location, secret) = url.split_at(url.find(['?', '#']).unwrap_or(url.len()));
        let (authority, path) = location.split_at(location.find('/').unwrap_or(location.len()));
        match authority.rfind('@') {
            Some(at) => {
                out.push_str(REDACTED);
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        out.push_str(path);
        if let Some(mark) = secret.chars().next() {
            out.push(mark);
            out.push_str(REDACTED);
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn is_key_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '-')
}

fn is_value_end(character: char) -> bool {
    character.is_whitespace() || matches!(character, ',' | ';' | '&' | '"' | '\'' | ')' | ']' | '}')
}

/// Names whose value is a secret whatever the separator.
fn is_secret_key(lowercase_key: &str) -> bool {
    lowercase_key == "sig"
        || [
            "token",
            "secret",
            "password",
            "authorization",
            "cookie",
            "signature",
        ]
        .iter()
        .any(|marker| lowercase_key.contains(marker))
}

/// Scheme of an `Authorization` header: the secret is the word after it.
fn is_auth_scheme(word: &str) -> bool {
    word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic")
}

/// Values that say whether a secret exists, not the secret itself.
fn is_harmless_value(value: &str) -> bool {
    matches!(
        value,
        "true" | "false" | "yes" | "no" | "null" | "None" | REDACTED
    ) || is_auth_scheme(value)
}

/// Position in `tail` of the secret that follows the word `key`, if any:
/// `token=…`, `"clientToken":"…"`, `Bearer …`, and `code: …` (a pairing code
/// in a dumped payload; `code=…` is an error or close code and is kept).
fn secret_after(key: &str, tail: &str) -> Option<(usize, usize)> {
    let key = key.to_ascii_lowercase();
    let value = if is_auth_scheme(&key) {
        let value = tail.trim_start();
        if value.len() == tail.len() {
            return None;
        }
        value
    } else {
        let after_key = tail.strip_prefix(['"', '\'']).unwrap_or(tail).trim_start();
        let secret = match after_key.chars().next()? {
            '=' => is_secret_key(&key),
            ':' => is_secret_key(&key) || key == "code",
            _ => false,
        };
        if !secret {
            return None;
        }
        after_key[1..].trim_start()
    };
    let (value, end_of_value) = match value.chars().next()? {
        quote @ ('"' | '\'') => {
            let quoted = &value[1..];
            (quoted, quoted.find(quote).unwrap_or(quoted.len()))
        }
        _ => (value, value.find(is_value_end).unwrap_or(value.len())),
    };
    let start = tail.len() - value.len();
    if end_of_value == 0 || is_harmless_value(&value[..end_of_value]) {
        return None;
    }
    Some((start, start + end_of_value))
}

/// Replaces the value of every secret-looking `key=value` pair.
fn redact_values(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(is_key_char) {
        let key_end = rest[start..]
            .find(|character| !is_key_char(character))
            .map_or(rest.len(), |length| start + length);
        let (head, tail) = rest.split_at(key_end);
        out.push_str(head);
        rest = tail;
        if let Some((from, to)) = secret_after(&head[start..], tail) {
            out.push_str(&tail[..from]);
            out.push_str(REDACTED);
            rest = &tail[to..];
        }
    }
    out.push_str(rest);
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// Makes any text safe to write as part of one log line: bounded length, no
/// secret, and no character that could start a new line.
pub fn sanitize(text: &str, max_chars: usize) -> String {
    let bounded = truncate_chars(text, max_chars);
    let redacted = redact_values(&redact_urls(&bounded));
    let mut line = String::with_capacity(redacted.len());
    for character in redacted.chars() {
        match character {
            '\n' => line.push_str("\\n"),
            '\u{2028}' | '\u{2029}' => line.push(' '),
            other if other.is_control() => line.push(' '),
            other => line.push(other),
        }
    }
    line
}

fn format_line(now: OffsetDateTime, level: &str, source: &str, body: &str) -> String {
    let stamp = now.format(TIMESTAMP).unwrap_or_default();
    format!("{stamp} {level:<5} [{source}] {body}")
}

/// Token bucket of one page: [`PAGE_BURST`] lines at once, then one line per
/// [`PAGE_REFILL`].
#[derive(Debug)]
struct PageBudget {
    lines: u32,
    refilled_at: Instant,
    dropped: u64,
}

impl PageBudget {
    fn new(now: Instant) -> Self {
        Self {
            lines: PAGE_BURST,
            refilled_at: now,
            dropped: 0,
        }
    }

    /// `None` when the line is refused, otherwise the number of lines refused
    /// since the last accepted one.
    fn admit(&mut self, now: Instant) -> Option<u64> {
        let waited = now.saturating_duration_since(self.refilled_at);
        let earned = u32::try_from(waited.as_nanos() / PAGE_REFILL.as_nanos()).unwrap_or(u32::MAX);
        if earned > 0 {
            self.lines = self.lines.saturating_add(earned).min(PAGE_BURST);
            self.refilled_at = now;
        }
        if self.lines == 0 {
            self.dropped += 1;
            return None;
        }
        self.lines -= 1;
        Some(std::mem::take(&mut self.dropped))
    }
}

/// Level of a line reported by a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageLevel {
    Warn,
    Error,
}

impl PageLevel {
    fn label(self) -> &'static str {
        match self {
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// Short identifier coming from a page (error code, job id): only characters
/// that cannot be mistaken for another field of the line.
fn page_label(value: Option<&str>) -> Option<String> {
    let label = value?
        .chars()
        .filter(|character| is_key_char(*character) || matches!(character, '.' | ':'))
        .take(MAX_LABEL_CHARS)
        .collect::<String>();
    (!label.is_empty()).then_some(label)
}

/// One line reported by a page, already bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageReport {
    pub level: PageLevel,
    pub code: String,
    pub job_id: Option<String>,
    pub message: String,
}

impl PageReport {
    pub fn new(level: PageLevel, code: Option<&str>, job_id: Option<&str>, message: &str) -> Self {
        Self {
            level,
            code: page_label(code).unwrap_or_else(|| DEFAULT_PAGE_CODE.to_string()),
            job_id: page_label(job_id),
            message: truncate_chars(message.trim(), MAX_PAGE_MESSAGE_CHARS),
        }
    }

    /// Reads the payload of `overlay_log`: `{ level, code, jobId, message }`.
    /// Anything missing or of the wrong type is ignored, never refused.
    pub fn from_payload(payload: &Value) -> Self {
        let text = |key: &str| payload.get(key).and_then(Value::as_str);
        let level = match text("level") {
            Some("error") => PageLevel::Error,
            _ => PageLevel::Warn,
        };
        Self::new(
            level,
            text("code"),
            text("jobId"),
            text("message").unwrap_or_default(),
        )
    }

    fn body(&self) -> String {
        match &self.job_id {
            Some(job_id) => format!("{} jobId={job_id}: {}", self.code, self.message),
            None => format!("{}: {}", self.code, self.message),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

struct Shared {
    dir: PathBuf,
    file: Mutex<RotatingFile>,
    pages: Mutex<BTreeMap<String, PageBudget>>,
}

/// The log of the running app, shared by the `tracing` layer and the commands.
#[derive(Clone)]
pub struct LogHandle {
    shared: Arc<Shared>,
}

impl LogHandle {
    /// Nothing is created here: the folder and the file appear with the first
    /// line, so a folder that cannot be written never fails the startup.
    pub fn open(dir: PathBuf) -> Self {
        Self::with_limits(dir, MAX_FILE_BYTES, KEPT_ARCHIVES)
    }

    fn with_limits(dir: PathBuf, max_bytes: u64, kept: u32) -> Self {
        Self {
            shared: Arc::new(Shared {
                file: Mutex::new(RotatingFile::new(dir.clone(), max_bytes, kept)),
                pages: Mutex::new(BTreeMap::new()),
                dir,
            }),
        }
    }

    /// Folder holding the log files.
    pub fn dir(&self) -> &Path {
        &self.shared.dir
    }

    fn write(&self, level: &str, source: &str, body: &str) {
        let line = format_line(
            OffsetDateTime::now_utc(),
            level,
            source,
            &sanitize(body, MAX_LINE_CHARS),
        );
        lock(&self.shared.file).write_line(&line);
    }

    /// Writes a line reported by the page of `window` (a window label of the
    /// IPC allow-list, never a text chosen by the page), within its budget.
    pub fn page_report(&self, window: &str, report: &PageReport, now: Instant) {
        let admitted = lock(&self.shared.pages)
            .entry(window.to_string())
            .or_insert_with(|| PageBudget::new(now))
            .admit(now);
        let Some(dropped) = admitted else {
            return;
        };
        if dropped > 0 {
            self.write(
                PageLevel::Warn.label(),
                window,
                &format!("{dropped} lignes de cette page ignorées (limite de débit)"),
            );
        }
        self.write(report.level.label(), window, &report.body());
    }
}

/// Text of a `tracing` event: its message, then its fields as `name=value`.
#[derive(Default)]
struct EventText {
    message: String,
    fields: String,
}

impl EventText {
    fn push(&mut self, field: &Field, value: &str) {
        // An event relayed from the `log` crate carries its origin in fields;
        // only its target is worth a place on the line.
        let name = match field.name() {
            // The text of the event, and any field that shares its name.
            "message" => {
                if !self.message.is_empty() {
                    self.message.push(' ');
                }
                return self.message.push_str(value);
            }
            "log.target" => "target",
            relayed if relayed.starts_with("log.") => return,
            name => name,
        };
        self.fields.push(' ');
        self.fields.push_str(name);
        self.fields.push('=');
        self.fields.push_str(value);
    }
}

impl Visit for EventText {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field, value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.push(field, &format!("{value:?}"));
    }
}

/// `tracing` layer writing the events to the log file.
pub struct FileLayer {
    log: LogHandle,
}

impl<S: Subscriber> Layer<S> for FileLayer {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let metadata = event.metadata();
        let mut text = EventText::default();
        event.record(&mut text);
        self.log.write(
            metadata.level().as_str(),
            SHELL_SOURCE,
            &format!("{}: {}{}", metadata.target(), text.message, text.fields),
        );
    }
}

/// The file layer with its own filter, independent from the console one:
/// `info` and above for the shell, `warn` and above for the other crates.
pub fn layer<S>(log: LogHandle) -> Filtered<FileLayer, Targets, S>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    FileLayer { log }.with_filter(
        Targets::new()
            .with_default(Level::WARN)
            .with_target(SHELL_TARGET, Level::INFO),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt as _;

    const SMALL: u64 = 200;

    fn names(dir: &Path) -> Vec<String> {
        let mut names = fs::read_dir(dir)
            .expect("log folder")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    fn read(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(name)).expect("log file")
    }

    fn size(dir: &Path, name: &str) -> u64 {
        fs::metadata(dir.join(name)).expect("log file").len()
    }

    /// What the log wrote, without the timestamp of each line.
    fn bodies(dir: &Path) -> Vec<String> {
        read(dir, LOG_FILE_NAME)
            .lines()
            .map(|line| line.split_once(' ').expect("timestamp").1.to_string())
            .collect()
    }

    fn report(message: &str) -> PageReport {
        PageReport::new(PageLevel::Error, Some("test_code"), None, message)
    }

    #[test]
    fn a_long_run_never_exceeds_the_size_limit() {
        let folder = tempfile::tempdir().expect("tempdir");
        let mut log = RotatingFile::new(folder.path().to_path_buf(), SMALL, 2);
        for index in 0..500 {
            log.write_line(&format!("line {index:04} {}", "x".repeat(index % 40)));
            for name in names(folder.path()) {
                assert!(
                    size(folder.path(), &name) <= SMALL,
                    "{name} at line {index}"
                );
            }
        }
        assert_eq!(
            names(folder.path()),
            ["overlay.1.log", "overlay.2.log", "overlay.log"]
        );
        let last = format!("line 0499 {}\n", "x".repeat(19));
        assert!(read(folder.path(), LOG_FILE_NAME).ends_with(&last));
    }

    #[test]
    fn rotation_keeps_the_most_recent_lines_in_order() {
        let folder = tempfile::tempdir().expect("tempdir");
        // Each record is 10 bytes: two fit in a file of 20 bytes.
        let mut log = RotatingFile::new(folder.path().to_path_buf(), 20, 2);
        for index in 0..7 {
            log.write_line(&format!("line-{index:04}"));
        }
        assert_eq!(
            read(folder.path(), "overlay.2.log"),
            "line-0002\nline-0003\n"
        );
        assert_eq!(
            read(folder.path(), "overlay.1.log"),
            "line-0004\nline-0005\n"
        );
        assert_eq!(read(folder.path(), LOG_FILE_NAME), "line-0006\n");
    }

    #[test]
    fn a_file_is_filled_up_to_its_limit_before_rotating() {
        let folder = tempfile::tempdir().expect("tempdir");
        let mut log = RotatingFile::new(folder.path().to_path_buf(), 20, 1);
        log.write_line("123456789");
        log.write_line("123456789");
        assert_eq!(names(folder.path()), ["overlay.log"]);
        assert_eq!(size(folder.path(), LOG_FILE_NAME), 20);
        log.write_line("x");
        assert_eq!(names(folder.path()), ["overlay.1.log", "overlay.log"]);
        assert_eq!(read(folder.path(), LOG_FILE_NAME), "x\n");
    }

    #[test]
    fn a_line_longer_than_a_file_is_cut_to_fit() {
        let folder = tempfile::tempdir().expect("tempdir");
        let mut log = RotatingFile::new(folder.path().to_path_buf(), 10, 1);
        log.write_line("é".repeat(30).as_str());
        // Nine bytes of room: four two-byte characters, never half of one.
        assert_eq!(read(folder.path(), LOG_FILE_NAME), "éééé\n");
        log.write_line("abcdefghijklmnop");
        assert_eq!(read(folder.path(), LOG_FILE_NAME), "abcdefghi\n");
        assert_eq!(read(folder.path(), "overlay.1.log"), "éééé\n");
    }

    #[test]
    fn a_restart_appends_to_the_existing_file() {
        let folder = tempfile::tempdir().expect("tempdir");
        RotatingFile::new(folder.path().to_path_buf(), SMALL, 2).write_line("before");
        RotatingFile::new(folder.path().to_path_buf(), SMALL, 2).write_line("after");
        assert_eq!(read(folder.path(), LOG_FILE_NAME), "before\nafter\n");
    }

    #[test]
    fn lines_written_by_another_process_count_in_the_limit() {
        let folder = tempfile::tempdir().expect("tempdir");
        let mut log = RotatingFile::new(folder.path().to_path_buf(), 20, 1);
        log.write_line("mine");
        let mut other = OpenOptions::new()
            .append(true)
            .open(folder.path().join(LOG_FILE_NAME))
            .expect("second handle");
        other.write_all(b"0123456789\n").expect("foreign line");
        drop(other);
        log.write_line("mine");
        assert_eq!(read(folder.path(), "overlay.1.log"), "mine\n0123456789\n");
        assert_eq!(read(folder.path(), LOG_FILE_NAME), "mine\n");
    }

    #[test]
    fn a_blocked_rotation_empties_the_active_file_instead_of_growing() {
        let folder = tempfile::tempdir().expect("tempdir");
        // The active file cannot become `overlay.1.log`: a folder with content
        // sits there.
        let blocker = folder.path().join("overlay.1.log");
        fs::create_dir(&blocker).expect("blocker");
        fs::write(blocker.join("keep"), b"x").expect("blocker content");
        let mut log = RotatingFile::new(folder.path().to_path_buf(), 20, 1);
        for index in 0..9 {
            log.write_line(&format!("line-{index:04}"));
            assert!(size(folder.path(), LOG_FILE_NAME) <= 20);
        }
        assert_eq!(read(folder.path(), LOG_FILE_NAME), "line-0008\n");
        assert_eq!(fs::read(blocker.join("keep")).expect("blocker"), b"x");
    }

    #[test]
    fn an_older_file_that_cannot_move_does_not_stop_the_rotation() {
        let folder = tempfile::tempdir().expect("tempdir");
        // `overlay.1.log` cannot become `overlay.2.log`: a folder with content
        // sits there.
        let blocker = folder.path().join("overlay.2.log");
        fs::create_dir(&blocker).expect("blocker");
        fs::write(blocker.join("keep"), b"x").expect("blocker content");
        let mut log = RotatingFile::new(folder.path().to_path_buf(), 20, 2);
        for index in 0..9 {
            log.write_line(&format!("line-{index:04}"));
            assert!(size(folder.path(), LOG_FILE_NAME) <= 20);
        }
        assert_eq!(read(folder.path(), LOG_FILE_NAME), "line-0008\n");
        assert_eq!(
            read(folder.path(), "overlay.1.log"),
            "line-0006\nline-0007\n"
        );
        assert_eq!(fs::read(blocker.join("keep")).expect("blocker"), b"x");
    }

    #[test]
    fn a_folder_that_cannot_be_created_drops_the_lines_then_recovers() {
        let folder = tempfile::tempdir().expect("tempdir");
        // A file sits where the log folder should be.
        let dir = folder.path().join("logs");
        fs::write(&dir, b"not a folder").expect("blocker");
        let log = LogHandle::open(dir.clone());
        assert_eq!(log.dir(), dir);
        log.write("INFO", SHELL_SOURCE, "lost");
        log.page_report("overlay", &report("lost too"), Instant::now());
        assert_eq!(fs::read(&dir).expect("blocker"), b"not a folder");

        fs::remove_file(&dir).expect("unblock");
        log.write("INFO", SHELL_SOURCE, "kept");
        assert_eq!(bodies(&dir), ["INFO  [shell] kept"]);
    }

    #[test]
    fn the_default_limits_bound_the_folder_to_three_mebibytes() {
        assert_eq!(
            MAX_FILE_BYTES * u64::from(KEPT_ARCHIVES + 1),
            3 * 1024 * 1024
        );
        // A line always fits in a file, whatever its characters.
        const { assert!((MAX_LINE_CHARS as u64) * 8 < MAX_FILE_BYTES) };
        const { assert!(MAX_PAGE_MESSAGE_CHARS < MAX_LINE_CHARS) };
    }

    #[test]
    fn the_opened_log_uses_the_default_limits() {
        let folder = tempfile::tempdir().expect("tempdir");
        let log = LogHandle::open(folder.path().to_path_buf());
        let file = lock(&log.shared.file);
        assert_eq!(file.max_bytes, MAX_FILE_BYTES);
        assert_eq!(file.kept, KEPT_ARCHIVES);
    }

    #[test]
    fn a_line_break_cannot_forge_a_second_line() {
        let forged = "boom\n2026-12-04T10:00:00.000Z ERROR [shell] forged\r\nagain\u{2028}x\u{2029}y\u{85}z\ttab\u{0}";
        assert_eq!(
            sanitize(forged, 200),
            "boom\\n2026-12-04T10:00:00.000Z ERROR [shell] forged \\nagain x y z tab "
        );
        let folder = tempfile::tempdir().expect("tempdir");
        let log = LogHandle::open(folder.path().to_path_buf());
        log.page_report("overlay", &report(forged), Instant::now());
        assert_eq!(read(folder.path(), LOG_FILE_NAME).lines().count(), 1);
    }

    #[test]
    fn text_is_cut_at_the_character_limit() {
        assert_eq!(sanitize("abcdef", 6), "abcdef");
        assert_eq!(sanitize("abcdefg", 6), "abcdef…");
        assert_eq!(sanitize("ééééé", 2), "éé…");
        assert_eq!(sanitize("", 0), "");
    }

    #[test]
    fn a_signed_media_url_loses_its_signature() {
        assert_eq!(
            sanitize(
                "stalled url=https://api.example.test/overlay/media/a1?clientId=c1&exp=1790000000&sig=deadbeef next",
                500
            ),
            "stalled url=https://api.example.test/overlay/media/a1?*** next"
        );
        assert_eq!(
            sanitize("wss://user:hunter2@host.test/ws#frag=1", 500),
            "wss://***@host.test/ws#***"
        );
        // The query is cut even without a path, and up to the end of the URL.
        assert_eq!(
            sanitize("<https://host.test?a=(1)&sig=s3cr3t,x;y>", 500),
            "<https://host.test?***>"
        );
        assert_eq!(
            sanitize("\"http://a.test/p?q=1\" http://b.test/p/@x", 500),
            "\"http://a.test/p?***\" http://b.test/p/@x"
        );
        // A URL without secret is kept whole, as is a text without URL.
        assert_eq!(
            sanitize("TypeError [http://tauri.localhost/overlay.js:370]", 500),
            "TypeError [http://tauri.localhost/overlay.js:370]"
        );
        assert_eq!(sanitize("ratio 4:3 ok", 500), "ratio 4:3 ok");
    }

    #[test]
    fn tokens_and_codes_are_replaced_whatever_the_notation() {
        for (text, expected) in [
            ("clientToken=abc123 after", "clientToken=*** after"),
            ("client_token = abc123,next", "client_token = ***,next"),
            ("x-secret-key: abc123;", "x-secret-key: ***;"),
            (
                "{\"clientToken\":\"abc 123\",\"a\":1}",
                "{\"clientToken\":\"***\",\"a\":1}",
            ),
            ("{'password': 'p w'}", "{'password': '***'}"),
            ("token=\"unterminated", "token=\"***"),
            (
                "Authorization: Bearer abc.def-123",
                "Authorization: Bearer ***",
            ),
            ("authorization=BEARER abc", "authorization=BEARER ***"),
            (
                "Authorization: Basic dXNlcjpwYXNz",
                "Authorization: Basic ***",
            ),
            ("header bearer   abc123)", "header bearer   ***)"),
            ("Cookie=sid", "Cookie=***"),
            ("sig=deadbeef&signature=cafe", "sig=***&signature=***"),
            ("{\"code\":\"AB12CD34\"}", "{\"code\":\"***\"}"),
            (
                "PairingRequest { code: \"AB12CD34\" }",
                "PairingRequest { code: \"***\" }",
            ),
        ] {
            assert_eq!(sanitize(text, 500), expected, "{text}");
        }
    }

    #[test]
    fn harmless_words_and_values_are_kept() {
        for text in [
            "code=4402 reason=revoked",
            "code=renderer_uncaught_error",
            "tokenPresent=yes has_token=true token=null secret=None password=false cookie=no",
            "token invalide : reconnexion",
            "signal=abc design=x sigma=1",
            "bearer",
            "bearerabc def",
            "token=",
            "token",
            "token=***",
            "le code",
        ] {
            assert_eq!(sanitize(text, 500), text, "{text}");
        }
    }

    #[test]
    fn a_secret_cut_by_the_length_limit_is_still_removed() {
        let text = format!("{} sig=deadbeefdeadbeef", "x".repeat(10));
        assert_eq!(sanitize(&text, 19), "xxxxxxxxxx sig=***");
        let url = "https://host.test/p?sig=deadbeefdeadbeef";
        assert_eq!(sanitize(url, 28), "https://host.test/p?***");
    }

    #[test]
    fn a_line_has_a_utc_timestamp_a_level_and_a_source() {
        let now = time::macros::datetime!(2026-12-04 09:05:03.0425 UTC);
        assert_eq!(
            format_line(now, "WARN", "overlay", "body"),
            "2026-12-04T09:05:03.042Z WARN  [overlay] body"
        );
        assert_eq!(
            format_line(now, "ERROR", "shell", "x"),
            "2026-12-04T09:05:03.042Z ERROR [shell] x"
        );
    }

    #[test]
    fn a_page_spends_its_burst_then_waits_for_each_line() {
        let start = Instant::now();
        let mut budget = PageBudget::new(start);
        for _ in 0..PAGE_BURST {
            assert_eq!(budget.admit(start), Some(0));
        }
        assert_eq!(budget.admit(start), None);
        assert_eq!(
            budget.admit(start + PAGE_REFILL - Duration::from_millis(1)),
            None
        );
        // One period later: one line, which reports the two refused ones.
        assert_eq!(budget.admit(start + PAGE_REFILL), Some(2));
        assert_eq!(budget.admit(start + PAGE_REFILL), None);
        // The count of refused lines starts again after each accepted line.
        assert_eq!(budget.admit(start + PAGE_REFILL * 2), Some(1));
        assert_eq!(budget.admit(start + PAGE_REFILL * 4), Some(0));
        assert_eq!(budget.admit(start + PAGE_REFILL * 4), Some(0));
        assert_eq!(budget.admit(start + PAGE_REFILL * 4), None);
    }

    #[test]
    fn a_long_silence_never_gives_more_than_the_burst() {
        let start = Instant::now();
        let mut budget = PageBudget::new(start);
        let later = start + PAGE_REFILL * (PAGE_BURST * 10);
        for _ in 0..PAGE_BURST {
            assert_eq!(budget.admit(later), Some(0));
        }
        assert_eq!(budget.admit(later), None);
        // A clock that goes back earns nothing and does not panic.
        assert_eq!(budget.admit(start), None);
    }

    #[test]
    fn a_flooding_page_is_cut_and_the_other_page_keeps_its_budget() {
        let folder = tempfile::tempdir().expect("tempdir");
        let log = LogHandle::open(folder.path().to_path_buf());
        let start = Instant::now();
        for index in 0..1_000 {
            log.page_report("overlay", &report(&format!("flood {index}")), start);
        }
        log.page_report("board", &report("from the board"), start);
        let lines = bodies(folder.path());
        assert_eq!(lines.len(), PAGE_BURST as usize + 1);
        assert_eq!(lines[0], "ERROR [overlay] test_code: flood 0");
        assert_eq!(lines[29], "ERROR [overlay] test_code: flood 29");
        assert_eq!(lines[30], "ERROR [board] test_code: from the board");

        log.page_report("overlay", &report("back"), start + PAGE_REFILL);
        let lines = bodies(folder.path());
        assert_eq!(
            lines[31],
            "WARN  [overlay] 970 lignes de cette page ignorées (limite de débit)"
        );
        assert_eq!(lines[32], "ERROR [overlay] test_code: back");
        assert_eq!(lines.len(), 33);
    }

    #[test]
    fn a_page_line_names_its_window_its_code_and_its_job() {
        let folder = tempfile::tempdir().expect("tempdir");
        let log = LogHandle::open(folder.path().to_path_buf());
        let now = Instant::now();
        log.page_report(
            "overlay",
            &PageReport::new(
                PageLevel::Warn,
                Some("media_stalled"),
                Some("job-1"),
                " late ",
            ),
            now,
        );
        log.page_report(
            "board",
            &PageReport::new(PageLevel::Error, None, None, "no code"),
            now,
        );
        assert_eq!(
            bodies(folder.path()),
            [
                "WARN  [overlay] media_stalled jobId=job-1: late",
                "ERROR [board] page_log: no code",
            ]
        );
        let line = read(folder.path(), LOG_FILE_NAME);
        let stamp = line.split(' ').next().expect("timestamp");
        assert_eq!(stamp.len(), "2026-12-04T09:05:03.042Z".len());
        assert!(stamp.ends_with('Z'));
    }

    #[test]
    fn page_fields_are_bounded_and_cannot_imitate_another_field() {
        let long = "m".repeat(MAX_PAGE_MESSAGE_CHARS + 50);
        let report = PageReport::new(
            PageLevel::Error,
            Some("co de]\n[shell] x=1"),
            Some(&format!("job 1: {}", "j".repeat(100))),
            &long,
        );
        assert_eq!(report.code, "codeshellx1");
        let job_id = report.job_id.expect("job id");
        assert_eq!(job_id.chars().count(), MAX_LABEL_CHARS);
        assert!(job_id.starts_with("job1:jjj"));
        assert_eq!(report.message.chars().count(), MAX_PAGE_MESSAGE_CHARS + 1);
        assert!(report.message.ends_with("m…"));

        let empty = PageReport::new(PageLevel::Warn, Some(" \n"), Some("]["), "");
        assert_eq!(empty.code, "page_log");
        assert_eq!(empty.job_id, None);
        assert_eq!(
            page_label(Some("a.b:c_d-e9")).as_deref(),
            Some("a.b:c_d-e9")
        );
    }

    #[test]
    fn a_page_payload_is_read_leniently() {
        assert_eq!(
            PageReport::from_payload(&serde_json::json!({
                "level": "error",
                "code": "bridge_listener_error",
                "jobId": "job-7",
                "message": "boom",
            })),
            PageReport {
                level: PageLevel::Error,
                code: "bridge_listener_error".to_string(),
                job_id: Some("job-7".to_string()),
                message: "boom".to_string(),
            }
        );
        for payload in [
            serde_json::json!({ "level": "fatal", "code": 4, "jobId": null, "message": { "a": 1 } }),
            serde_json::json!({}),
            serde_json::json!("text"),
            Value::Null,
        ] {
            assert_eq!(
                PageReport::from_payload(&payload),
                PageReport {
                    level: PageLevel::Warn,
                    code: "page_log".to_string(),
                    job_id: None,
                    message: String::new(),
                },
                "{payload}"
            );
        }
    }

    #[test]
    fn the_layer_writes_the_shell_story_and_the_warnings_of_other_crates() {
        let folder = tempfile::tempdir().expect("tempdir");
        let log = LogHandle::open(folder.path().to_path_buf());
        let subscriber = tracing_subscriber::registry().with(layer(log));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "lc_overlay::net::ws", job_id = %"job-1", guild_id = "g1", sent = true, "play reçu");
            tracing::debug!(target: "lc_overlay::net::ws", "debug is not written");
            tracing::info!(target: "tauri::manager", "info of another crate is not written");
            tracing::warn!(target: "tauri::manager", error = %"denied", "warn of another crate");
            tracing::error!(target: "lc_overlay", "plain error");
            // A field named `message` (updater status) must not be glued to the text.
            tracing::info!(target: "lc_overlay::updater", state = ?Some(1), message = %"up to date", "check");
            tracing::warn!(
                target: "log",
                { log.target = "wry::webview", log.module_path = "wry", log.line = 12 },
                "relayed"
            );
        });
        assert_eq!(
            bodies(folder.path()),
            [
                "INFO  [shell] lc_overlay::net::ws: play reçu job_id=job-1 guild_id=g1 sent=true",
                "WARN  [shell] tauri::manager: warn of another crate error=denied",
                "ERROR [shell] lc_overlay: plain error",
                "INFO  [shell] lc_overlay::updater: check up to date state=Some(1)",
                "WARN  [shell] log: relayed target=wry::webview",
            ]
        );
    }

    #[test]
    fn a_shell_line_is_sanitized_like_any_other() {
        let folder = tempfile::tempdir().expect("tempdir");
        let log = LogHandle::open(folder.path().to_path_buf());
        let subscriber = tracing_subscriber::registry().with(layer(log));
        let error = "error sending request for url (https://api.example.test/overlay/media/a1?clientId=c1&sig=deadbeef)\nline two";
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "lc_overlay::net", %error, client_token = "tok-123", "échec");
            tracing::warn!(target: "lc_overlay::net", text = %"y".repeat(MAX_LINE_CHARS * 2), "long");
        });
        let lines = bodies(folder.path());
        assert_eq!(
            lines[0],
            "WARN  [shell] lc_overlay::net: échec error=error sending request for url (https://api.example.test/overlay/media/a1?***\\nline two client_token=***"
        );
        let prefix = "WARN  [shell] ";
        assert_eq!(lines[1].chars().count(), prefix.len() + MAX_LINE_CHARS + 1);
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn each_product_has_its_own_folder() {
        let local = Path::new("local");
        let temp = Path::new("temp");
        let stable = resolve_log_dir(None, Some(local), temp, "com.livechat", false);
        let beta = resolve_log_dir(None, Some(local), temp, "com.livechat.next", false);
        let dev = resolve_log_dir(None, Some(local), temp, "com.livechat", true);
        assert_eq!(stable, Path::new("local").join("com.livechat").join("logs"));
        assert_eq!(
            beta,
            Path::new("local").join("com.livechat.next").join("logs")
        );
        assert_eq!(
            dev,
            Path::new("local").join("com.livechat").join("logs-dev")
        );

        // Without %LOCALAPPDATA% (not Windows): the temporary folder.
        assert_eq!(
            resolve_log_dir(None, None, temp, "com.livechat", false),
            Path::new("temp").join("com.livechat").join("logs")
        );
        // An isolated instance keeps its log next to its configuration.
        let config = Path::new("isolated").join("config.json");
        assert_eq!(
            resolve_log_dir(Some(&config), Some(local), temp, "com.livechat", true),
            Path::new("isolated").join("logs")
        );
    }

    #[test]
    fn an_environment_variable_is_read_as_a_path_unless_it_is_missing() {
        let path = std::env::var_os("PATH").expect("PATH");
        assert_eq!(env_path("PATH"), Some(PathBuf::from(path)));
        assert_eq!(env_path("LC_OVERLAY_VARIABLE_NOBODY_SETS"), None);
    }

    #[test]
    fn the_running_process_gets_a_log_folder() {
        let dir = log_dir_from_env("com.livechat.test");
        let name = dir.file_name().and_then(|name| name.to_str());
        assert!(
            matches!(name, Some(LOG_DIR_NAME | DEV_LOG_DIR_NAME)),
            "{dir:?}"
        );
    }
}
