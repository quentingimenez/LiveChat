//! Thumbnails of the queue history (`GET /overlay/queue/history`), through the
//! full router.
//!
//! What this file protects: a history row carries the picture of the media it
//! played (the cover of a video or of an audio, an image itself), as a signed
//! URL the member's overlay can load, and that URL opens nothing else — neither
//! the played media itself, nor a picture of another guild, nor a media the
//! guild never played.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::http::{Method, StatusCode};
use lc_domain::rights::{Action, RightsRole, Surface};
use lc_domain::{GuildRole, JobStatus, MediaAsset, MediaAssetId, MediaKind, MediaStatus};
use serde_json::Value;
use time::Duration;

use super::guild_admin_tests::{playback_job, seed_job};
use super::guild_tests::{fixed_now, token, Harness};

/// Secret of the harness (`MEDIA_URL_SECRET` in `guild_tests::test_config`).
const SECRET: &[u8] = b"secret-test-guild";

/// A ready asset of `size_bytes` bytes whose file lives in the media directory.
async fn asset(
    harness: &Harness,
    name: &str,
    kind: MediaKind,
    mime: &str,
    size_bytes: i64,
) -> MediaAsset {
    let path = harness.media_path(name);
    std::fs::write(&path, vec![b'x'; usize::try_from(size_bytes).unwrap()]).unwrap();
    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: format!("hash-{name}"),
        source_url: format!("https://example.test/{name}"),
        source_title: None,
        kind,
        mime: mime.to_owned(),
        duration_sec: (kind != MediaKind::Image).then_some(10),
        duration_cs: (kind != MediaKind::Image).then_some(1000),
        width: Some(if kind == MediaKind::Image { 480 } else { 1280 }),
        height: Some(if kind == MediaKind::Image { 270 } else { 720 }),
        is_vertical: false,
        crop: None,
        storage_path: path.to_string_lossy().into_owned(),
        size_bytes,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: fixed_now(),
        expires_at: fixed_now() + Duration::days(1),
        created_at: fixed_now(),
    };
    harness.db.media_assets().insert(&asset).await.unwrap();
    asset
}

/// A video with its cover, as the background cover task leaves them.
async fn video_with_cover(harness: &Harness, name: &str) -> (MediaAsset, MediaAsset) {
    let video = asset(
        harness,
        &format!("{name}.mp4"),
        MediaKind::Video,
        "video/mp4",
        64,
    )
    .await;
    let cover = asset(
        harness,
        &format!("{name}.cover.jpg"),
        MediaKind::Image,
        "image/jpeg",
        37,
    )
    .await;
    harness
        .db
        .media_assets()
        .set_cover(video.id, Some(cover.id))
        .await
        .unwrap();
    (video, cover)
}

/// Records a finished play of `media` in the harness guild, `seconds_ago`.
async fn played(harness: &Harness, media: Option<&MediaAsset>, seconds_ago: i64) {
    let job = playback_job(
        &harness.guild_id,
        JobStatus::Done,
        media.map(|media| media.id),
        Some(fixed_now() - Duration::seconds(seconds_ago)),
    );
    seed_job(harness, &job).await;
}

async fn admin_join(harness: &Harness) -> Value {
    harness
        .join(&harness.server_invite(GuildRole::Admin).await, "Alice")
        .await
}

