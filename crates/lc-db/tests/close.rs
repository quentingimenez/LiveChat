//! Closing a base: once `Db::close` returns, no connection of its pool is
//! still open on the file.
//!
//! sqlx 0.8's `Pool::close` can return while a connection that was being
//! handed back to the pool is still open: closing an idle connection gives
//! the pool's semaphore a permit that the idle connection did not hold, so
//! the wait for the permits of the checked-out connections ends early. That
//! connection then closes in the background and, when it is the last one,
//! checkpoints the WAL under an exclusive lock: a base reopened meanwhile
//! can fail with "database is locked" (the load-test seeding on the Windows
//! CI).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::time::Duration;

use lc_db::{Db, DbConfig};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection};

/// How long the connection handed back by the test stays parked.
const PARKED_FOR: Duration = Duration::from_millis(100);

/// Why a new connection could not take the base to itself (`None`: it
/// could), with no busy timeout.
///
/// Leaving WAL for a rollback journal needs an exclusive lock on the file,
/// and every connection still open on a WAL base holds a shared one: SQLite
/// then refuses at once with "database is locked". The first read puts the
/// new connection in the base's WAL mode (before it, the pragma would have
/// nothing to leave).
async fn exclusive_access_error(path: &Path) -> Option<String> {
    let mut connection = SqliteConnectOptions::new()
        .filename(path)
        .busy_timeout(Duration::ZERO)
        .connect()
        .await
        .unwrap();
    let left_wal = async {
        sqlx::query("SELECT COUNT(*) FROM sqlite_master")
            .fetch_one(&mut connection)
            .await?;
        sqlx::query_scalar::<_, String>("PRAGMA journal_mode = DELETE")
            .fetch_one(&mut connection)
            .await
    }
    .await;
    connection.close().await.unwrap();
    match left_wal {
        Ok(mode) if mode.eq_ignore_ascii_case("delete") => None,
        Ok(mode) => Some(format!("the journal mode stayed {mode}")),
        Err(error) => Some(error.to_string()),
    }
}

#[tokio::test]
async fn close_waits_for_a_connection_still_being_handed_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("livechat.sqlite");
    let db = Db::open(&path, &DbConfig::default()).await.unwrap();
    let pool = db.pool().clone();

    // Two connections at least: `returning` is checked out, every other one
    // goes back to the pool and is idle when the base is closed.
    let other = pool.acquire().await.unwrap();
    let returning = pool.acquire().await.unwrap();
    drop(other);
    while pool.num_idle() as u32 + 1 < pool.size() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    // `returning` is handed back by a task of a runtime that nobody drives
    // yet, like the connection of a query whose return task has not run when
    // the base is closed. Another thread drives that runtime after
    // PARKED_FOR, until the pool has no connection left.
    let parked = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    {
        let _context = parked.enter();
        drop(returning);
    }
    let driven_pool = pool.clone();
    let driver = std::thread::spawn(move || {
        std::thread::sleep(PARKED_FOR);
        parked.block_on(async move {
            while driven_pool.size() > 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
    });

    db.close().await;
    // Checked before joining the driver: if `close` left the pool open, the
    // driver would wait for it forever.
    if let Some(error) = exclusive_access_error(&path).await {
        panic!("a connection of the closed base was still open: {error}");
    }
    driver.join().unwrap();
}
