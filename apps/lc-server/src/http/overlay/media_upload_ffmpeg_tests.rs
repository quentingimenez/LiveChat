//! Uploads that play while they are received, with the real ffmpeg.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use axum::http::StatusCode;
use axum::Router;
use lc_db::Db;
use lc_domain::{MediaAsset, MediaAssetId, MediaStatus, OverlayClient, OverlaySessionMode};
use lc_protocol::{BoardChange, ServerMessage};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::app::AppState;
use crate::ingestions::{IngestionEntry, IngestionStatus};

use super::media_upload_tests::{
    complete_request, guild, harness_with_real_tools, insert_client, open_part, open_upload,
    send_json, wait_finished, RecordingHub, TOKEN,
};

/// Bytes kept back until the test asks for the end of the file.
const LAST_BYTES: usize = 64 * 1024;
/// The bytes are sent in this many steps.
const STEPS: usize = 40;

fn ffmpeg(args: &[&str], output: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-y", "-hide_banner", "-v", "error"])
        .args(args)
        .arg(output)
        .status()
        .expect("ffmpeg lancé");
    assert!(status.success());
}

/// A quiet video of 40 s and about `kilobits` per second.
fn make_video(output: &Path, kilobits: u32, index_first: bool) -> Vec<u8> {
    let rate = format!("{kilobits}k");
    let buffer = format!("{}k", 2 * kilobits);
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=640x360:rate=25:duration=40,noise=alls=40:allf=t",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=40:sample_rate=48000",
        "-af",
        "volume=0.3",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "50",
        "-b:v",
        &rate,
        "-maxrate",
        &rate,
        "-bufsize",
        &buffer,
        "-c:a",
        "aac",
    ];
    if index_first {
        args.extend(["-movflags", "+faststart"]);
    }
    ffmpeg(&args, output);
    std::fs::read(output).unwrap()
}

struct Scene {
    dir: TempDir,
    app: Router,
    db: Db,
    state: AppState,
    hub: Arc<RecordingHub>,
    client: OverlayClient,
}

/// An upload being sent; its last bytes wait for the test.
struct Sending {
    id: String,
    size: u64,
    let_end: oneshot::Sender<()>,
    part: JoinHandle<(StatusCode, Value)>,
}