async fn history(harness: &Harness, token: &str) -> Vec<Value> {
    let (status, body) = harness
        .call(Method::GET, "/overlay/queue/history", Some(token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["items"].as_array().unwrap().clone()
}

/// Path and query of a signed URL (the harness API origin ends with `8099`).
fn path_of(url: &str) -> &str {
    url.split_once("8099").map(|(_, rest)| rest).unwrap()
}

/// A board-namespace URL of `asset` signed for `client`, as the server signs it.
fn signed_uri(asset: &MediaAsset, client: &Value) -> String {
    let exp = u64::try_from(fixed_now().unix_timestamp()).unwrap() + 600;
    let url = crate::media_url::sign_board_url(
        SECRET,
        "http://127.0.0.1:8099",
        &asset.id.to_canonical(),
        client["clientId"].as_str().unwrap(),
        exp,
    )
    .unwrap();
    path_of(&url).to_owned()
}

async fn get_status(harness: &Harness, uri: &str) -> StatusCode {
    harness.call(Method::GET, uri, None, None).await.0
}

#[tokio::test]
async fn a_played_video_shows_its_cover_in_the_history() {
    let harness = Harness::new().await;
    let admin = admin_join(&harness).await;
    let (video, cover) = video_with_cover(&harness, "clip").await;
    played(&harness, Some(&video), 30).await;

    let items = history(&harness, &token(&admin)).await;
    let thumbnail = &items[0]["thumbnail"];
    assert_eq!(thumbnail["width"], 480, "{thumbnail}");
    assert_eq!(thumbnail["height"], 270);
    // The cover keeps its URL when it is rewritten: its size is its version.
    assert_eq!(thumbnail["version"], 37);
    let url = thumbnail["url"].as_str().expect("URL de la miniature");
    assert!(
        url.contains(&cover.id.to_canonical()),
        "la miniature est la cover, pas la vidéo : {url}"
    );
    assert!(!url.contains(&video.id.to_canonical()));

    // The media was played once: it is on no board, and its picture is served.
    assert_eq!(items[0]["origin"], "once");
    assert_eq!(get_status(&harness, path_of(url)).await, StatusCode::OK);
}

#[tokio::test]
async fn a_played_image_is_its_own_thumbnail_and_an_audio_shows_its_cover() {
    let harness = Harness::new().await;
    let admin = admin_join(&harness).await;
    let image = asset(&harness, "photo.png", MediaKind::Image, "image/png", 21).await;
    let audio = asset(&harness, "song.mp3", MediaKind::Audio, "audio/mpeg", 50).await;
    let art = asset(
        &harness,
        "song.cover.jpg",
        MediaKind::Image,
        "image/jpeg",
        12,
    )
    .await;
    harness
        .db
        .media_assets()
        .set_cover(audio.id, Some(art.id))
        .await
        .unwrap();
    played(&harness, Some(&image), 10).await;
    played(&harness, Some(&audio), 20).await;

    let items = history(&harness, &token(&admin)).await;
    let image_url = items[0]["thumbnail"]["url"].as_str().expect("image");
    assert!(image_url.contains(&image.id.to_canonical()), "{image_url}");
    assert_eq!(items[0]["thumbnail"]["version"], 21);
    assert_eq!(items[0]["thumbnail"]["width"], 480);
    assert_eq!(
        get_status(&harness, path_of(image_url)).await,
        StatusCode::OK
    );

    let audio_url = items[1]["thumbnail"]["url"].as_str().expect("pochette");
    assert!(audio_url.contains(&art.id.to_canonical()), "{audio_url}");
    assert_eq!(items[1]["thumbnail"]["version"], 12);
    assert_eq!(
        get_status(&harness, path_of(audio_url)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_row_without_a_ready_picture_has_no_thumbnail() {
    let harness = Harness::new().await;
    let admin = admin_join(&harness).await;
    // A direct text, a video whose cover was never made, an audio without
    // artwork and a video whose cover is not ready: none has a picture.
    played(&harness, None, 10).await;
    let bare = asset(&harness, "bare.mp4", MediaKind::Video, "video/mp4", 64).await;
    played(&harness, Some(&bare), 20).await;
    let audio = asset(&harness, "bare.mp3", MediaKind::Audio, "audio/mpeg", 50).await;
    played(&harness, Some(&audio), 30).await;
    let (video, cover) = video_with_cover(&harness, "pending-cover").await;
    sqlx::query("UPDATE media_assets SET status = 'FAILED' WHERE id = ?")
        .bind(cover.id.to_canonical())
        .execute(harness.db.pool())
        .await
        .unwrap();
    played(&harness, Some(&video), 40).await;
    // An image that failed is not shown either.
    let broken = asset(&harness, "broken.png", MediaKind::Image, "image/png", 9).await;
    sqlx::query("UPDATE media_assets SET status = 'FAILED' WHERE id = ?")
        .bind(broken.id.to_canonical())
        .execute(harness.db.pool())
        .await
        .unwrap();
    played(&harness, Some(&broken), 50).await;

    let items = history(&harness, &token(&admin)).await;
    assert_eq!(items.len(), 5);
    for item in &items {
        assert!(
            item.as_object().unwrap().contains_key("thumbnail"),
            "{item}"
        );
        assert_eq!(item["thumbnail"], Value::Null, "{item}");
    }
}

#[tokio::test]
async fn the_queue_itself_carries_no_thumbnail() {
    // The queue payload is shared with the admin console, which has no overlay
    // client to sign a URL for: only the history rows get a picture.
    let harness = Harness::new().await;
    let admin = admin_join(&harness).await;
    let (video, _cover) = video_with_cover(&harness, "queued").await;
    seed_job(
        &harness,
        &playback_job(&harness.guild_id, JobStatus::Pending, Some(video.id), None),
    )
    .await;

    let (status, body) = harness
        .call(Method::GET, "/overlay/queue", Some(&token(&admin)), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending = &body["pending"][0];
    assert_eq!(pending["mediaAssetId"], video.id.to_canonical());
    assert!(!pending.as_object().unwrap().contains_key("thumbnail"));
}

#[tokio::test]
async fn a_history_picture_url_opens_nothing_but_that_picture() {
    let harness = Harness::new().await;
    let admin = admin_join(&harness).await;
    let (video, cover) = video_with_cover(&harness, "clip").await;
    played(&harness, Some(&video), 30).await;
    // The reference: the cover itself is served to a member of the guild.
    assert_eq!(
        get_status(&harness, &signed_uri(&cover, &admin)).await,
        StatusCode::OK
    );

    // The played video is not on the board: a signed board URL of the video
    // itself stays refused, the history only opens its picture.
    assert_eq!(
        get_status(&harness, &signed_uri(&video, &admin)).await,
        StatusCode::NOT_FOUND
    );

    // A picture nobody played, and the cover of a video nobody played.
    let stray = asset(&harness, "stray.png", MediaKind::Image, "image/png", 5).await;
    assert_eq!(
        get_status(&harness, &signed_uri(&stray, &admin)).await,
        StatusCode::NOT_FOUND
    );
    let (_unplayed, unplayed_cover) = video_with_cover(&harness, "unplayed").await;
    assert_eq!(
        get_status(&harness, &signed_uri(&unplayed_cover, &admin)).await,
        StatusCode::NOT_FOUND
    );

    // Another guild never played it: its member gets nothing, even with a URL
    // signed for its own client.
    let elsewhere = harness.second_guild("Autre guilde").await;
    let stranger = harness
        .join(
            &harness.invite_for(&elsewhere, GuildRole::Admin).await,
            "Zoé",
        )
        .await;
    assert_eq!(
        get_status(&harness, &signed_uri(&cover, &stranger)).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_history_picture_follows_the_view_queue_right_not_the_board() {
    let harness = Harness::new().await;
    let admin = admin_join(&harness).await;
    let (video, cover) = video_with_cover(&harness, "clip").await;
    played(&harness, Some(&video), 30).await;
    let guest = harness
        .invite_and_join(&token(&admin), "guest", "Max")
        .await;

    // The guild hides its board from guests: the history, which the guest may
    // still read, keeps its pictures.
    sqlx::query("UPDATE guilds SET guests_can_view_board = 0 WHERE id = ?")
        .bind(harness.guild_id.as_str())
        .execute(harness.db.pool())
        .await
        .unwrap();
    let items = history(&harness, &token(&guest)).await;
    let url = items[0]["thumbnail"]["url"].as_str().expect("miniature");
    assert_eq!(get_status(&harness, path_of(url)).await, StatusCode::OK);
    assert_eq!(
        get_status(&harness, &signed_uri(&cover, &guest)).await,
        StatusCode::OK
    );

    // Without the right to read the queue, the picture is refused as the
    // hidden board refuses it.
    let mut rights = harness.state.rights.snapshot();
    rights.set_override(
        Surface::Overlay,
        Action::ViewQueue,
        RightsRole::Guest,
        false,
    );
    harness.state.rights.replace(rights);
    assert_eq!(
        get_status(&harness, &signed_uri(&cover, &guest)).await,
        StatusCode::FORBIDDEN
    );
    // The admin keeps it.
    assert_eq!(
        get_status(&harness, &signed_uri(&cover, &admin)).await,
        StatusCode::OK
    );
}
