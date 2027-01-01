//! A write interrupted half-way leaves no transaction open.
//!
//! The server drops a request's future when its client goes away, at whatever
//! step the future was waiting. A transaction still open on a connection that
//! went back to the pool keeps SQLite's writer lock: every other write then
//! fails with "database is locked". These tests interrupt a write at each of
//! its steps in turn and look at what is left.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::future::{poll_fn, Future};
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use lc_db::{Db, DbConfig};
use lc_domain::entities::GuildBan;
use lc_domain::ids::{GuildBanId, GuildMemberId};

/// More steps than any write of these tests has.
const MAX_STEPS: usize = 500;

/// How often a write waits depends on the speed of the SQLite thread: several
/// rounds reach the steps that one misses.
const ROUNDS: usize = 30;

/// A base with two connections, so that one left in a transaction blocks the
/// other. The wait for the writer lock leaves a slow machine the time to close
/// and open connections, which take it too; a lock left behind outlasts it.
async fn two_connections() -> (Db, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let config = DbConfig {
        max_connections: 2,
        min_connections: 2,
        busy_timeout: Duration::from_secs(10),
        ..DbConfig::default()
    };
    let db = Db::open(dir.path().join("livechat.sqlite"), &config)
        .await
        .unwrap();
    (db, dir)
}

/// Runs `future` and drops it the `steps`-th time it waits. `None`: it was
/// interrupted.
async fn interrupted_after<F: Future>(steps: usize, future: F) -> Option<F::Output> {
    let mut future = pin!(future);
    let mut waits = 0;
    poll_fn(move |context| match future.as_mut().poll(context) {
        Poll::Ready(output) => Poll::Ready(Some(output)),
        Poll::Pending => {
            waits += 1;
            if waits >= steps {
                Poll::Ready(None)
            } else {
                Poll::Pending
            }
        }
    })
    .await
}

/// Writes through every connection of the pool, one after the other.
async fn assert_every_connection_writes(db: &Db, context: &str) {
    let mut connections = Vec::new();
    for _ in 0..db.config().max_connections {
        connections.push(db.pool().acquire().await.unwrap());
    }
    for connection in &mut connections {
        let written = async {
            sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut **connection)
                .await?;
            sqlx::query("COMMIT").execute(&mut **connection).await
        }
        .await;
        if let Err(error) = written {
            panic!("{context}: the base no longer takes writes: {error}");
        }
    }
}

fn ban() -> GuildBan {
    GuildBan {
        id: GuildBanId::new_v4(),
        guild_id: common::guild("111"),
        member_id: Some(GuildMemberId::new_v4()),
        discord_user_id: None,
        display_name: "Léa".to_owned(),
        avatar: None,
        banned_by: None,
        created_at: common::now(),
    }
}

/// Bans, interrupted at step `steps`; `true` if the ban finished first.
async fn ban_interrupted_after(db: &Db, steps: usize, context: &str) -> bool {
    let ban = ban();
    // A device belongs to the first ban that holds it: each ban has its own.
    let hashes = [format!("a-{}", ban.id), format!("b-{}", ban.id)];
    let bans = db.guild_bans();
    let outcome = interrupted_after(
        steps,
        bans.create_with_devices(&ban, &hashes, common::now()),
    )
    .await;
    assert_every_connection_writes(db, context).await;

    let [stored, devices] = [
        "SELECT COUNT(*) FROM guild_bans WHERE id = ?",
        "SELECT COUNT(*) FROM guild_ban_devices WHERE ban_id = ?",
    ]
    .map(|count| sqlx::query_scalar::<_, i64>(count).bind(ban.id.to_canonical()));
    let stored = stored.fetch_one(db.pool()).await.unwrap();
    let devices = devices.fetch_one(db.pool()).await.unwrap();
    assert_eq!(
        devices,
        stored * 2,
        "{context}: a ban is stored with all its devices"
    );

    let Some(outcome) = outcome else {
        return false;
    };
    outcome.unwrap();
    assert_eq!(stored, 1, "{context}: a finished ban is stored");
    true
}

#[tokio::test]
async fn an_interrupted_ban_is_whole_or_absent_and_blocks_no_write() {
    let (db, _dir) = two_connections().await;
    let mut interrupted = 0;
    for round in 0..ROUNDS {
        for steps in 1..=MAX_STEPS {
            let context = format!("round {round}, ban interrupted at step {steps}");
            if ban_interrupted_after(&db, steps, &context).await {
                break;
            }
            interrupted += 1;
        }
    }
    assert!(interrupted > 0, "no ban was interrupted");
    db.close().await;
}

#[tokio::test]
async fn a_transaction_interrupted_while_it_opens_blocks_no_write() {
    let (db, _dir) = two_connections().await;

    // sqlx 0.8 waits once more between the `BEGIN` and the `Transaction` that
    // would roll it back.
    for round in 0..ROUNDS {
        for steps in 1..=MAX_STEPS {
            let opened = interrupted_after(steps, db.pool().begin_with("BEGIN IMMEDIATE")).await;
            let finished = opened.is_some();
            if let Some(transaction) = opened {
                transaction.unwrap().commit().await.unwrap();
            }
            let context = format!("round {round}, opening interrupted at step {steps}");
            assert_every_connection_writes(&db, &context).await;
            if finished {
                break;
            }
        }
    }
    db.close().await;
}

#[tokio::test]
async fn nested_transactions_left_open_are_all_rolled_back() {
    let (db, _dir) = two_connections().await;
    db.set_metadata("left", "before").await.unwrap();

    let mut connection = db.pool().acquire().await.unwrap();
    for _ in 0..3 {
        <sqlx::sqlite::SqliteTransactionManager as sqlx::TransactionManager>::begin(
            &mut connection,
            None,
        )
        .await
        .unwrap();
    }
    sqlx::query("UPDATE app_metadata SET value = 'after' WHERE key = 'left'")
        .execute(&mut *connection)
        .await
        .unwrap();
    drop(connection);

    assert_every_connection_writes(&db, "three transactions left open").await;
    assert_eq!(
        db.get_metadata("left").await.unwrap().as_deref(),
        Some("before")
    );
    db.close().await;
}

#[tokio::test]
async fn a_connection_that_cannot_roll_back_is_replaced() {
    let (db, _dir) = two_connections().await;

    // SQLite ends a transaction by itself on some errors, a full disk for
    // one. sqlx still counts it as open, and its rollback fails.
    for _ in 0..db.config().max_connections {
        let mut transaction = db.pool().begin().await.unwrap();
        sqlx::query("ROLLBACK")
            .execute(&mut *transaction)
            .await
            .unwrap();
        drop(transaction);
    }

    let writes = async {
        for _ in 0..db.config().max_connections {
            let transaction = db.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
            transaction.commit().await.unwrap();
        }
        assert_every_connection_writes(&db, "transactions ended by SQLite").await;
    };
    tokio::time::timeout(Duration::from_secs(20), writes)
        .await
        .expect("the pool never handed a usable connection back");
    db.close().await;
}