impl Scene {
    async fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let (app, db, state, hub) = harness_with_real_tools(&dir.path().join("media"), 32).await;
        let client = insert_client(&db, OverlaySessionMode::Normal, TOKEN).await;
        Self {
            dir,
            app,
            db,
            state,
            hub,
            client,
        }
    }

    fn sample(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Opens an upload and sends it over `time`, except its last bytes.
    async fn send(&self, filename: &str, bytes: &[u8], time: StdDuration) -> Sending {
        let description = json!({"filename": filename, "size": bytes.len()});
        let id = open_upload(&self.app, TOKEN, description).await;
        let (sender, part) = open_part(&self.app, &id, 0);
        let (let_end, end) = oneshot::channel();
        let size = bytes.len();
        let start = bytes[..size - LAST_BYTES].to_vec();
        let last = bytes[size - LAST_BYTES..].to_vec();
        tokio::spawn(async move {
            for step in start.chunks(start.len().div_ceil(STEPS)) {
                sender.send(step.to_vec()).unwrap();
                tokio::time::sleep(time / STEPS as u32).await;
            }
            end.await.unwrap();
            sender.send(last).unwrap();
        });
        Sending {
            id,
            size: size as u64,
            let_end,
            part,
        }
    }

    /// Sends the last bytes, completes and waits for the ingestion.
    async fn finish(&self, sending: Sending) -> IngestionEntry {
        sending.let_end.send(()).unwrap();
        let (status, body) = sending.part.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send_json(&self.app, complete_request(TOKEN, &sending.id)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["ingestionId"].as_str().unwrap().to_owned();
        wait_finished(&self.state, self.client.id.as_uuid(), &id).await
    }

    /// Media of the cards of the board.
    async fn cards(&self) -> Vec<MediaAsset> {
        let ids = sqlx::query_scalar::<_, String>("SELECT media_asset_id FROM media_board_items")
            .fetch_all(self.db.pool())
            .await
            .unwrap();
        let mut media = Vec::new();
        for id in ids {
            media.push(self.asset(MediaAssetId::parse(&id).unwrap()).await);
        }
        media
    }

    async fn asset(&self, id: MediaAssetId) -> MediaAsset {
        self.db.media_assets().get(id).await.unwrap().unwrap()
    }

    /// Waits for the card of an upload that still runs.
    async fn wait_card(&self) -> MediaAsset {
        for _ in 0..600 {
            if let Some(card) = self.cards().await.pop() {
                return card;
            }
            tokio::time::sleep(StdDuration::from_millis(50)).await;
        }
        panic!("the upload did not play before its end");
    }

    async fn wait_ready(&self, id: MediaAssetId) -> MediaAsset {
        for _ in 0..2_400 {
            let asset = self.asset(id).await;
            if asset.status == MediaStatus::Ready {
                return asset;
            }
            assert_eq!(asset.status, MediaStatus::Processing);
            tokio::time::sleep(StdDuration::from_millis(50)).await;
        }
        panic!("the media was never ready");
    }

    /// Whether a card left its « En cours… » state: only a streamed one does.
    fn updated(&self) -> bool {
        self.hub.guild_messages(&guild()).iter().any(|message| {
            matches!(
                message,
                ServerMessage::BoardChanged(payload) if payload.change == BoardChange::Updated
            )
        })
    }

    /// Integrated loudness of a stored media, and its target.
    async fn loudness(&self, asset: &MediaAsset) -> (f64, f64) {
        let path = PathBuf::from(&asset.storage_path);
        let output = tokio::task::spawn_blocking(move || {
            Command::new("ffmpeg")
                .args(lc_media::transcode::loudness_args(&path))
                .output()
                .expect("ffmpeg lancé")
        })
        .await
        .unwrap();
        let measured =
            lc_media::transcode::parse_loudness(&String::from_utf8_lossy(&output.stderr))
                .expect("loudness")
                .integrated_lufs;
        let target = lc_media::config::MediaConfig::default()
            .video
            .loudnorm
            .integrated_lufs;
        (measured, target)
    }

    /// Sends `bytes` over four seconds: the play starts before the end, and the
    /// stored media has the right volume.
    async fn plays_before_its_end(&self, filename: &str, bytes: &[u8]) -> MediaAsset {
        let sending = self.send(filename, bytes, StdDuration::from_secs(4)).await;
        let file = self.state.uploads.file(&sending.id).unwrap();

        let card = self.wait_card().await;

        assert!(!sending.part.is_finished());
        assert!(file.received() < sending.size);
        assert_eq!(card.status, MediaStatus::Processing);
        assert_eq!(card.source_hash, format!("upload:pending:{}", sending.id));
        let stream = self.state.progressive.source(&card.id).await;
        let stream = stream.expect("stream");
        assert!(stream.received_bytes() > 0, "nothing to play yet");

        let entry = self.finish(sending).await;
        assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
        let ready = self.wait_ready(card.id).await;
        assert_eq!(
            ready.source_hash,
            format!("upload:sha256:{:x}", Sha256::digest(bytes))
        );
        let (measured, target) = self.loudness(&ready).await;
        assert!(
            (measured - target).abs() <= 0.5,
            "{measured:.2} LUFS instead of {target:.2}"
        );
        assert_eq!(self.cards().await.len(), 1);
        ready
    }
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn an_upload_plays_before_its_end_at_the_right_level() {
    let scene = Scene::new().await;
    let bytes = make_video(&scene.sample("clip.mp4"), 1_200, true);

    let ready = scene.plays_before_its_end("clip.mp4", &bytes).await;

    assert_eq!(ready.mime, "video/mp4");
}

#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn an_audio_upload_plays_before_its_end() {
    let scene = Scene::new().await;
    let sample = scene.sample("song.mp3");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=100:sample_rate=48000",
            "-af",
            "volume=0.3",
            "-b:a",
            "320k",
        ],
        &sample,
    );
    let bytes = std::fs::read(&sample).unwrap();

    let ready = scene.plays_before_its_end("song.mp3", &bytes).await;

    assert_eq!(ready.mime, "audio/mpeg");
}

/// Smaller, then bigger, than what the server reads before it gives up.
#[tokio::test]
#[ignore = "needs ffmpeg"]
async fn an_upload_with_its_index_at_the_end_takes_the_ordinary_path() {
    for kilobits in [1_000, 2_600] {
        let scene = Scene::new().await;
        let bytes = make_video(&scene.sample("phone.mp4"), kilobits, false);
        let sending = scene
            .send("phone.mp4", &bytes, StdDuration::from_secs(2))
            .await;
        tokio::time::sleep(StdDuration::from_secs(4)).await;
        assert!(scene.cards().await.is_empty());

        let entry = scene.finish(sending).await;

        assert_eq!(entry.status, IngestionStatus::Ready, "{entry:?}");
        // Announced once it is converted, as today.
        let cards = scene.cards().await;
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].status, MediaStatus::Ready);
        assert!(!scene.updated());
        let (measured, target) = scene.loudness(&cards[0]).await;
        assert!((measured - target).abs() <= 1.0, "{measured:.2} LUFS");
    }
}
