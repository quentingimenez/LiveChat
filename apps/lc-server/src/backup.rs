//! Snapshots of the database taken by the server (AUD-A5-014).
//!
//! With `BACKUP_DIR` set, a worker writes a consistent snapshot of the live
//! base every `BACKUP_INTERVAL_HOURS` ([`lc_db::Db::backup_to`]), keeps the
//! `BACKUP_KEEP` newest ones and records the outcome in a [`BackupMonitor`].
//! A script on the host copies the directory off-site, then touches
//! [`OFFSITE_MARKER`] in it: the server reads that file's age, so a failed
//! upload shows in `/health` like a failed snapshot.
//!
//! `/health` exposes [`BackupHealth`] as `backup`: `ok`, `stale` or
//! `disabled`. A stale backup never degrades `status`: playback still works.
//! It is what an outside probe reads to raise an alert.

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration as StdDuration;

use lc_db::Db;
use serde::Serialize;
use time::{Date, Duration, Month, Time, UtcDateTime};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::app::AppState;
use crate::config::BackupConfig;

/// Start of every snapshot file name.
const SNAPSHOT_PREFIX: &str = "livechat-";
/// End of every snapshot file name.
const SNAPSHOT_SUFFIX: &str = ".sqlite";
/// End of a snapshot being written ([`Db::backup_to`]).
const TEMPORARY_SUFFIX: &str = ".tmp";
/// File touched by the host script after each successful off-site upload.
pub const OFFSITE_MARKER: &str = "offsite-ok";
/// Wait before trying again after a failed snapshot (capped by the interval).
pub const FAILURE_RETRY: StdDuration = StdDuration::from_secs(15 * 60);

/// Name of the snapshot taken at `at`: `livechat-YYYYMMDD-HHMMSS.sqlite`.
pub fn snapshot_name(at: UtcDateTime) -> String {
    format!(
        "{SNAPSHOT_PREFIX}{:04}{:02}{:02}-{:02}{:02}{:02}{SNAPSHOT_SUFFIX}",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    )
}

/// Time a snapshot name carries, or `None` for any other file name.
pub fn parse_snapshot_name(name: &str) -> Option<UtcDateTime> {
    let stamp = name
        .strip_prefix(SNAPSHOT_PREFIX)?
        .strip_suffix(SNAPSHOT_SUFFIX)?;
    let bytes = stamp.as_bytes();
    if bytes.len() != 15 || bytes[8] != b'-' {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let part = stamp.get(range)?;
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let year = i32::try_from(digits(0..4)?).ok()?;
    let month = Month::try_from(u8::try_from(digits(4..6)?).ok()?).ok()?;
    let day = u8::try_from(digits(6..8)?).ok()?;
    let hour = u8::try_from(digits(9..11)?).ok()?;
    let minute = u8::try_from(digits(11..13)?).ok()?;
    let second = u8::try_from(digits(13..15)?).ok()?;
    let date = Date::from_calendar_date(year, month, day).ok()?;
    let time = Time::from_hms(hour, minute, second).ok()?;
    Some(UtcDateTime::new(date, time))
}

/// `true` for the temporary file of a snapshot (`<snapshot name>.tmp`), left
/// when the server stopped while writing it.
fn is_leftover_temporary(name: &str) -> bool {
    name.strip_suffix(TEMPORARY_SUFFIX)
        .is_some_and(|snapshot| parse_snapshot_name(snapshot).is_some())
}

/// Newest snapshot time among `names`.
pub fn latest_snapshot<S: AsRef<str>>(names: &[S]) -> Option<UtcDateTime> {
    names
        .iter()
        .filter_map(|name| parse_snapshot_name(name.as_ref()))
        .max()
}

/// Snapshots to delete so that the `keep` newest remain. Only snapshot names
/// are ever returned: any other file of the directory stays.
pub fn snapshots_to_delete<S: AsRef<str>>(names: &[S], keep: usize) -> Vec<String> {
    let mut snapshots: Vec<(UtcDateTime, &str)> = names
        .iter()
        .filter_map(|name| {
            let name = name.as_ref();
            parse_snapshot_name(name).map(|at| (at, name))
        })
        .collect();
    snapshots.sort_unstable_by(|left, right| right.cmp(left));
    snapshots
        .into_iter()
        .skip(keep)
        .map(|(_, name)| name.to_owned())
        .collect()
}

/// Time to wait before the next snapshot, from the newest one. Zero when none
/// exists, when it is at least one interval old, or when it is dated in the
/// future (a clock set back must not stop the backups).
pub fn time_until_due(
    latest: Option<UtcDateTime>,
    now: UtcDateTime,
    interval: Duration,
) -> StdDuration {
    let Some(latest) = latest else {
        return StdDuration::ZERO;
    };
    let elapsed = now - latest;
    if elapsed.is_negative() || elapsed >= interval {
        return StdDuration::ZERO;
    }
    (interval - elapsed).unsigned_abs()
}

/// What the worker knows of its last attempts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupStatus {
    /// Time of the newest snapshot written or found on disk.
    pub last_success: Option<UtcDateTime>,
    /// Error of the last attempt, cleared by the next success.
    pub last_error: Option<String>,
}

