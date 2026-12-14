//! `GET /overlay/media-board/media/{assetId}/audio`, the sound alone of a board
//! media, through the full router.
//!
//! Protects: an audio is served byte for byte like the media route (`Range`,
//! `HEAD`, same headers); a video sends only its audio track as an ADTS stream
//! (`audio/aac`, `Accept-Ranges: none`, no length, never gzipped, `Range`
//! ignored), copied when it is AAC and encoded to AAC otherwise; the first
//! bytes leave while ffmpeg still runs, and a client that disconnects stops
//! ffmpeg; `HEAD` runs nothing; a video without a known sound, a picture or a
//! live are refused like a missing media, while the media route keeps serving
//! them. The signature checks are the media route's (see
//! `soundboard_tests::every_sound_carries_a_signed_audio_url`).
//!
//! The tests marked `needs ffmpeg` run the real ffmpeg/ffprobe found on the
//! `PATH` (classified `local` in `scripts/release/ignored-nightly-tests.json`,
//! run on every pull request by `.github/workflows/media-ffmpeg.yml`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use futures_util::StreamExt as _;
use lc_db::{Db, DbConfig};
use lc_domain::{
    FixedClock, GuildId, MediaAsset, MediaAssetId, MediaBoardItem, MediaBoardItemId, MediaKind,
    MediaStatus, OverlayClient, OverlayClientId, OverlaySessionMode,
};
use serde_json::Value;
use tempfile::TempDir;
use time::{Duration, UtcDateTime};
use tower::ServiceExt as _;

use crate::app::AppState;
use crate::config::Config;
use crate::shutdown::Shutdown;

use super::auth;

/// HMAC secret of these tests (never used in production).
const MEDIA_SECRET: &str = "secret-media-audio-test";

fn fixed_now() -> UtcDateTime {
    time::macros::utc_datetime!(2026-11-10 12:00:00)
}

