//! Tests of `POST /overlay/media-board/compose` with board items, through the
//! full router.
//!
//! Only the checks made before the render are covered here: a request they
//! accept is answered `202` and its render runs detached (it fails later on
//! the fake files, which these tests do not wait for).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::http::{Method, StatusCode};
use lc_domain::MediaStatus;
use lc_domain::{GuildRole, MediaAsset, MediaAssetId, MediaBoardItem, MediaBoardItemId, MediaKind};
use serde_json::{json, Value};

use super::guild_tests::{fixed_now, Harness};
use super::media_edit_tests::{asset, item, member_token};

async fn compose(harness: &Harness, token: &str, body: Value) -> (StatusCode, Value) {
    harness
        .call(
            Method::POST,
            "/overlay/media-board/compose",
            Some(token),
            Some(body),
        )
        .await
}

/// A copy of `base` under a new id, hash and file, with its own duration and
/// status.
async fn variant(
    harness: &Harness,
    base: &MediaAsset,
    name: &str,
    duration_sec: Option<i64>,
    status: MediaStatus,
) -> MediaAsset {
    let path = harness.state.config.media_storage_dir.join(name);
    tokio::fs::write(&path, b"0123456789").await.unwrap();
    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: format!("hash-{name}"),
        source_url: format!("https://example.test/{name}"),
        storage_path: path.to_string_lossy().into_owned(),
        duration_sec,
        status,
        ..base.clone()
    };
    harness.db.media_assets().insert(&asset).await.unwrap();
    asset
}

/// One video clip of `source`, from `in_sec` to `out_sec`, at `start`.
fn clip(source: usize, start: f64, in_sec: f64, out_sec: f64) -> Value {
    json!({"source": source, "track": "video", "startSec": start, "inSec": in_sec, "outSec": out_sec})
}

/// The same clip with an edit at `speed`: its rendered length is half the raw
/// source range when the speed is 2.
fn edited_clip(source: usize, start: f64, in_sec: f64, out_sec: f64, speed: f64) -> Value {
    let mut body = clip(source, start, in_sec, out_sec);
    body["edit"] = json!({ "speed": speed });
    body
}

