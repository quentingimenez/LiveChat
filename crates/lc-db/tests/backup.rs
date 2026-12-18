//! Snapshots of a live database (`Db::backup_to`, `lc_db::verify_snapshot`).
//!
//! AUD-A5-014: the server had no tooled backup, only a copy of the stopped
//! database at each deploy. These tests protect what a snapshot taken while the
//! server runs must give: every committed row, a file that reopens and migrates
//! like the production base, a consistent cut even while a writer commits, and
//! a failed attempt that never leaves a half-written or stale file behind.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::path::Path;

use lc_db::{verify_snapshot, Db, DbConfig, DbError};

/// Number of `app_metadata` rows written before a snapshot.
const ROWS: usize = 200;

async fn write_rows(db: &Db, prefix: &str, count: usize) {
    for index in 0..count {
        db.set_metadata(&format!("{prefix}-{index:05}"), "value")
            .await
            .unwrap();
    }
}

/// Opens a snapshot like the server opens its base: migrations and the schema
/// version check included.
async fn reopen(path: &Path) -> Db {
    Db::open(path, &DbConfig::default())
        .await
        .expect("a snapshot must reopen as a production base")
}

#[tokio::test]
async fn a_snapshot_holds_every_committed_row_and_reopens() {
    let (db, dir) = common::temp_db().await;
    write_rows(&db, "before", ROWS).await;
    let dest = dir.path().join("snapshot.sqlite");

    db.backup_to(&dest).await.expect("snapshot");

    assert!(dest.is_file(), "the snapshot file must exist");
    verify_snapshot(&dest)
        .await
        .expect("integrity of the snapshot");
    let restored = reopen(&dest).await;
    for index in 0..ROWS {
        assert_eq!(
            restored
                .get_metadata(&format!("before-{index:05}"))
                .await
                .unwrap()
                .as_deref(),
            Some("value"),
            "row {index} committed before the snapshot is missing"
        );
    }
    restored.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_snapshot_is_a_single_file_without_wal() {
    let (db, dir) = common::temp_db().await;
    write_rows(&db, "row", 20).await;
    let dest = dir.path().join("single.sqlite");

    db.backup_to(&dest).await.expect("snapshot");

    // Copied alone to the cloud, the file must carry every row: no -wal or
    // -shm beside it, and a rollback journal mode in its header.
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("single"))
        .collect();
    assert_eq!(names, vec!["single.sqlite".to_owned()], "only the snapshot");
    let header = std::fs::read(&dest).unwrap();
    // Bytes 18 and 19 of the header are 1 in rollback journal mode, 2 in WAL.
    assert_eq!(
        (header[18], header[19]),
        (1, 1),
        "the snapshot must not be in WAL mode"
    );
    db.close().await;
}

