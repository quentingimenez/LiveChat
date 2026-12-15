//! `GET /overlay/media-board/media/{assetId}/card`, the card-size copy of a
//! board picture, through the full router.
//!
//! Protects: a picture larger than a card is answered by its copy (384x240,
//! JPEG for a JPEG, PNG otherwise), made once and then read from
//! `<media>/cards/` without running ffmpeg again; a picture no larger than a
//! card, and one whose copy cannot be made, are answered whole, exactly like
//! the media route, so a card never stays empty; a picture rewritten in place
//! never gets the copy of the old one; a video, an audio or a live have no
//! card; the signature checks are the media route's.
//!
//! The tests marked `needs ffmpeg` run the real ffmpeg found on the `PATH`
//! (classified `local` in `scripts/release/ignored-nightly-tests.json`, run on
//! every pull request by `.github/workflows/media-ffmpeg.yml`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use lc_db::{Db, DbConfig};
use lc_domain::{
    FixedClock, GuildId, MediaAsset, MediaAssetId, MediaBoardItem, MediaBoardItemId, MediaKind,
    MediaStatus, OverlayClient, OverlayClientId, OverlaySessionMode,
};
use lc_media::card_picture::{card_cache_path, modified_ms, CardFormat, CARD_CACHE_DIR};
use lc_media::thumbnail::image_dimensions;
use serde_json::Value;
use tempfile::TempDir;
use time::{Duration, UtcDateTime};
use tower::ServiceExt as _;

use crate::app::AppState;
use crate::config::Config;
use crate::shutdown::Shutdown;

use super::auth;

/// HMAC secret of these tests (never used in production).
const MEDIA_SECRET: &str = "secret-media-card-test";

/// A binary that does not exist: any ffmpeg run fails at once.
const NO_FFMPEG: &str = "lc-ffmpeg-absent-for-this-test";

fn fixed_now() -> UtcDateTime {
    time::macros::utc_datetime!(2026-12-15 12:00:00)
}

fn fixed_now_secs() -> u64 {
    u64::try_from(fixed_now().unix_timestamp()).unwrap()
}

/// Which route of an asset a request targets.
#[derive(Clone, Copy)]
enum Route {
    Media,
    Card,
}

/// A guild with one active device, its media directory and the full router.
struct Scene {
    dir: TempDir,
    app: Router,
    db: Db,
    guild_id: GuildId,
    client: OverlayClient,
}

impl Scene {
    /// `ffmpeg`: the configured binary (`FFMPEG_BINARY`), `None` for the one
    /// of the `PATH`.
    async fn new(ffmpeg: Option<&str>) -> Self {
        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("media");
        std::fs::create_dir_all(&media_dir).unwrap();
        let mut pairs = vec![
            ("API_URL".to_owned(), "http://127.0.0.1:8099".to_owned()),
            ("MEDIA_URL_SECRET".to_owned(), MEDIA_SECRET.to_owned()),
            (
                "MEDIA_STORAGE_DIR".to_owned(),
                media_dir.to_string_lossy().into_owned(),
            ),
        ];
        if let Some(ffmpeg) = ffmpeg {
            pairs.push(("FFMPEG_BINARY".to_owned(), ffmpeg.to_owned()));
        }
        let config = Config::from_pairs(pairs).unwrap();
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        let clock: Arc<dyn lc_domain::Clock> = Arc::new(FixedClock::new(fixed_now()));
        let state = AppState::new(Arc::new(config), Some(db.clone()), Shutdown::detached())
            .with_clock(clock);
        let guild_id = GuildId::generate();
        db.guilds()
            .create_standalone(&guild_id, "Les Sardines", fixed_now())
            .await
            .unwrap();
        let client = OverlayClient {
            id: OverlayClientId::new_v4(),
            guild_id: guild_id.clone(),
            label: "media-card-test".to_owned(),
            token_hash: auth::hash_token("media-card-token"),
            session_mode: OverlaySessionMode::Normal,
            default_author_name: None,
            default_author_image: None,
            created_by_discord_user_id: None,
            device_hash: None,
            last_seen_at: None,
            created_at: fixed_now(),
            revoked_at: None,
        };
        db.overlay_clients().create(&client).await.unwrap();
        let app = crate::app::router(state);
        Self {
            dir,
            app,
            db,
            guild_id,
            client,
        }
    }