#[tokio::test]
async fn only_ready_items_of_the_guild_board_are_composed() {
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;
    let video = asset(&harness, "a.mp4", MediaKind::Video, "video/mp4").await;
    let ready = item(&harness, &video).await;

    let (status, body) = compose(
        &harness,
        &member,
        json!({"sources": [ready.id.to_canonical()], "recipe": {"clips": [clip(0, 0.0, 0.0, 2.0)]}}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(body["ingestionId"].as_str().is_some(), "{body}");

    let foreign = MediaBoardItem {
        id: MediaBoardItemId::new_v4(),
        guild_id: lc_domain::GuildId::generate(),
        ..ready.clone()
    };
    harness
        .db
        .guilds()
        .create_standalone(&foreign.guild_id, "Ailleurs", fixed_now())
        .await
        .unwrap();
    harness.db.media_board().create(&foreign).await.unwrap();
    let (status, body) = compose(
        &harness,
        &member,
        json!({"sources": [foreign.id.to_canonical()], "recipe": {"clips": [clip(0, 0.0, 0.0, 2.0)]}}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "item_not_found");

    let pending = variant(&harness, &video, "b.mp4", Some(30), MediaStatus::Processing).await;
    let pending = item(&harness, &pending).await;
    let (status, body) = compose(
        &harness,
        &member,
        json!({"sources": [pending.id.to_canonical()], "recipe": {"clips": [clip(0, 0.0, 0.0, 2.0)]}}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "media_not_found");
}

#[tokio::test]
async fn a_stored_duration_bounds_the_clips_and_a_missing_one_waits_for_the_probe() {
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;
    let base = asset(&harness, "a.mp4", MediaKind::Video, "video/mp4").await;

    // A 5 s media cannot give a clip starting at 10 s.
    let short = variant(&harness, &base, "short.mp4", Some(5), MediaStatus::Ready).await;
    let short = item(&harness, &short).await;
    let (status, body) = compose(
        &harness,
        &member,
        json!({"sources": [short.id.to_canonical()], "recipe": {"clips": [clip(0, 0.0, 10.0, 12.0)]}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_payload");

    // No stored duration: the clip is checked once the file is probed.
    let unknown = variant(&harness, &base, "unknown.mp4", Some(0), MediaStatus::Ready).await;
    let unknown = item(&harness, &unknown).await;
    let (status, body) = compose(
        &harness,
        &member,
        json!({"sources": [unknown.id.to_canonical()], "recipe": {"clips": [clip(0, 0.0, 10.0, 12.0)]}}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn a_video_stored_without_its_size_waits_for_the_probe() {
    // Like a missing duration, a missing picture size is checked once the
    // render has probed the file, not refused before it.
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;
    let base = asset(&harness, "a.mp4", MediaKind::Video, "video/mp4").await;
    let sized = variant(&harness, &base, "unsized.mp4", Some(30), MediaStatus::Ready).await;
    let unsized_asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: "hash-unsized-2".to_owned(),
        source_url: "https://example.test/unsized-2.mp4".to_owned(),
        width: None,
        height: None,
        ..sized
    };
    harness
        .db
        .media_assets()
        .insert(&unsized_asset)
        .await
        .unwrap();
    let unsized_item = item(&harness, &unsized_asset).await;

    let (status, body) = compose(
        &harness,
        &member,
        json!({"sources": [unsized_item.id.to_canonical()], "recipe": {"clips": [clip(0, 0.0, 0.0, 2.0)]}}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn a_large_compose_body_is_not_refused_by_the_global_body_limit() {
    // A montage carries one recipe per clip and each may carry a base64 PNG
    // annotation overlay: a real body can exceed the global 1 MiB limit.
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;
    let overlay = "A".repeat(1536 * 1024);
    let body = json!({
        "sources": ["0198a0d2-0000-7000-8000-000000000000"],
        "recipe": {"clips": [{
            "source": 0, "track": "video", "startSec": 0.0, "inSec": 0.0, "outSec": 2.0,
            "edit": {"overlay": {"png": overlay, "width": 320, "height": 240}},
        }]}
    });
    let (status, body) = compose(&harness, &member, body).await;
    assert_ne!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "le corps de montage ne doit pas être refusé par la limite globale : {body}"
    );
}

/// A compose body whose serialized JSON is exactly `size` bytes: one clip
/// whose annotation overlay is padded to reach the size.
fn compose_body_of_size(size: usize) -> Value {
    let body_with = |overlay: &str| {
        json!({
            "sources": ["0198a0d2-0000-7000-8000-000000000000"],
            "recipe": {"clips": [{
                "source": 0, "track": "video", "startSec": 0.0, "inSec": 0.0, "outSec": 2.0,
                "edit": {"overlay": {"png": overlay, "width": 320, "height": 240}},
            }]}
        })
    };
    let empty = body_with("").to_string().len();
    let body = body_with(&"A".repeat(size - empty));
    assert_eq!(body.to_string().len(), size);
    body
}

#[tokio::test]
async fn a_compose_body_is_accepted_up_to_99_mb_and_refused_above() {
    // Cloudflare refuses a request body above 100 MB in front of the server:
    // the route accepts up to 99 MB (decimal) so every accepted export passes.
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;

    let (status, body) = compose(&harness, &member, compose_body_of_size(99_000_000)).await;
    assert_ne!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "un montage de 99 Mo doit passer la limite : {body}"
    );

    let (status, _) = compose(&harness, &member, compose_body_of_size(99_000_001)).await;
    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "un montage au-delà de 99 Mo est refusé"
    );
}

#[tokio::test]
async fn a_montage_of_the_maximum_number_of_clips_is_accepted() {
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;
    let video = asset(&harness, "a.mp4", MediaKind::Video, "video/mp4").await;
    let ready = item(&harness, &video).await;
    let count = lc_media::compose::MAX_CLIPS;

    let sources = vec![ready.id.to_canonical(); count];
    let clips: Vec<Value> = (0..count)
        .map(|index| clip(index, index as f64, 0.0, 1.0))
        .collect();
    let body = json!({"sources": sources, "recipe": {"clips": clips}});
    assert!(
        body.to_string().len() > 4096,
        "le corps dépasse quelques Kio"
    );
    let (status, body) = compose(&harness, &member, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn an_edited_clip_is_measured_at_its_rendered_length() {
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;
    let video = asset(&harness, "a.mp4", MediaKind::Video, "video/mp4").await;
    let ready = item(&harness, &video).await;

    // The raw source range is 0..10 and would overlap the clip at 7 s, but the
    // edit at speed 2 renders 0..5: the montage is valid.
    let body = json!({
        "sources": [ready.id.to_canonical()],
        "recipe": {"clips": [
            edited_clip(0, 0.0, 0.0, 10.0, 2.0),
            clip(0, 7.0, 0.0, 2.0),
        ]}
    });
    let (status, body) = compose(&harness, &member, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn an_edited_clip_that_really_overlaps_is_still_refused() {
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;
    let video = asset(&harness, "a.mp4", MediaKind::Video, "video/mp4").await;
    let ready = item(&harness, &video).await;

    // 0..10 at speed 2 ends at 5 s: the clip starting at 3 s really overlaps.
    let body = json!({
        "sources": [ready.id.to_canonical()],
        "recipe": {"clips": [
            edited_clip(0, 0.0, 0.0, 10.0, 2.0),
            clip(0, 3.0, 0.0, 2.0),
        ]}
    });
    let (status, body) = compose(&harness, &member, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_payload");
}

#[tokio::test]
async fn an_overlap_after_an_unplannable_edit_is_still_refused() {
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;
    let base = asset(&harness, "a.mp4", MediaKind::Video, "video/mp4").await;
    let unknown = variant(&harness, &base, "unknown.mp4", None, MediaStatus::Ready).await;
    let unknown = item(&harness, &unknown).await;

    // The GIF edit of the first clip cannot be planned before the probe (its
    // duration is unknown), the second edited clip really overlaps it.
    let body = json!({
        "sources": [unknown.id.to_canonical()],
        "recipe": {"clips": [
            {
                "source": 0, "track": "video", "startSec": 0.0, "inSec": 0.0,
                "outSec": 2.0, "edit": {"output": "gif"},
            },
            edited_clip(0, 1.0, 0.0, 4.0, 2.0),
        ]}
    });
    let (status, body) = compose(&harness, &member, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_payload");
}

#[tokio::test]
async fn an_edited_clip_of_a_media_without_stored_duration_is_measured_too() {
    // Uploads and media stored without a duration are probed by the task; the
    // early check must still measure an edited clip at its rendered length.
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;
    let base = asset(&harness, "a.mp4", MediaKind::Video, "video/mp4").await;
    let unknown = variant(&harness, &base, "unknown.mp4", None, MediaStatus::Ready).await;
    let unknown = item(&harness, &unknown).await;

    let body = json!({
        "sources": [unknown.id.to_canonical()],
        "recipe": {"clips": [
            edited_clip(0, 0.0, 0.0, 10.0, 2.0),
            clip(0, 7.0, 0.0, 2.0),
        ]}
    });
    let (status, body) = compose(&harness, &member, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn an_edit_is_refused_early_only_against_a_stored_duration() {
    let harness = Harness::new().await;
    let member = member_token(&harness, GuildRole::Member, "Bob").await;
    let base = asset(&harness, "a.mp4", MediaKind::Video, "video/mp4").await;
    let mut gif = clip(0, 0.0, 0.0, 2.0);
    gif["edit"] = json!({"output": "gif"});

    // 120 s stored: a GIF of the whole media passes the 60 s limit.
    let long = variant(&harness, &base, "long.mp4", Some(120), MediaStatus::Ready).await;
    let long = item(&harness, &long).await;
    let (status, body) = compose(
        &harness,
        &member,
        json!({"sources": [long.id.to_canonical()], "recipe": {"clips": [gif.clone()]}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_payload");

    // No stored duration: only the render, after probing, can tell.
    let unknown = variant(&harness, &base, "unknown.mp4", None, MediaStatus::Ready).await;
    let unknown = item(&harness, &unknown).await;
    let (status, body) = compose(
        &harness,
        &member,
        json!({"sources": [unknown.id.to_canonical()], "recipe": {"clips": [gif]}}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}