/// Shared [`BackupStatus`], written by the worker and read by `/health`.
#[derive(Debug, Default)]
pub struct BackupMonitor {
    status: Mutex<BackupStatus>,
}

impl BackupMonitor {
    /// Copy of the current status.
    pub fn status(&self) -> BackupStatus {
        self.lock().clone()
    }

    /// A snapshot taken at `at` succeeded.
    pub fn record_success(&self, at: UtcDateTime) {
        let mut status = self.lock();
        status.last_success = Some(status.last_success.map_or(at, |known| known.max(at)));
        status.last_error = None;
    }

    /// The last attempt failed.
    pub fn record_failure(&self, error: String) {
        self.lock().last_error = Some(error);
    }

    /// A snapshot dated `at` is on disk (taken before a restart).
    pub fn observe_existing(&self, at: UtcDateTime) {
        let mut status = self.lock();
        status.last_success = Some(status.last_success.map_or(at, |known| known.max(at)));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BackupStatus> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Why a backup is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    /// The last snapshot attempt failed.
    LastAttemptFailed,
    /// No snapshot for more than two intervals.
    SnapshotTooOld,
    /// The off-site marker is older than `BACKUP_OFFSITE_MAX_AGE_HOURS`.
    OffsiteTooOld,
}

/// State of the backups, as `/health` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupHealth {
    /// Snapshots, and the off-site copy when required, are recent.
    Ok,
    /// Something is late or failing.
    Stale(StaleReason),
    /// `BACKUP_DIR` or the database is not configured.
    Disabled,
}

impl BackupHealth {
    /// Value of the `backup` key of `/health`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Stale(_) => "stale",
            Self::Disabled => "disabled",
        }
    }
}

impl Serialize for BackupHealth {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// State of the backups at `now`.
///
/// A server that has not written a snapshot yet counts from `started_at`: it
/// becomes stale only after two intervals without one, so a restart never
/// raises an alert by itself. The off-site marker follows the same rule with
/// its own maximum age.
pub fn backup_health(
    config: Option<&BackupConfig>,
    database_configured: bool,
    status: &BackupStatus,
    offsite_marker: Option<UtcDateTime>,
    started_at: UtcDateTime,
    now: UtcDateTime,
) -> BackupHealth {
    let Some(config) = config else {
        return BackupHealth::Disabled;
    };
    if !database_configured {
        return BackupHealth::Disabled;
    }
    if status.last_error.is_some() {
        return BackupHealth::Stale(StaleReason::LastAttemptFailed);
    }
    let last_snapshot = status.last_success.unwrap_or(started_at);
    if now - last_snapshot > config.interval() * 2 {
        return BackupHealth::Stale(StaleReason::SnapshotTooOld);
    }
    if let Some(max_age) = config.offsite_max_age() {
        if now - offsite_marker.unwrap_or(started_at) > max_age {
            return BackupHealth::Stale(StaleReason::OffsiteTooOld);
        }
    }
    BackupHealth::Ok
}

/// Modification time of the off-site marker in `dir`, if it exists.
pub fn offsite_marker_time(dir: &Path) -> Option<UtcDateTime> {
    let modified = std::fs::metadata(dir.join(OFFSITE_MARKER))
        .and_then(|metadata| metadata.modified())
        .ok()?;
    Some(UtcDateTime::from(modified))
}

/// State of the backups of a running server.
pub fn health_of(state: &AppState) -> BackupHealth {
    let config = state.config.backup.as_ref();
    let offsite = config.and_then(|config| offsite_marker_time(&config.dir));
    backup_health(
        config,
        state.db.is_some(),
        &state.backup.status(),
        offsite,
        state.started_at,
        state.clock.now(),
    )
}

/// One pass of the worker at `now`: writes a snapshot when one is due, then
/// removes the snapshots past `keep`. Returns the time to wait before the
/// next pass.
pub async fn backup_cycle(
    db: &Db,
    config: &BackupConfig,
    now: UtcDateTime,
    monitor: &BackupMonitor,
) -> StdDuration {
    let interval = config.interval();
    let retry = FAILURE_RETRY.min(interval.unsigned_abs());
    let names = match prepare_dir(&config.dir) {
        Ok(names) => names,
        Err(error) => {
            warn!(
                directory = %config.dir.display(),
                error = %error,
                "backup directory unusable"
            );
            monitor.record_failure(format!("backup directory unusable: {error}"));
            return retry;
        }
    };
    let latest = latest_snapshot(&names);
    if let Some(latest) = latest {
        monitor.observe_existing(latest);
    }
    let wait = time_until_due(latest, now, interval);
    if !wait.is_zero() {
        return wait;
    }
    let dest = config.dir.join(snapshot_name(now));
    if let Err(error) = db.backup_to(&dest).await {
        warn!(path = %dest.display(), error = %error, "database snapshot failed");
        monitor.record_failure(format!("snapshot failed: {error}"));
        return retry;
    }
    monitor.record_success(now);
    let removed = prune(&config.dir, config.keep);
    info!(path = %dest.display(), removed, "database snapshot written");
    interval.unsigned_abs()
}

/// Creates the directory when missing and lists its file names.
fn prepare_dir(dir: &Path) -> io::Result<Vec<String>> {
    std::fs::create_dir_all(dir)?;
    list_names(dir)
}

fn list_names(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_owned());
            }
        }
    }
    Ok(names)
}