fn fixed_now_secs() -> u64 {
    u64::try_from(fixed_now().unix_timestamp()).unwrap()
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
    /// Uses the ffmpeg of the `PATH`.
    async fn new() -> Self {
        Self::with_ffmpeg(None).await
    }

    /// `ffmpeg`: the configured binary (`FFMPEG_BINARY`), when not the default.
    async fn with_ffmpeg(ffmpeg: Option<&str>) -> Self {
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
            label: "media-audio-test".to_owned(),
            token_hash: auth::hash_token("media-audio-token"),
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

    /// A READY asset of `kind` on the guild's board, stored in `file`, with
    /// the pipeline's sound verdict (`None`: not probed yet).
    async fn on_board(
        &self,
        file: &Path,
        kind: MediaKind,
        mime: &str,
        has_audio: Option<bool>,
    ) -> MediaAsset {
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: format!("hash-{}", file.display()),
            source_url: "https://example.test/media".to_owned(),
            source_title: None,
            kind,
            mime: mime.to_owned(),
            duration_sec: Some(10),
            duration_cs: Some(1_000),
            width: None,
            height: None,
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
        if let Some(has_audio) = has_audio {
            self.db
                .media_assets()
                .set_has_audio(asset.id, has_audio)
                .await
                .unwrap();
        }
        let item = MediaBoardItem {
            id: MediaBoardItemId::new_v4(),
            guild_id: self.guild_id.clone(),
            media_asset_id: asset.id,
            title: Some("Son".to_owned()),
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

    /// Signed board URL of `asset` for the scene's device; `audio` targets the
    /// sound route.
    fn uri(&self, asset: &MediaAsset, audio: bool) -> String {
        let exp = fixed_now_secs() + 600;
        let asset_key = asset.id.to_canonical();
        let client_key = self.client.id.to_canonical();
        let sig =
            crate::media_url::sign_board(MEDIA_SECRET.as_bytes(), &asset_key, &client_key, exp)
                .unwrap();
        let suffix = if audio { "/audio" } else { "" };
        format!(
            "/overlay/media-board/media/{asset_key}{suffix}?clientId={client_key}&exp={exp}&sig={sig}"
        )
    }

    async fn respond(&self, method: Method, uri: &str, headers: &[(&str, &str)]) -> Response {
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        self.app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn send(
        &self,
        method: Method,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let response = self.respond(method, uri, headers).await;
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, headers, body.to_vec())
    }
}

fn error_code(body: &[u8]) -> Value {
    serde_json::from_slice::<Value>(body).unwrap()["error"].clone()
}

#[tokio::test]
async fn an_audio_is_served_as_its_file_exactly_like_the_media_route() {
    let scene = Scene::new().await;
    let file = scene.media_path("son.mp3");
    let bytes: Vec<u8> = (0..4_096u32).map(|index| (index % 251) as u8).collect();
    std::fs::write(&file, &bytes).unwrap();
    let asset = scene
        .on_board(&file, MediaKind::Audio, "audio/mpeg", Some(true))
        .await;

    let (status, headers, body) = scene.send(Method::GET, &scene.uri(&asset, true), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, bytes, "the file itself, byte for byte");
    let (_, media_headers, media_body) = scene
        .send(Method::GET, &scene.uri(&asset, false), &[])
        .await;
    assert_eq!(body, media_body);
    for name in [
        header::CONTENT_TYPE,
        header::ACCEPT_RANGES,
        header::CACHE_CONTROL,
        header::CONTENT_LENGTH,
    ] {
        assert_eq!(headers.get(&name), media_headers.get(&name), "{name}");
    }
    assert_eq!(headers[header::CONTENT_TYPE], "audio/mpeg");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");

    let (status, headers, body) = scene
        .send(
            Method::GET,
            &scene.uri(&asset, true),
            &[("range", "bytes=100-199")],
        )
        .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, bytes[100..200]);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes 100-199/4096");

    let (status, headers, body) = scene
        .send(Method::HEAD, &scene.uri(&asset, true), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(headers[header::CONTENT_LENGTH], "4096");
}

#[tokio::test]
async fn a_media_without_a_known_sound_is_refused_like_a_missing_media() {
    // No ffmpeg at all: a refusal must come before any run.
    let scene = Scene::with_ffmpeg(Some("lc-ffmpeg-absent-for-this-test")).await;
    let mut refused = Vec::new();
    for (name, kind, mime, has_audio) in [
        ("muet.mp4", MediaKind::Video, "video/mp4", Some(false)),
        ("pas-sonde.mp4", MediaKind::Video, "video/mp4", None),
        ("image.png", MediaKind::Image, "image/png", Some(false)),
    ] {
        let file = scene.media_path(name);
        std::fs::write(&file, b"0123456789").unwrap();
        refused.push((name, scene.on_board(&file, kind, mime, has_audio).await));
    }
    for (name, asset) in &refused {
        let (status, _, body) = scene.send(Method::GET, &scene.uri(asset, true), &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}");
        assert_eq!(error_code(&body), "media_not_found", "{name}");
        let (status, _, _) = scene.send(Method::HEAD, &scene.uri(asset, true), &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "HEAD {name}");
        // The media route is unchanged: it still serves the file.
        let (status, _, body) = scene.send(Method::GET, &scene.uri(asset, false), &[]).await;
        assert_eq!(status, StatusCode::OK, "media route {name}");
        assert_eq!(body, b"0123456789");
    }
}

#[tokio::test]
async fn head_on_a_video_answers_the_stream_headers_without_running_ffmpeg() {
    // ffmpeg cannot start: HEAD must still answer, GET must fail fast.
    let scene = Scene::with_ffmpeg(Some("lc-ffmpeg-absent-for-this-test")).await;
    let file = scene.media_path("clip.mp4");
    std::fs::write(&file, b"not really a video").unwrap();
    let asset = scene
        .on_board(&file, MediaKind::Video, "video/mp4", Some(true))
        .await;

    let (status, headers, body) = scene
        .send(Method::HEAD, &scene.uri(&asset, true), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(headers[header::CONTENT_TYPE], "audio/aac");
    assert_eq!(headers[header::ACCEPT_RANGES], "none");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(!headers.contains_key(header::CONTENT_LENGTH));

    let (status, _, body) = tokio::time::timeout(
        StdDuration::from_secs(10),
        scene.send(Method::GET, &scene.uri(&asset, true), &[]),
    )
    .await
    .expect("a missing ffmpeg answers at once");
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_code(&body), "internal_error");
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

/// A faststart MP4 of `seconds`: a noisy 640x360 H.264 picture at about
/// `video_kbps`, and a sine encoded with `audio` (ffmpeg `-c:a` arguments).
fn make_video(output: &Path, seconds: u32, video_kbps: u32, audio: &[&str]) {
    let picture = format!("testsrc2=size=640x360:rate=25:duration={seconds},noise=alls=40:allf=t");
    let sound = format!("sine=frequency=440:duration={seconds}:sample_rate=48000");
    let rate = format!("{video_kbps}k");
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        &picture,
        "-f",
        "lavfi",
        "-i",
        &sound,
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-b:v",
        &rate,
    ];
    args.extend_from_slice(audio);
    args.extend(["-movflags", "+faststart"]);
    ffmpeg(&args, output);
}

/// What ffprobe reads in an answered body.
async fn probe_body(dir: &Path, body: &[u8]) -> lc_media::probe::ProbeInfo {
    let file = dir.join(format!(
        "answer-{}.aac",
        MediaAssetId::new_v4().to_canonical()
    ));
    std::fs::write(&file, body).unwrap();
    lc_media::probe::probe(Path::new("ffprobe"), &file, StdDuration::from_secs(30))
        .await
        .expect("ffprobe lit la réponse")
}

/// An ADTS stream starts with the 12-bit sync word `0xFFF` and layer `00`.
fn starts_with_adts(body: &[u8]) -> bool {
    body.len() >= 7 && body[0] == 0xFF && body[1] & 0xF6 == 0xF0
}

/// Duration of a whole ADTS stream, read from its frame headers: every frame
/// must start with the sync word and the frames must cover the body exactly.
fn adts_duration_sec(body: &[u8]) -> f64 {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let mut offset = 0;
    let mut samples = 0u64;
    let mut rate = 0u32;
    while offset < body.len() {
        let frame = &body[offset..];
        assert!(starts_with_adts(frame), "no ADTS frame at byte {offset}");
        rate = RATES[usize::from((frame[2] >> 2) & 0x0F)];
        let length = (usize::from(frame[3] & 0x03) << 11)
            | (usize::from(frame[4]) << 3)
            | usize::from(frame[5] >> 5);
        assert!(length >= 7, "ADTS frame of {length} bytes at byte {offset}");
        samples += 1024 * (u64::from(frame[6] & 0x03) + 1);
        offset += length;
    }
    assert_eq!(offset, body.len(), "the last ADTS frame is cut");
    samples as f64 / f64::from(rate)
}

/// Payload sizes of the frames of a whole ADTS stream (headers left out).
fn adts_payload_sizes(body: &[u8]) -> Vec<usize> {
    let mut offset = 0;
    let mut sizes = Vec::new();
    while offset < body.len() {
        let frame = &body[offset..];
        assert!(starts_with_adts(frame), "no ADTS frame at byte {offset}");
        let length = (usize::from(frame[3] & 0x03) << 11)
            | (usize::from(frame[4]) << 3)
            | usize::from(frame[5] >> 5);
        // No CRC (`protection_absent`): a 7-byte header, else 9.
        let header = if frame[1] & 0x01 == 1 { 7 } else { 9 };
        assert!(
            length > header,
            "ADTS frame of {length} bytes at byte {offset}"
        );
        sizes.push(length - header);
        offset += length;
    }
    sizes
}

/// Sizes of the packets of the first audio track of `file`, as stored.
fn stored_audio_packet_sizes(file: &Path) -> Vec<usize> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a:0", "-show_entries"])
        .args(["packet=size", "-of", "csv=p=0"])
        .arg(file)
        .output()
        .expect("ffprobe lancé");
    assert!(output.status.success(), "ffprobe {}", file.display());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        // A packet with side data gets a trailing field: `258,`.
        .filter_map(|line| line.split(',').next())
        .map(|size| size.trim().parse().expect("taille de paquet"))
        .collect()
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_video_sends_its_aac_track_alone_copied_as_adts() {
    let scene = Scene::new().await;
    let file = scene.media_path("clip-aac.mp4");
    // AAC at 96 kb/s, where an encode would use 192 kb/s.
    make_video(&file, 10, 1_500, &["-c:a", "aac", "-b:a", "96k"]);
    let size = std::fs::metadata(&file).unwrap().len();
    let asset = scene
        .on_board(&file, MediaKind::Video, "video/mp4", Some(true))
        .await;

    // A gzip-capable client, and a range the stream cannot honour.
    let (status, headers, body) = scene
        .send(
            Method::GET,
            &scene.uri(&asset, true),
            &[("accept-encoding", "gzip"), ("range", "bytes=1000-")],
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "Range is ignored: always from the start"
    );
    assert_eq!(headers[header::CONTENT_TYPE], "audio/aac");
    assert_eq!(headers[header::ACCEPT_RANGES], "none");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(!headers.contains_key(header::CONTENT_LENGTH));
    assert!(!headers.contains_key(header::CONTENT_RANGE));
    assert!(
        !headers.contains_key(header::CONTENT_ENCODING),
        "an audio stream is never gzipped"
    );
    assert!(
        starts_with_adts(&body),
        "ADTS sync word: {:02x?}",
        &body[..8.min(body.len())]
    );
    // The picture is not sent: 10 s of 96 kb/s audio is ~120 KB, the file
    // about 2 MB.
    let len = u64::try_from(body.len()).unwrap();
    assert!(
        len * 8 < size,
        "{len} bytes of sound for a {size}-byte file"
    );
    // Copied, not encoded again: the very packets the file stores, one
    // ADTS frame each, in order.
    let stored = stored_audio_packet_sizes(&file);
    assert!(stored.len() > 400, "{} packets in 10 s", stored.len());
    assert_eq!(
        adts_payload_sizes(&body),
        stored,
        "the track was encoded again instead of copied"
    );

    let probed = probe_body(scene.dir.path(), &body).await;
    assert!(probed.has_audio);
    assert!(!probed.has_video, "no picture in the sound");
    assert_eq!(probed.audio_codec.as_deref(), Some("aac"));
    // The whole track, frame by frame: 10 s.
    let duration = adts_duration_sec(&body);
    assert!((duration - 10.0).abs() < 0.1, "duration {duration}");
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn a_video_whose_sound_is_not_aac_is_encoded_to_aac() {
    let scene = Scene::new().await;
    let file = scene.media_path("clip-mp3.mp4");
    // Not what the pipeline makes, but what an older one could have stored.
    make_video(&file, 6, 600, &["-c:a", "libmp3lame", "-b:a", "128k"]);
    let asset = scene
        .on_board(&file, MediaKind::Video, "video/mp4", Some(true))
        .await;

    let (status, headers, body) = scene.send(Method::GET, &scene.uri(&asset, true), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "audio/aac");
    assert!(
        starts_with_adts(&body),
        "ADTS sync word: {:02x?}",
        &body[..8.min(body.len())]
    );
    let probed = probe_body(scene.dir.path(), &body).await;
    assert!(!probed.has_video);
    assert_eq!(probed.audio_codec.as_deref(), Some("aac"));
    let duration = adts_duration_sec(&body);
    assert!((duration - 6.0).abs() < 0.1, "duration {duration}");
}

/// Number of running ffmpeg processes whose command line names `marker`.
fn ffmpeg_runs_naming(marker: &str) -> usize {
    #[cfg(target_os = "linux")]
    {
        let mut runs = 0;
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            // A zombie has an empty command line: it does not count.
            let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let args: Vec<String> = raw
                .split(|byte| *byte == 0)
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect();
            let is_ffmpeg = args
                .first()
                .is_some_and(|program| program.ends_with("ffmpeg"));
            if is_ffmpeg && args.iter().any(|arg| arg.contains(marker)) {
                runs += 1;
            }
        }
        runs
    }
    #[cfg(windows)]
    {
        let output = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Get-CimInstance Win32_Process -Filter \"Name like 'ffmpeg%'\" | ForEach-Object { $_.CommandLine }",
            ])
            .output()
            .expect("liste des processus");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.contains(marker))
            .count()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = marker;
        panic!("no process listing on this system");
    }
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn the_sound_starts_before_ffmpeg_ends_and_a_disconnect_stops_ffmpeg() {
    let scene = Scene::new().await;
    // Ten minutes of sound (~9.6 MB of AAC): far more than a pipe holds, so
    // ffmpeg waits for the client while the client does not read.
    let marker = format!("long-{}", MediaAssetId::new_v4().to_canonical());
    let file = scene.media_path(&format!("{marker}.mp4"));
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=black:size=64x64:rate=1:duration=600",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=600:sample_rate=48000",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-movflags",
            "+faststart",
        ],
        &file,
    );
    let asset = scene
        .on_board(&file, MediaKind::Video, "video/mp4", Some(true))
        .await;

    let response = scene
        .respond(Method::GET, &scene.uri(&asset, true), &[])
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let first = tokio::time::timeout(StdDuration::from_secs(10), body.next())
        .await
        .expect("first bytes in time")
        .expect("a first chunk")
        .expect("a readable chunk");
    assert!(starts_with_adts(&first));
    // The first bytes arrived while ffmpeg still works on the rest.
    assert_eq!(
        ffmpeg_runs_naming(&marker),
        1,
        "ffmpeg still runs after the first bytes"
    );

    // The client leaves (the user's Stop): ffmpeg must not run on.
    drop(body);
    let deadline = std::time::Instant::now() + StdDuration::from_secs(10);
    loop {
        if ffmpeg_runs_naming(&marker) == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "ffmpeg still runs 10 s after the client left"
        );
        tokio::time::sleep(StdDuration::from_millis(100)).await;
    }
}