#[tokio::test]
async fn a_snapshot_taken_while_a_writer_commits_is_a_consistent_cut() {
    let (db, dir) = common::temp_db().await;
    write_rows(&db, "before", ROWS).await;
    let dest = dir.path().join("during.sqlite");

    let writer_db = db.clone();
    let writer = tokio::spawn(async move { write_rows(&writer_db, "during", 400).await });
    // Let the writer start before the snapshot.
    while db.get_metadata("during-00010").await.unwrap().is_none() {
        tokio::task::yield_now().await;
    }
    db.backup_to(&dest).await.expect("snapshot during writes");
    writer.await.unwrap();

    let restored = reopen(&dest).await;
    for index in 0..ROWS {
        assert!(
            restored
                .get_metadata(&format!("before-{index:05}"))
                .await
                .unwrap()
                .is_some(),
            "row {index} committed before the snapshot is missing"
        );
    }
    // The writer commits its rows in order: a consistent cut holds a prefix.
    let mut present = Vec::new();
    for index in 0..400 {
        present.push(
            restored
                .get_metadata(&format!("during-{index:05}"))
                .await
                .unwrap()
                .is_some(),
        );
    }
    let first_missing = present.iter().position(|seen| !seen).unwrap_or(400);
    assert!(
        present[first_missing..].iter().all(|seen| !seen),
        "the snapshot holds a row committed after one it misses: not a consistent cut"
    );
    assert!(
        first_missing >= 10,
        "rows committed before the snapshot are missing"
    );
    restored.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_leftover_temporary_file_does_not_block_the_next_snapshot() {
    let (db, dir) = common::temp_db().await;
    write_rows(&db, "row", 5).await;
    let dest = dir.path().join("next.sqlite");
    // A crash during a previous snapshot leaves its temporary file.
    std::fs::write(dir.path().join("next.sqlite.tmp"), b"half written").unwrap();

    db.backup_to(&dest).await.expect("snapshot after a crash");

    assert!(
        !dir.path().join("next.sqlite.tmp").exists(),
        "no temporary file left"
    );
    verify_snapshot(&dest)
        .await
        .expect("integrity of the snapshot");
    db.close().await;
}

#[tokio::test]
async fn a_temporary_path_that_cannot_be_removed_stops_the_snapshot() {
    let (db, dir) = common::temp_db().await;
    let dest = dir.path().join("next.sqlite");
    // Something other than a file sits where the temporary snapshot goes.
    let blocker = dir.path().join("next.sqlite.tmp");
    std::fs::create_dir(&blocker).unwrap();
    std::fs::write(blocker.join("inside"), b"kept").unwrap();

    let error = db
        .backup_to(&dest)
        .await
        .expect_err("a temporary path that cannot be cleared must stop the snapshot");

    assert!(
        matches!(error, DbError::Io(_)),
        "the error names the file system, not SQLite: {error:?}"
    );
    assert!(!dest.exists(), "no snapshot file");
    assert!(
        blocker.join("inside").exists(),
        "the blocker is left untouched"
    );
    db.close().await;
}

#[tokio::test]
async fn a_failed_snapshot_leaves_nothing_behind() {
    let (db, dir) = common::temp_db().await;
    let dest = dir.path().join("missing-dir").join("snapshot.sqlite");

    db.backup_to(&dest)
        .await
        .expect_err("a snapshot into a missing directory must fail");

    assert!(!dest.exists(), "no snapshot file");
    assert!(
        !dir.path().join("missing-dir").exists(),
        "a snapshot creates no directory"
    );
    db.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_snapshot_keeps_the_previous_file_intact() {
    use std::os::unix::fs::PermissionsExt;

    let (db, dir) = common::temp_db().await;
    let target_dir = dir.path().join("snapshots");
    std::fs::create_dir(&target_dir).unwrap();
    let dest = target_dir.join("snapshot.sqlite");
    std::fs::write(&dest, b"previous snapshot").unwrap();
    std::fs::set_permissions(&target_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let result = db.backup_to(&dest).await;

    std::fs::set_permissions(&target_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    result.expect_err("a snapshot into a read-only directory must fail");
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        b"previous snapshot",
        "the previous file must stay as it was"
    );
    assert!(
        !target_dir.join("snapshot.sqlite.tmp").exists(),
        "no temporary file"
    );
    db.close().await;
}

#[tokio::test]
async fn a_corrupted_file_is_refused() {
    let (db, dir) = common::temp_db().await;
    write_rows(&db, "row", ROWS).await;
    let dest = dir.path().join("corrupt.sqlite");
    db.backup_to(&dest).await.expect("snapshot");
    db.close().await;

    // Overwrite the middle of the file: page headers and cells are lost.
    let mut bytes = std::fs::read(&dest).unwrap();
    assert!(
        bytes.len() > 3 * 4096,
        "the snapshot must span several pages"
    );
    for byte in &mut bytes[4096..3 * 4096] {
        *byte = 0xA5;
    }
    std::fs::write(&dest, &bytes).unwrap();

    verify_snapshot(&dest)
        .await
        .expect_err("a corrupted snapshot must be refused");
}

#[tokio::test]
async fn a_file_that_is_not_a_database_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("text.sqlite");
    std::fs::write(&path, vec![b'x'; 8192]).unwrap();

    verify_snapshot(&path)
        .await
        .expect_err("a text file is not a snapshot");
}

#[tokio::test]
async fn verifying_a_missing_file_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absent.sqlite");

    verify_snapshot(&path)
        .await
        .expect_err("a missing file is not a snapshot");
    assert!(!path.exists(), "verifying must not create the file");
}