/// Removes the snapshots past `keep` and the temporary files left by a
/// stopped server. Returns how many files were removed; a file that cannot be
/// removed is logged and left.
fn prune(dir: &Path, keep: usize) -> usize {
    let names = match list_names(dir) {
        Ok(names) => names,
        Err(error) => {
            warn!(directory = %dir.display(), error = %error, "backup directory unreadable");
            return 0;
        }
    };
    let mut doomed = snapshots_to_delete(&names, keep);
    doomed.extend(
        names
            .iter()
            .filter(|name| is_leftover_temporary(name))
            .cloned(),
    );
    let mut removed = 0;
    for name in doomed {
        match std::fs::remove_file(dir.join(&name)) {
            Ok(()) => removed += 1,
            Err(error) => warn!(file = %name, error = %error, "old snapshot not removed"),
        }
    }
    removed
}

/// Starts the backup worker when `BACKUP_DIR` and the database are both
/// configured. The handle is detached like the media purge worker: the worker
/// stops with the runtime.
pub fn spawn_backup_worker(state: &AppState) -> Option<JoinHandle<()>> {
    let config = state.config.backup.clone()?;
    let db = state.db.clone()?;
    let clock = Arc::clone(&state.clock);
    let monitor = Arc::clone(&state.backup);
    Some(tokio::spawn(async move {
        loop {
            let wait = backup_cycle(&db, &config, clock.now(), &monitor).await;
            tokio::time::sleep(wait).await;
        }
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use proptest::prelude::*;
    use std::path::PathBuf;
    use time::macros::datetime;

    fn at(value: time::PrimitiveDateTime) -> UtcDateTime {
        value.as_utc()
    }

    fn config(interval_hours: u64, offsite_max_age_hours: Option<u64>) -> BackupConfig {
        BackupConfig {
            dir: PathBuf::from("/backups"),
            interval_hours,
            keep: 3,
            offsite_max_age_hours,
        }
    }

    #[test]
    fn snapshot_names_carry_their_time_and_round_trip() {
        let time = at(datetime!(2026-12-17 20:05:09));
        assert_eq!(snapshot_name(time), "livechat-20261217-200509.sqlite");
        assert_eq!(
            parse_snapshot_name("livechat-20261217-200509.sqlite"),
            Some(time)
        );
    }

    #[test]
    fn other_file_names_are_not_snapshots() {
        for name in [
            "offsite-ok",
            "livechat.sqlite",
            "livechat-20261217-200509.sqlite.tmp",
            "livechat-20261217-200509.sqlite-wal",
            "livechat-20261217_200509.sqlite",
            "livechat-2026121-2005090.sqlite",
            "livechat-20261317-200509.sqlite",
            "livechat-20261217-250509.sqlite",
            "livechat-2026121a-200509.sqlite",
            "livechat-+0261217-200509.sqlite",
            "xlivechat-20261217-200509.sqlite",
            "livechat-20261217-200509.sqlitex",
        ] {
            assert_eq!(parse_snapshot_name(name), None, "{name} is not a snapshot");
        }
    }

    #[test]
    fn only_temporary_files_of_snapshots_are_leftovers() {
        assert!(is_leftover_temporary("livechat-20261217-200509.sqlite.tmp"));
        assert!(!is_leftover_temporary("livechat-20261217-200509.sqlite"));
        assert!(!is_leftover_temporary("notes.tmp"));
        assert!(!is_leftover_temporary("offsite-ok.tmp"));
    }

    #[test]
    fn retention_keeps_the_newest_and_never_touches_other_files() {
        let names = [
            "livechat-20261201-000000.sqlite",
            "offsite-ok",
            "livechat-20261203-000000.sqlite",
            "livechat-20261202-000000.sqlite",
            "livechat-20261204-000000.sqlite",
            "keep-me.sqlite",
        ];
        assert_eq!(
            snapshots_to_delete(&names, 2),
            vec![
                "livechat-20261202-000000.sqlite".to_owned(),
                "livechat-20261201-000000.sqlite".to_owned(),
            ]
        );
        assert!(
            snapshots_to_delete(&names, 4).is_empty(),
            "exactly keep: nothing to delete"
        );
        assert_eq!(snapshots_to_delete(&names, 3).len(), 1);
    }

    #[test]
    fn the_latest_snapshot_ignores_other_files() {
        let names = [
            "livechat-20261201-000000.sqlite",
            "livechat-20991231-000000.sqlite.tmp",
            "livechat-20261203-120000.sqlite",
        ];
        assert_eq!(
            latest_snapshot(&names),
            Some(at(datetime!(2026-12-03 12:00:00)))
        );
        assert_eq!(latest_snapshot::<&str>(&[]), None);
    }

    #[test]
    fn a_snapshot_is_due_one_interval_after_the_latest() {
        let interval = Duration::hours(6);
        let latest = at(datetime!(2026-12-17 00:00:00));
        assert_eq!(time_until_due(None, latest, interval), StdDuration::ZERO);
        assert_eq!(
            time_until_due(Some(latest), latest + Duration::hours(2), interval),
            StdDuration::from_secs(4 * 3600)
        );
        assert_eq!(
            time_until_due(
                Some(latest),
                latest + Duration::hours(6) - Duration::seconds(1),
                interval
            ),
            StdDuration::from_secs(1),
            "one second before the interval"
        );
        assert_eq!(
            time_until_due(Some(latest), latest + Duration::hours(6), interval),
            StdDuration::ZERO,
            "exactly one interval"
        );
        assert_eq!(
            time_until_due(Some(latest), latest - Duration::seconds(1), interval),
            StdDuration::ZERO,
            "a snapshot dated in the future must not stop the backups"
        );
    }

    #[test]
    fn backups_are_disabled_without_backup_dir_or_database() {
        let now = at(datetime!(2026-12-17 00:00:00));
        let status = BackupStatus::default();
        assert_eq!(
            backup_health(None, true, &status, None, now, now),
            BackupHealth::Disabled
        );
        assert_eq!(
            backup_health(Some(&config(6, None)), false, &status, None, now, now),
            BackupHealth::Disabled
        );
    }

    #[test]
    fn a_failed_attempt_is_stale_at_once() {
        let now = at(datetime!(2026-12-17 00:00:00));
        let status = BackupStatus {
            last_success: Some(now),
            last_error: Some("disk full".to_owned()),
        };
        assert_eq!(
            backup_health(Some(&config(6, None)), true, &status, None, now, now),
            BackupHealth::Stale(StaleReason::LastAttemptFailed)
        );
    }

    #[test]
    fn a_snapshot_older_than_two_intervals_is_stale() {
        let start = at(datetime!(2026-12-17 00:00:00));
        let status = BackupStatus {
            last_success: Some(start),
            last_error: None,
        };
        let config = config(6, None);
        assert_eq!(
            backup_health(
                Some(&config),
                true,
                &status,
                None,
                start,
                start + Duration::hours(12)
            ),
            BackupHealth::Ok,
            "exactly two intervals is still ok"
        );
        assert_eq!(
            backup_health(
                Some(&config),
                true,
                &status,
                None,
                start,
                start + Duration::hours(12) + Duration::seconds(1)
            ),
            BackupHealth::Stale(StaleReason::SnapshotTooOld)
        );
    }

    #[test]
    fn a_new_server_counts_from_its_start() {
        let start = at(datetime!(2026-12-17 00:00:00));
        let status = BackupStatus::default();
        let config = config(6, None);
        assert_eq!(
            backup_health(
                Some(&config),
                true,
                &status,
                None,
                start,
                start + Duration::hours(12)
            ),
            BackupHealth::Ok
        );
        assert_eq!(
            backup_health(
                Some(&config),
                true,
                &status,
                None,
                start,
                start + Duration::hours(12) + Duration::seconds(1)
            ),
            BackupHealth::Stale(StaleReason::SnapshotTooOld)
        );
    }

    #[test]
    fn the_offsite_marker_is_checked_only_when_required() {
        let start = at(datetime!(2026-12-17 00:00:00));
        let now = start + Duration::hours(30);
        let status = BackupStatus {
            last_success: Some(now),
            last_error: None,
        };
        let old_marker = Some(start);
        assert_eq!(
            backup_health(
                Some(&config(6, None)),
                true,
                &status,
                old_marker,
                start,
                now
            ),
            BackupHealth::Ok,
            "no maximum age: the marker is not required"
        );
        let required = config(6, Some(24));
        assert_eq!(
            backup_health(Some(&required), true, &status, old_marker, start, now),
            BackupHealth::Stale(StaleReason::OffsiteTooOld)
        );
        assert_eq!(
            backup_health(Some(&required), true, &status, None, start, now),
            BackupHealth::Stale(StaleReason::OffsiteTooOld),
            "a marker never written counts from the start"
        );
        assert_eq!(
            backup_health(
                Some(&required),
                true,
                &status,
                Some(now - Duration::hours(24)),
                start,
                now
            ),
            BackupHealth::Ok,
            "exactly the maximum age is still ok"
        );
        assert_eq!(
            backup_health(
                Some(&required),
                true,
                &status,
                Some(now - Duration::hours(24) - Duration::seconds(1)),
                start,
                now
            ),
            BackupHealth::Stale(StaleReason::OffsiteTooOld)
        );
    }

    #[test]
    fn the_monitor_keeps_the_newest_success_and_clears_errors() {
        let monitor = BackupMonitor::default();
        let first = at(datetime!(2026-12-17 00:00:00));
        monitor.observe_existing(first);
        monitor.record_failure("disk full".to_owned());
        assert_eq!(monitor.status().last_success, Some(first));
        assert!(
            monitor.status().last_error.is_some(),
            "observing keeps the error"
        );
        monitor.observe_existing(first - Duration::hours(1));
        assert_eq!(
            monitor.status().last_success,
            Some(first),
            "an older file changes nothing"
        );
        let second = first + Duration::hours(6);
        monitor.record_success(second);
        assert_eq!(
            monitor.status(),
            BackupStatus {
                last_success: Some(second),
                last_error: None,
            }
        );
        monitor.record_success(first);
        assert_eq!(
            monitor.status().last_success,
            Some(second),
            "never goes back in time"
        );
    }

    #[test]
    fn health_values_follow_the_contract() {
        assert_eq!(BackupHealth::Ok.as_str(), "ok");
        assert_eq!(
            BackupHealth::Stale(StaleReason::SnapshotTooOld).as_str(),
            "stale"
        );
        assert_eq!(BackupHealth::Disabled.as_str(), "disabled");
        assert_eq!(
            serde_json::to_string(&BackupHealth::Stale(StaleReason::OffsiteTooOld)).unwrap(),
            "\"stale\""
        );
    }

    fn backup_config(dir: &Path, interval_hours: u64, keep: usize) -> BackupConfig {
        BackupConfig {
            dir: dir.to_path_buf(),
            interval_hours,
            keep,
            offsite_max_age_hours: None,
        }
    }

    fn file_names(dir: &Path) -> std::collections::BTreeSet<String> {
        list_names(dir).unwrap().into_iter().collect()
    }

    #[test]
    fn pruning_removes_old_snapshots_and_leftovers_only() {
        let dir = tempfile::tempdir().unwrap();
        let first = at(datetime!(2026-12-01 00:00:00));
        let names: Vec<String> = (0..5)
            .map(|hour| snapshot_name(first + Duration::hours(hour)))
            .collect();
        for name in &names {
            std::fs::write(dir.path().join(name), b"snapshot").unwrap();
        }
        let leftover = format!("{}{TEMPORARY_SUFFIX}", snapshot_name(first));
        for other in [leftover.as_str(), OFFSITE_MARKER, "notes.txt"] {
            std::fs::write(dir.path().join(other), b"other").unwrap();
        }

        assert_eq!(
            prune(dir.path(), 3),
            3,
            "two old snapshots and one leftover"
        );

        let mut expected: std::collections::BTreeSet<String> = names[2..].iter().cloned().collect();
        expected.insert(OFFSITE_MARKER.to_owned());
        expected.insert("notes.txt".to_owned());
        assert_eq!(file_names(dir.path()), expected);
        assert_eq!(prune(dir.path(), 3), 0, "nothing left to remove");
    }

    #[tokio::test]
    async fn an_unusable_directory_is_retried_after_fifteen_minutes() {
        let db = Db::open_in_memory(&lc_db::DbConfig::default())
            .await
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("not-a-directory");
        std::fs::write(&file, b"file").unwrap();
        let monitor = BackupMonitor::default();

        let wait = backup_cycle(
            &db,
            &backup_config(&file, 6, 3),
            at(datetime!(2026-12-17 12:00:00)),
            &monitor,
        )
        .await;

        assert_eq!(wait, StdDuration::from_secs(15 * 60));
        assert!(
            monitor.status().last_error.is_some(),
            "the failure is recorded"
        );
        db.close().await;
    }

    #[tokio::test]
    async fn an_existing_recent_snapshot_postpones_the_next_one() {
        let db = Db::open_in_memory(&lc_db::DbConfig::default())
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let latest = at(datetime!(2026-12-17 10:00:00));
        std::fs::write(dir.path().join(snapshot_name(latest)), b"snapshot").unwrap();
        let monitor = BackupMonitor::default();

        let wait = backup_cycle(
            &db,
            &backup_config(dir.path(), 6, 3),
            latest + Duration::hours(1),
            &monitor,
        )
        .await;

        assert_eq!(wait, StdDuration::from_secs(5 * 3600));
        assert_eq!(monitor.status().last_success, Some(latest));
        assert_eq!(
            file_names(dir.path()),
            [snapshot_name(latest)].into_iter().collect(),
            "no snapshot written before it is due"
        );
        db.close().await;
    }

    fn arbitrary_names() -> impl Strategy<Value = Vec<String>> {
        let snapshot = (2000u32..2100, 1u8..=12, 1u8..=28, 0u8..24, 0u8..60, 0u8..60).prop_map(
            |(year, month, day, hour, minute, second)| {
                format!(
                    "livechat-{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}.sqlite"
                )
            },
        );
        let other = prop_oneof![
            Just("offsite-ok".to_owned()),
            Just("livechat.sqlite".to_owned()),
            "[a-z0-9.-]{1,20}",
        ];
        proptest::collection::hash_set(prop_oneof![3 => snapshot, 1 => other], 0..40)
            .prop_map(|names| names.into_iter().collect())
    }

    proptest! {
        #[test]
        fn retention_deletes_only_snapshots_older_than_every_kept_one(
            names in arbitrary_names(),
            keep in 1usize..10,
        ) {
            let doomed = snapshots_to_delete(&names, keep);
            for name in &doomed {
                prop_assert!(parse_snapshot_name(name).is_some(), "{name} is not a snapshot");
                prop_assert!(names.contains(name));
            }
            let kept: Vec<UtcDateTime> = names
                .iter()
                .filter(|name| !doomed.contains(name))
                .filter_map(|name| parse_snapshot_name(name))
                .collect();
            let snapshot_count = names
                .iter()
                .filter(|name| parse_snapshot_name(name).is_some())
                .count();
            prop_assert_eq!(kept.len(), snapshot_count.min(keep), "keep snapshots remain");
            for name in &doomed {
                let doomed_at = parse_snapshot_name(name).unwrap();
                prop_assert!(
                    kept.iter().all(|kept_at| *kept_at >= doomed_at),
                    "{name} is newer than a kept snapshot"
                );
            }
        }

        #[test]
        fn snapshot_names_round_trip(
            year in 1970i32..10000,
            ordinal in 1u16..=365,
            seconds in 0u32..86_400,
        ) {
            let date = Date::from_ordinal_date(year, ordinal).unwrap();
            let time = Time::from_hms(
                u8::try_from(seconds / 3600).unwrap(),
                u8::try_from(seconds / 60 % 60).unwrap(),
                u8::try_from(seconds % 60).unwrap(),
            ).unwrap();
            let at = UtcDateTime::new(date, time);
            prop_assert_eq!(parse_snapshot_name(&snapshot_name(at)), Some(at));
        }
    }
}
