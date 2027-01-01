//! What the pool does between two users of one connection.
//!
//! sqlx checks a connection with a round trip to its SQLite thread. It does so
//! when the connection comes back to the pool, and `Db` turns off the second
//! check, when it goes out again: the first test protects that. The two others
//! are the guards of that choice: what a user left unfinished must still not
//! reach the next one.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use lc_db::{Db, DbConfig};

/// A pool with a single connection, so that each query of a test reuses the
/// connection of the previous one.
fn single_connection() -> DbConfig {
    DbConfig {
        max_connections: 1,
        min_connections: 1,
        ..DbConfig::default()
    }
}

/// Polls `future` once and gives its output if it was ready at once.
fn ready_at_once<F: Future>(future: F) -> Option<F::Output> {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

/// Waits until the pool's connection is back in the pool.
async fn connection_is_back(db: &Db) {
    while db.pool().num_idle() == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test]
async fn an_idle_connection_is_handed_over_without_asking_its_thread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("livechat.sqlite");
    let config = single_connection();

    let opened = Db::open(&path, &config).await.unwrap();
    let connected = Db::connect(&format!("file:{}", path.display()), &config)
        .await
        .unwrap();
    let read_only = Db::connect(&format!("file:{}?mode=ro", path.display()), &config)
        .await
        .unwrap();
    let in_memory = Db::open_in_memory(&config).await.unwrap();

    for (how, db) in [
        ("open", opened),
        ("connect", connected),
        ("connect, read only", read_only),
        ("open_in_memory", in_memory),
    ] {
        // Several times: a very fast thread could answer before the poll ends.
        for _ in 0..20 {
            connection_is_back(&db).await;
            assert!(
                ready_at_once(db.pool().acquire()).is_some(),
                "{how}: taking an idle connection waits for its SQLite thread"
            );
        }
        db.close().await;
    }
}

#[tokio::test]
async fn an_abandoned_transaction_is_rolled_back_before_the_next_query() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("livechat.sqlite"), &single_connection())
        .await
        .unwrap();
    db.set_metadata("handover", "before").await.unwrap();

    for _ in 0..20 {
        let mut transaction = db.pool().begin().await.unwrap();
        sqlx::query("UPDATE app_metadata SET value = 'abandoned' WHERE key = 'handover'")
            .execute(&mut *transaction)
            .await
            .unwrap();
        drop(transaction);

        assert_eq!(
            db.get_metadata("handover").await.unwrap().as_deref(),
            Some("before"),
            "the next query saw what an abandoned transaction had written"
        );
    }
    db.close().await;
}

#[tokio::test]
async fn a_cancelled_query_leaves_a_usable_connection() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("livechat.sqlite"), &single_connection())
        .await
        .unwrap();
    db.set_metadata("handover", "before").await.unwrap();

    for _ in 0..20 {
        // The connection is taken first, so that the single poll sends the
        // query instead of waiting for the connection.
        let mut connection = db.pool().acquire().await.unwrap();
        let answer = ready_at_once(
            sqlx::query("SELECT value FROM app_metadata, sqlite_master")
                .fetch_all(&mut *connection),
        );
        drop(answer);
        drop(connection);

        assert_eq!(
            db.get_metadata("handover").await.unwrap().as_deref(),
            Some("before")
        );
    }
    db.close().await;
}