    /// Path of a file in the server's media directory.
    fn media_path(&self, name: &str) -> PathBuf {
        self.dir.path().join("media").join(name)
    }

    /// The server's card directory.
    fn cards_dir(&self) -> PathBuf {
        self.dir.path().join("media").join(CARD_CACHE_DIR)
    }

    /// Files of the card directory.
    fn cards(&self) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(self.cards_dir()) else {
            return Vec::new();
        };
        entries.flatten().map(|entry| entry.path()).collect()
    }

    /// Where the server keeps the card of `asset`, for its file as it is now.
    fn card_path(&self, asset: &MediaAsset) -> PathBuf {
        let file = Path::new(&asset.storage_path);
        let metadata = std::fs::metadata(file).unwrap();
        card_cache_path(
            &std::fs::canonicalize(self.dir.path().join("media")).unwrap(),
            &asset.id.to_canonical(),
            metadata.len(),
            modified_ms(&metadata).unwrap(),
            CardFormat::for_mime(&asset.mime),
        )
    }

    /// A READY asset of `kind` on the guild's board, stored in `file`, with
    /// the size the pipeline recorded for it.
    async fn on_board(
        &self,
        file: &Path,
        kind: MediaKind,
        mime: &str,
        size: Option<(u32, u32)>,
    ) -> MediaAsset {
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: format!("hash-{}", file.display()),
            source_url: "https://example.test/media".to_owned(),
            source_title: None,
            kind,
            mime: mime.to_owned(),
            duration_sec: None,
            duration_cs: None,
            width: size.map(|(width, _)| i64::from(width)),
            height: size.map(|(_, height)| i64::from(height)),
            is_vertical: false,
            crop: None,
            storage_path: file.to_string_lossy().into_owned(),
            size_bytes: i64::try_from(std::fs::metadata(file).unwrap().len()).unwrap(),
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: fixed_now(),
            expires_at: fixed_now() + Duration::days(36_500),
            created_at: fixed_now(),
        };
        self.db.media_assets().insert(&asset).await.unwrap();
        let item = MediaBoardItem {
            id: MediaBoardItemId::new_v4(),
            guild_id: self.guild_id.clone(),
            media_asset_id: asset.id,
            title: Some("Image".to_owned()),
            message: None,
            created_by_discord_user_id: None,
            created_by_name: None,
            created_at: fixed_now(),
            artwork_asset_id: None,
            artwork_on_overlay: false,
            display_duration_sec: None,
            display_scale_percent: None,
            start_offset_cs: None,
        };
        self.db.media_board().create(&item).await.unwrap();
        asset
    }

    /// Signed board URL of `asset` for the scene's device.
    fn uri(&self, asset: &MediaAsset, route: Route) -> String {
        self.uri_signed(asset, route, &self.client.id.to_canonical(), 600)
    }

    /// Board URL of `asset` signed for `signer`, expiring `ttl_sec` from now,
    /// and presented by the scene's device.
    fn uri_signed(&self, asset: &MediaAsset, route: Route, signer: &str, ttl_sec: i64) -> String {
        let exp = u64::try_from(i64::try_from(fixed_now_secs()).unwrap() + ttl_sec).unwrap();
        let asset_key = asset.id.to_canonical();
        let client_key = self.client.id.to_canonical();
        let sig =
            crate::media_url::sign_board(MEDIA_SECRET.as_bytes(), &asset_key, signer, exp).unwrap();
        let suffix = match route {
            Route::Media => "",
            Route::Card => "/card",
        };
        format!(
            "/overlay/media-board/media/{asset_key}{suffix}?clientId={client_key}&exp={exp}&sig={sig}"
        )
    }

    async fn send(
        &self,
        method: Method,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let response = self
            .app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, headers, body.to_vec())
    }
}

fn error_code(body: &[u8]) -> Value {
    serde_json::from_slice::<Value>(body).unwrap()["error"].clone()
}

/// Bytes that are not a picture: enough for the routes that never decode.
fn filler(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8 ^ seed).collect()
}

