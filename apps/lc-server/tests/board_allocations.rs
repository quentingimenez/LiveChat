#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Memory cost of one board page, per item.
//!
//! The board list is the heaviest read of the server: every overlay loads it,
//! up to 200 items at a time. It once copied the whole page just before
//! answering and rebuilt every column name for every row, which made it a
//! third of all the allocations of a busy server for one request per second.
//!
//! The test counts the allocations of the real route. This binary holds this
//! single test: the counter is global, a neighbour would be counted too.

use std::alloc::System;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use lc_db::{Db, DbConfig};
use lc_domain::ids::{GuildId, MediaAssetId, MediaBoardItemId, OverlayClientId};
use lc_server::app::{router, AppState};
use lc_server::config::Config;
use lc_server::shutdown::Shutdown;
use sha2::{Digest as _, Sha256};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use tower::ServiceExt as _;

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

const GUILD: &str = "123456789012345678";
const TOKEN: &str = "board-allocations";
const ITEMS: usize = 200;

/// Allocations allowed for one more video with its thumbnail on the page.
/// Measured: 80 (335 before the page was written straight from its rows).
const MAX_ALLOCATIONS_PER_ITEM: usize = 90;
/// Bytes allowed for the same item. Measured: 6 538 (22 300 before).
const MAX_BYTES_PER_ITEM: usize = 8 * 1024;

async fn seed(db: &Db) {
    sqlx::query("INSERT INTO guilds (id, name) VALUES (?, 'Test')")
        .bind(GUILD)
        .execute(db.pool())
        .await
        .expect("guild");
    sqlx::query(
        "INSERT INTO overlay_clients (id, guild_id, label, token_hash, session_mode, created_at) \
         VALUES (?, ?, 'Overlay', ?, 'NORMAL', 0)",
    )
    .bind(OverlayClientId::new_v4().to_canonical())
    .bind(GuildId::parse(GUILD).expect("guild id").as_str())
    .bind(hex::encode(Sha256::digest(TOKEN.as_bytes())))
    .execute(db.pool())
    .await
    .expect("overlay client");

    for index in 0..ITEMS {
        let (video, cover) = (MediaAssetId::new_v4(), MediaAssetId::new_v4());
        for (id, kind, mime, cover_id) in [
            (cover, "IMAGE", "image/webp", None),
            (video, "VIDEO", "video/mp4", Some(cover.to_canonical())),
        ] {
            sqlx::query(
                "INSERT INTO media_assets (id, source_hash, source_url, source_title, kind, mime, \
                 duration_sec, width, height, is_vertical, storage_path, size_bytes, status, \
                 last_accessed_at, expires_at, created_at, cover_asset_id) \
                 VALUES (?1, ?1, 'https://example.test/' || ?1, 'Source', ?2, ?3, 30, 64, 64, 0, \
                 ?1, 5, 'READY', 0, 0, 0, ?4)",
            )
            .bind(id.to_canonical())
            .bind(kind)
            .bind(mime)
            .bind(cover_id)
            .execute(db.pool())
            .await
            .expect("asset");
        }
        sqlx::query(
            "INSERT INTO media_board_items (id, guild_id, media_asset_id, title, message, \
             created_by_name, created_at) VALUES (?, ?, ?, ?, 'message', 'Alice', ?)",
        )
        .bind(MediaBoardItemId::new_v4().to_canonical())
        .bind(GUILD)
        .bind(video.to_canonical())
        .bind(format!("Item {index}"))
        .bind(i64::try_from(index).expect("index"))
        .execute(db.pool())
        .await
        .expect("item");
    }
}

/// Allocations and bytes of one whole request for a page of `limit` items.
async fn page_cost(app: &axum::Router, limit: usize) -> (usize, usize) {
    let request = Request::get(format!("/overlay/media-board/items?limit={limit}"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .expect("request");
    let region = Region::new(ALLOCATOR);
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let stats = region.change();

    assert_eq!(status, StatusCode::OK);
    let page: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    let items = page["items"].as_array().expect("items");
    assert_eq!(items.len(), limit);
    assert!(items.iter().all(|item| item["thumbnail"].is_object()));
    (
        stats.allocations + stats.reallocations,
        stats.bytes_allocated,
    )
}

#[tokio::test]
async fn one_more_item_on_the_page_stays_cheap() {
    let dir = tempfile::tempdir().expect("temporary folder");
    let config = Config::from_pairs([
        ("API_URL".to_owned(), "http://127.0.0.1:8099".to_owned()),
        ("MEDIA_URL_SECRET".to_owned(), "secret".to_owned()),
        (
            "MEDIA_STORAGE_DIR".to_owned(),
            dir.path().to_string_lossy().into_owned(),
        ),
    ])
    .expect("configuration");
    let db = Db::open_in_memory(&DbConfig::default())
        .await
        .expect("database");
    seed(&db).await;
    let app = router(AppState::new(
        Arc::new(config),
        Some(db),
        Shutdown::detached(),
    ));

    // The first requests also pay for the prepared statements.
    for limit in [ITEMS / 2, ITEMS] {
        page_cost(&app, limit).await;
    }
    // Two sizes: what a request costs whatever its page cancels out.
    let (half, half_bytes) = page_cost(&app, ITEMS / 2).await;
    let (full, full_bytes) = page_cost(&app, ITEMS).await;
    let allocations = full.saturating_sub(half) / (ITEMS / 2);
    let bytes = full_bytes.saturating_sub(half_bytes) / (ITEMS / 2);
    eprintln!("board page: {allocations} allocations, {bytes} bytes per item ({full} allocations for {ITEMS} items)");

    assert!(allocations > 0, "nothing was counted: the probe is broken");
    assert!(
        allocations <= MAX_ALLOCATIONS_PER_ITEM,
        "{allocations} allocations per board item > {MAX_ALLOCATIONS_PER_ITEM}"
    );
    assert!(
        bytes <= MAX_BYTES_PER_ITEM,
        "{bytes} bytes allocated per board item > {MAX_BYTES_PER_ITEM}"
    );
}
