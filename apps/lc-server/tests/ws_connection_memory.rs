#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Memory kept by one idle overlay connection.
//!
//! An overlay stays connected all day and says very little: what its socket
//! reserves is paid for nothing. Each connection once held the 128 KiB read
//! buffer that tungstenite allocates up front, half of the heap of a server
//! with 51 of them, for messages of a few hundred bytes.
//!
//! The test opens real connections on the real router, with their `hello`,
//! and compares the live heap at two connection counts: what the server holds
//! whatever their number cancels out. The clients live in this process and
//! are counted too, so each one gives back its WebSocket layer, buffers
//! included, once connected: only its bare TCP socket stays open.
//!
//! This binary holds this single test: the counter is global, a neighbour
//! would be counted too.

use std::alloc::System;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use lc_db::{Db, DbConfig};
use lc_domain::ids::OverlayClientId;
use lc_server::app::{router_with_hub, AppState};
use lc_server::config::Config;
use lc_server::shutdown::Shutdown;
use lc_server::ws::Hub;
use sha2::{Digest as _, Sha256};
use stats_alloc::{StatsAlloc, INSTRUMENTED_SYSTEM};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

/// Connections opened before the first reading: they pay for what the server
/// creates once (playback engine, prepared statements).
const FEW: usize = 8;
const MANY: usize = 40;

/// Heap allowed for one more idle connection, everything included: buffers,
/// session task, outbound queue, hub entry, client socket. Measured: 28 631
/// (143 319 with the default read buffer).
const MAX_BYTES_PER_CONNECTION: usize = 40 * 1024;
/// The read buffer itself, 16 KiB: less means that the probe misses it, or
/// that it became too small to take a second of messages in one read.
const MIN_BYTES_PER_CONNECTION: usize = 16 * 1024;

fn guild(index: usize) -> String {
    format!("1234567890123{index:05}")
}

fn token(index: usize) -> String {
    format!("ws-connection-memory-{index}")
}

/// One guild and one overlay per connection: far from the socket caps, and a
/// connection never sends anything to the others.
async fn seed(db: &Db) {
    for index in 0..MANY {
        sqlx::query("INSERT INTO guilds (id, name) VALUES (?, 'Test')")
            .bind(guild(index))
            .execute(db.pool())
            .await
            .expect("guild");
        sqlx::query(
            "INSERT INTO overlay_clients (id, guild_id, label, token_hash, session_mode, \
             created_at) VALUES (?, ?, 'Overlay', ?, 'NORMAL', 0)",
        )
        .bind(OverlayClientId::new_v4().to_canonical())
        .bind(guild(index))
        .bind(hex::encode(Sha256::digest(token(index).as_bytes())))
        .execute(db.pool())
        .await
        .expect("overlay client");
    }
}

/// Connects one overlay up to its `peers`, the last message of the handshake,
/// and keeps only its TCP socket.
async fn connect(url: &str, index: usize) -> MaybeTlsStream<TcpStream> {
    let (mut socket, _response) = connect_async(url).await.expect("connection");
    let hello = serde_json::json!({
        "v": 2, "type": "hello", "id": "cli-hello-0001", "ts": 0,
        "payload": { "token": token(index), "appVersion": "3.0.0", "platform": "windows" },
    });
    socket
        .send(Message::Text(hello.to_string().into()))
        .await
        .expect("hello");
    loop {
        let message = timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("no `peers` within 10 s")
            .expect("socket closed during the handshake")
            .expect("valid frame");
        let Message::Text(text) = message else {
            panic!("unexpected frame during the handshake: {message:?}");
        };
        let value: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        if value["type"] == "peers" {
            return socket.into_inner();
        }
    }
}

/// Bytes allocated and not freed, once the work of the handshakes is over:
/// the same value ten times in a row.
async fn settled_live_bytes() -> usize {
    let live = || {
        let stats = ALLOCATOR.stats();
        stats.bytes_allocated.wrapping_sub(stats.bytes_deallocated)
    };
    let (mut last, mut same) = (live(), 0);
    for _ in 0..500 {
        sleep(Duration::from_millis(10)).await;
        let now = live();
        same = if now == last { same + 1 } else { 0 };
        last = now;
        if same == 10 {
            return now;
        }
    }
    panic!("the heap never settles: {last} bytes at the last reading");
}

#[tokio::test]
async fn an_idle_connection_reserves_little_memory() {
    let config = Config::from_pairs([
        ("API_URL".to_owned(), "http://127.0.0.1:3000".to_owned()),
        ("MIN_OVERLAY_VERSION".to_owned(), "3.0.0".to_owned()),
        ("NODE_ENV".to_owned(), "test".to_owned()),
    ])
    .expect("configuration");
    let db = Db::open_in_memory(&DbConfig::default())
        .await
        .expect("database");
    seed(&db).await;
    let hub = Arc::new(Hub::new());
    let app = router_with_hub(
        AppState::new(Arc::new(config), Some(db), Shutdown::detached()),
        Arc::clone(&hub),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let url = format!("ws://{}/ws", listener.local_addr().expect("address"));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let mut sockets = Vec::with_capacity(MANY);
    let mut readings = [0; 2];
    for (reading, count) in readings.iter_mut().zip([FEW, MANY]) {
        while sockets.len() < count {
            sockets.push(connect(&url, sockets.len()).await);
        }
        *reading = settled_live_bytes().await;
        assert_eq!(
            hub.connected_count(),
            count,
            "every connection must be open while the heap is read"
        );
    }
    let [few, many] = readings;
    let bytes = many.saturating_sub(few) / (MANY - FEW);
    eprintln!("idle connection: {bytes} bytes ({few} live at {FEW}, {many} at {MANY})");

    assert!(
        bytes >= MIN_BYTES_PER_CONNECTION,
        "an idle WebSocket connection holds {bytes} bytes < {MIN_BYTES_PER_CONNECTION}: \
         the probe misses the read buffer, or `READ_BUFFER_BYTES` is too small"
    );
    assert!(
        bytes <= MAX_BYTES_PER_CONNECTION,
        "an idle WebSocket connection holds {bytes} bytes > {MAX_BYTES_PER_CONNECTION}: \
         check `read_buffer_size` in ws_handler"
    );
    server.abort();
}