#[tokio::test]
async fn a_picture_no_larger_than_a_card_is_served_as_it_is() {
    // No ffmpeg at all: nothing must be run for a picture this small.
    let scene = Scene::new(Some(NO_FFMPEG)).await;
    let file = scene.media_path("petite.png");
    let bytes = filler(2_048, 0);
    std::fs::write(&file, &bytes).unwrap();
    let asset = scene
        .on_board(&file, MediaKind::Image, "image/png", Some((384, 240)))
        .await;

    let (status, headers, body) = scene
        .send(Method::GET, &scene.uri(&asset, Route::Card), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, bytes, "the picture itself, byte for byte");
    let (_, media_headers, _) = scene
        .send(Method::GET, &scene.uri(&asset, Route::Media), &[])
        .await;
    for name in [
        header::CONTENT_TYPE,
        header::ACCEPT_RANGES,
        header::CACHE_CONTROL,
        header::CONTENT_LENGTH,
    ] {
        assert_eq!(headers.get(&name), media_headers.get(&name), "{name}");
    }
    assert!(
        scene.cards().is_empty(),
        "no copy is kept of a small picture"
    );
}

#[tokio::test]
async fn a_card_already_made_is_served_without_running_ffmpeg() {
    let scene = Scene::new(Some(NO_FFMPEG)).await;
    let file = scene.media_path("grande.jpg");
    let original = filler(50_000, 0);
    std::fs::write(&file, &original).unwrap();
    let asset = scene
        .on_board(&file, MediaKind::Image, "image/jpeg", Some((1_280, 720)))
        .await;
    let card = filler(3_000, 0x5A);
    let card_path = scene.card_path(&asset);
    assert_eq!(card_path.extension().unwrap(), "jpg");
    std::fs::create_dir_all(scene.cards_dir()).unwrap();
    std::fs::write(&card_path, &card).unwrap();

    let (status, headers, body) = scene
        .send(Method::GET, &scene.uri(&asset, Route::Card), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, card, "the kept copy, not the picture");
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(headers[header::CONTENT_LENGTH], "3000");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
    // Kept by the client until the signed URL expires, like the media.
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=600, immutable"
    );

    let (status, headers, body) = scene
        .send(
            Method::GET,
            &scene.uri(&asset, Route::Card),
            &[("range", "bytes=10-19")],
        )
        .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, card[10..20]);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes 10-19/3000");

    let (status, headers, body) = scene
        .send(Method::HEAD, &scene.uri(&asset, Route::Card), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(headers[header::CONTENT_LENGTH], "3000");

    // The media route still serves the picture whole.
    let (status, _, body) = scene
        .send(Method::GET, &scene.uri(&asset, Route::Media), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, original);
}

#[tokio::test]
async fn the_copy_of_a_png_is_a_png() {
    let scene = Scene::new(Some(NO_FFMPEG)).await;
    let file = scene.media_path("transparente.png");
    std::fs::write(&file, filler(20_000, 0)).unwrap();
    // A picture whose size the pipeline did not record still gets a copy.
    let asset = scene
        .on_board(&file, MediaKind::Image, "image/png", None)
        .await;
    let card_path = scene.card_path(&asset);
    assert_eq!(card_path.extension().unwrap(), "png");
    std::fs::create_dir_all(scene.cards_dir()).unwrap();
    std::fs::write(&card_path, filler(900, 0x33)).unwrap();

    let (status, headers, body) = scene
        .send(Method::GET, &scene.uri(&asset, Route::Card), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(body, filler(900, 0x33));
}

#[tokio::test]
async fn a_picture_whose_copy_cannot_be_made_is_served_whole() {
    let scene = Scene::new(Some(NO_FFMPEG)).await;
    let file = scene.media_path("grande.png");
    let bytes = filler(30_000, 0);
    std::fs::write(&file, &bytes).unwrap();
    let asset = scene
        .on_board(&file, MediaKind::Image, "image/png", Some((1_800, 1_200)))
        .await;

    for method in [Method::GET, Method::HEAD] {
        let (status, headers, body) = scene
            .send(method.clone(), &scene.uri(&asset, Route::Card), &[])
            .await;
        assert_eq!(status, StatusCode::OK, "{method}");
        assert_eq!(headers[header::CONTENT_TYPE], "image/png", "{method}");
        assert_eq!(headers[header::CONTENT_LENGTH], "30000", "{method}");
        if method == Method::GET {
            assert_eq!(body, bytes, "the card still shows the picture");
        }
    }
    assert!(scene.cards().is_empty(), "a failed run leaves no file");
}

#[tokio::test]
async fn a_picture_rewritten_in_place_never_gets_the_copy_of_the_old_one() {
    let scene = Scene::new(Some(NO_FFMPEG)).await;
    let file = scene.media_path("pochette.cover.jpg");
    std::fs::write(&file, filler(40_000, 0)).unwrap();
    let asset = scene
        .on_board(&file, MediaKind::Image, "image/jpeg", Some((1_280, 720)))
        .await;
    let old_card = filler(2_500, 0x11);
    std::fs::create_dir_all(scene.cards_dir()).unwrap();
    std::fs::write(scene.card_path(&asset), &old_card).unwrap();
    let (_, _, body) = scene
        .send(Method::GET, &scene.uri(&asset, Route::Card), &[])
        .await;
    assert_eq!(body, old_card);

    // The editor writes another frame over the same cover file.
    let rewritten = filler(41_000, 0x77);
    std::fs::write(&file, &rewritten).unwrap();
    let (status, _, body) = scene
        .send(Method::GET, &scene.uri(&asset, Route::Card), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(body, old_card, "the old picture's copy must not come back");
    // Without ffmpeg the new copy cannot be made: the new picture, whole.
    assert_eq!(body, rewritten);
}

#[tokio::test]
async fn only_a_picture_has_a_card() {
    let scene = Scene::new(Some(NO_FFMPEG)).await;
    let mut refused = Vec::new();
    for (name, kind, mime) in [
        ("clip.mp4", MediaKind::Video, "video/mp4"),
        ("son.mp3", MediaKind::Audio, "audio/mpeg"),
    ] {
        let file = scene.media_path(name);
        std::fs::write(&file, b"0123456789").unwrap();
        refused.push((name, scene.on_board(&file, kind, mime, None).await));
    }
    for (name, asset) in &refused {
        for method in [Method::GET, Method::HEAD] {
            let (status, _, body) = scene
                .send(method.clone(), &scene.uri(asset, Route::Card), &[])
                .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {name}");
            if method == Method::GET {
                assert_eq!(error_code(&body), "media_not_found", "{name}");
            }
        }
        // The media route is unchanged: it still serves the file.
        let (status, _, body) = scene
            .send(Method::GET, &scene.uri(asset, Route::Media), &[])
            .await;
        assert_eq!(status, StatusCode::OK, "media route {name}");
        assert_eq!(body, b"0123456789");
    }
    assert!(scene.cards().is_empty());
}

#[tokio::test]
async fn the_card_route_refuses_what_the_media_route_refuses() {
    let scene = Scene::new(Some(NO_FFMPEG)).await;
    let file = scene.media_path("grande.jpg");
    std::fs::write(&file, filler(10_000, 0)).unwrap();
    let asset = scene
        .on_board(&file, MediaKind::Image, "image/jpeg", Some((1_280, 720)))
        .await;
    // A picture that is on no board of the guild.
    let stray_file = scene.media_path("ailleurs.jpg");
    std::fs::write(&stray_file, filler(10_000, 1)).unwrap();
    let mut stray = scene
        .on_board(
            &stray_file,
            MediaKind::Image,
            "image/jpeg",
            Some((1_280, 720)),
        )
        .await;
    stray.id = MediaAssetId::new_v4();

    let own = scene.client.id.to_canonical();
    let other_device = OverlayClientId::new_v4().to_canonical();
    let unsigned = |route: Route| {
        let full = scene.uri(&asset, route);
        full.split("&sig=").next().unwrap().to_owned()
    };
    let cases: Vec<(&str, String, String)> = vec![
        (
            "no signature",
            unsigned(Route::Card),
            unsigned(Route::Media),
        ),
        (
            "signed for another device",
            scene.uri_signed(&asset, Route::Card, &other_device, 600),
            scene.uri_signed(&asset, Route::Media, &other_device, 600),
        ),
        (
            "expired",
            scene.uri_signed(&asset, Route::Card, &own, -1),
            scene.uri_signed(&asset, Route::Media, &own, -1),
        ),
        (
            "beyond the longest validity",
            scene.uri_signed(&asset, Route::Card, &own, 200_000),
            scene.uri_signed(&asset, Route::Media, &own, 200_000),
        ),
        (
            "unknown asset",
            scene.uri(&stray, Route::Card),
            scene.uri(&stray, Route::Media),
        ),
    ];
    for (name, card_uri, media_uri) in cases {
        let (card_status, _, card_body) = scene.send(Method::GET, &card_uri, &[]).await;
        let (media_status, _, media_body) = scene.send(Method::GET, &media_uri, &[]).await;
        assert!(
            card_status.is_client_error(),
            "{name}: the card route answered {card_status}"
        );
        assert_eq!(card_status, media_status, "{name}");
        assert_eq!(error_code(&card_body), error_code(&media_body), "{name}");
    }
    // And the rightly signed URL is served.
    let (status, _, _) = scene
        .send(Method::GET, &scene.uri(&asset, Route::Card), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
}

// --- With the real ffmpeg -------------------------------------------------

/// Runs ffmpeg to make a test file.
fn ffmpeg(args: &[&str], output: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-y", "-hide_banner", "-v", "error"])
        .args(args)
        .arg(output)
        .status()
        .expect("ffmpeg lancé");
    assert!(status.success(), "ffmpeg {args:?}");
}

/// A still test picture of `size` (`WxH`).
fn make_picture(output: &Path, size: &str, pixel_format: &str) {
    let source = format!("testsrc2=size={size}:rate=1:duration=1");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            &source,
            "-frames:v",
            "1",
            "-pix_fmt",
            pixel_format,
        ],
        output,
    );
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_large_picture_is_reduced_to_a_card_once_and_kept() {
    let scene = Scene::new(None).await;
    for (name, mime, size, pixel_format, dimensions) in [
        // Landscape, portrait and a wide strip: all fill the same box.
        (
            "paysage.jpg",
            "image/jpeg",
            "1280x720",
            "yuvj420p",
            (1_280, 720),
        ),
        ("portrait.png", "image/png", "540x960", "rgba", (540, 960)),
        (
            "bandeau.png",
            "image/png",
            "1800x300",
            "rgb24",
            (1_800, 300),
        ),
    ] {
        let file = scene.media_path(name);
        make_picture(&file, size, pixel_format);
        let source_len = std::fs::metadata(&file).unwrap().len();
        let asset = scene
            .on_board(&file, MediaKind::Image, mime, Some(dimensions))
            .await;

        let (status, headers, body) = scene
            .send(Method::GET, &scene.uri(&asset, Route::Card), &[])
            .await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(headers[header::CONTENT_TYPE], mime, "{name}");
        assert_eq!(image_dimensions(&body), Some((384, 240)), "{name}");
        assert!(
            (body.len() as u64) < source_len,
            "{name}: a {}-byte card for a {source_len}-byte picture",
            body.len()
        );

        // The copy is kept where the route looks for it, and read back as is.
        let kept = scene.card_path(&asset);
        assert_eq!(std::fs::read(&kept).unwrap(), body, "{name}");
        let made_at = std::fs::metadata(&kept).unwrap().modified().unwrap();
        let (status, _, again) = scene
            .send(Method::GET, &scene.uri(&asset, Route::Card), &[])
            .await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(again, body, "{name}");
        assert_eq!(
            std::fs::metadata(&kept).unwrap().modified().unwrap(),
            made_at,
            "{name}: the second request must not make the copy again"
        );
        // The media route still serves the whole picture.
        let (_, _, whole) = scene
            .send(Method::GET, &scene.uri(&asset, Route::Media), &[])
            .await;
        assert_eq!(image_dimensions(&whole), Some(dimensions), "{name}");
    }
    assert_eq!(scene.cards().len(), 3, "one copy per picture, no leftover");
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_file_that_is_not_a_picture_is_served_whole_and_leaves_nothing() {
    let scene = Scene::new(None).await;
    let file = scene.media_path("abimee.jpg");
    let bytes = filler(20_000, 0);
    std::fs::write(&file, &bytes).unwrap();
    let asset = scene
        .on_board(&file, MediaKind::Image, "image/jpeg", Some((1_280, 720)))
        .await;

    let (status, headers, body) = scene
        .send(Method::GET, &scene.uri(&asset, Route::Card), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(body, bytes);
    assert!(scene.cards().is_empty(), "{:?}", scene.cards());
}
