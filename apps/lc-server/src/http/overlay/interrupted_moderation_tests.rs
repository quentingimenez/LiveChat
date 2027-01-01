//! A moderation of the board whose client goes away.
//!
//! The server drops a request's future when its client goes away. A moderation
//! changes another member's item, then writes its row in the audit journal:
//! stopped in between, the item is changed and nobody knows who did it. Each
//! test drops its request at a chosen moment and expects the action and its
//! row. The long part of a request (an upload, a frame to extract) still stops
//! with its client.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::convert::Infallible;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::task::{Context, Waker};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use lc_domain::{GuildRole, MediaAsset, MediaAssetId, MediaBoardItem, MediaKind};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use sqlx::sqlite::SqliteOperation;
use tower::ServiceExt as _;

use super::guild_tests::{fixed_now, Harness, RecordingAdminHub};
use super::media_edit_tests::{asset, item, member_session, own};
use crate::http::admin::hub::AdminHub;

/// How long an action may go on after its request is gone.
const WHOLE_WITHIN: Duration = Duration::from_secs(10);

/// The bytes of the new picture of an item. The cache already holds them, so
/// that no tool has to read them.
const PICTURE: &[u8] = b"a picture";

/// When a request loses its client.
#[derive(Debug, Clone, Copy)]
enum Dropped {
    /// While the database gives the item its new picture.
    DuringThePictureWrite,
    /// While the database adds the cover, before the video has it.
    #[cfg(unix)]
    DuringTheCoverWrite,
    /// The first time it waits, before any write.
    AtFirstWait,
    /// Once the action is done: its row is all that is left to write.
    AfterTheAction,
    /// While `ffmpeg` reads the frame.
    #[cfg(unix)]
    DuringTheFrame,
}

impl Dropped {
    /// The write to hold until the request is dropped.
    fn write(self) -> Option<(SqliteOperation, &'static str)> {
        match self {
            Self::DuringThePictureWrite => Some((SqliteOperation::Update, "media_board_items")),
            #[cfg(unix)]
            Self::DuringTheCoverWrite => Some((SqliteOperation::Insert, "media_assets")),
            _ => None,
        }
    }
}

/// A write the database does not finish before this is dropped.
struct HeldWrite {
    started: Arc<AtomicBool>,
    _release: mpsc::Sender<()>,
}

impl HeldWrite {
    fn started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }
}

/// What a moderation leaves of the item and in the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Traces {
    /// `None` once the item is deleted.
    title: Option<String>,
    picture: Option<MediaAssetId>,
    cover: bool,
    edits: usize,
    journal: Vec<String>,
}

/// An admin, and the video of another member, with a picture of its own.
struct Scene {
    harness: Harness,
    hub: Arc<RecordingAdminHub>,
    app: Router,
    admin_token: String,
    video: MediaAsset,
    item: MediaBoardItem,
    new_picture: MediaAssetId,
}

impl Scene {
    async fn new() -> Self {
        let mut harness = Harness::new().await;
        let hub = Arc::new(RecordingAdminHub::default());
        let mut config = harness.state.config.as_ref().clone();
        // Missing, unless a test writes one there.
        config.ffmpeg_binary = harness.media_path("ffmpeg").to_string_lossy().into_owned();
        config.ffprobe_binary = harness.media_path("ffprobe").to_string_lossy().into_owned();
        harness.state.config = Arc::new(config);
        let state = harness
            .state
            .clone()
            .with_admin_hub(hub.clone() as Arc<dyn AdminHub>);
        let app = crate::app::router(state);

        let (admin_token, _) = member_session(&harness, GuildRole::Admin, "Quentin").await;
        let (_, author) = member_session(&harness, GuildRole::Member, "Léa").await;
        let video = asset(&harness, "clip.mp4", MediaKind::Video, "video/mp4").await;
        let old = asset(&harness, "old.png", MediaKind::Image, "image/png").await;
        let new = asset(&harness, "new.png", MediaKind::Image, "image/png").await;
        sqlx::query("UPDATE media_assets SET source_hash = ? WHERE id = ?")
            .bind(format!("upload:sha256:{:x}", Sha256::digest(PICTURE)))
            .bind(new.id.to_canonical())
            .execute(harness.db.pool())
            .await
            .unwrap();
        let item = item(&harness, &video).await;
        own(&harness, &item, author).await;
        let board = harness.db.media_board();
        board.set_artwork(item.id, Some(old.id)).await.unwrap();
        sqlx::query("DELETE FROM admin_audit")
            .execute(harness.db.pool())
            .await
            .unwrap();
        Self {
            hub,
            app,
            admin_token,
            video,
            item,
            new_picture: new.id,
            harness,
        }
    }

    fn uri(&self, route: &str) -> String {
        format!(
            "/overlay/media-board/items/{}{route}",
            self.item.id.to_canonical()
        )
    }

    /// A request of the admin on the item.
    fn send(
        &self,
        method: Method,
        route: &str,
        body: Body,
    ) -> impl Future<Output = Result<Response, Infallible>> {
        let request = Request::builder()
            .method(method)
            .uri(self.uri(route))
            .header("authorization", format!("Bearer {}", self.admin_token))
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        self.app.clone().oneshot(request)
    }

    /// Sends a request of the admin and drops it at the chosen moment.
    ///
    /// The moment is looked for before and after each step of the request, and
    /// nothing runs between that and the drop.
    async fn abandon(&self, dropped: Dropped, method: Method, route: &str, body: Body) {
        // Held until this returns, once the request is dropped.
        let held = match dropped.write() {
            Some((operation, table)) => Some(self.hold_write(operation, table).await),
            None => None,
        };
        let mut request = pin!(self.send(method, route, body));
        let reached = || match dropped {
            Dropped::AtFirstWait => false,
            Dropped::AfterTheAction => self.action_done(),
            #[cfg(unix)]
            Dropped::DuringTheFrame => self.harness.media_path("ffmpeg.started").exists(),
            _ => held.as_ref().is_some_and(HeldWrite::started),
        };
        let deadline = tokio::time::Instant::now() + WHOLE_WITHIN;
        while !reached() {
            let answer = request
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            if reached() || (matches!(dropped, Dropped::AtFirstWait) && answer.is_pending()) {
                return;
            }
            assert!(answer.is_pending(), "{route}: answered {answer:?}");
            assert!(
                tokio::time::Instant::now() < deadline,
                "{route}: no action in sight"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Makes the database wait in the middle of its first such write, until the
    /// result is dropped.
    async fn hold_write(&self, operation: SqliteOperation, table: &'static str) -> HeldWrite {
        let started = Arc::new(AtomicBool::new(false));
        let (release, released) = mpsc::channel::<()>();
        let seen = Arc::clone(&started);
        // The only connection of the test database: every write goes through it.
        let mut connection = self.harness.db.pool().acquire().await.unwrap();
        let mut handle = connection.lock_handle().await.unwrap();
        handle.set_update_hook(move |write| {
            if write.table == table && write.operation == operation {
                seen.store(true, Ordering::SeqCst);
                // Ends with an error once the other end is dropped.
                let _dropped = released.recv();
            }
        });
        HeldWrite {
            started,
            _release: release,
        }
    }

    /// The overlays were told of a change, or an edit was started.
    fn action_done(&self) -> bool {
        !self.hub.broadcasts().is_empty() || self.edits() > 0
    }

    /// The edits started, finished or not.
    fn edits(&self) -> usize {
        let ingestions = &self.harness.state.ingestions;
        ingestions.active(fixed_now()).len() + ingestions.finished().len()
    }

    /// The row the admin's action leaves in the journal.
    fn row(&self, action: &str, method: &Method, route: &str) -> Vec<String> {
        vec![format!("Quentin {action} {method} {}", self.uri(route))]
    }

    async fn traces(&self) -> Traces {
        let db = &self.harness.db;
        let item = db.media_board().get(self.item.id).await.unwrap();
        Traces {
            title: item.as_ref().and_then(|item| item.title.clone()),
            picture: item.and_then(|item| item.artwork_asset_id),
            cover: db
                .media_assets()
                .cover_of(self.video.id)
                .await
                .unwrap()
                .is_some(),
            edits: self.edits(),
            journal: sqlx::query_scalar(
                "SELECT actor_name || ' ' || action || ' ' || method || ' ' || path \
                   FROM admin_audit",
            )
            .fetch_all(db.pool())
            .await
            .unwrap(),
        }
    }

    async fn ends_with(&self, dropped: Dropped, expected: Traces) {
        let deadline = tokio::time::Instant::now() + WHOLE_WITHIN;
        loop {
            let traces = self.traces().await;
            if traces == expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "dropped {dropped:?}, the moderation stopped with its request: {traces:?}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// A short route is carried through from its first wait.
const ANY_MOMENT: [Dropped; 2] = [Dropped::AfterTheAction, Dropped::AtFirstWait];

#[tokio::test]
async fn an_abandoned_update_is_whole_and_journalled() {
    for dropped in ANY_MOMENT {
        let scene = Scene::new().await;
        let expected = Traces {
            title: Some("Modéré".to_owned()),
            journal: scene.row("overlay.media_update", &Method::PATCH, ""),
            ..scene.traces().await
        };
        let body = json!({"title": "Modéré"}).to_string().into();
        scene.abandon(dropped, Method::PATCH, "", body).await;
        scene.ends_with(dropped, expected).await;
    }
}

#[tokio::test]
async fn an_abandoned_deletion_is_whole_and_journalled() {
    for dropped in ANY_MOMENT {
        let scene = Scene::new().await;
        let expected = Traces {
            title: None,
            picture: None,
            journal: scene.row("overlay.media_remove", &Method::DELETE, ""),
            ..scene.traces().await
        };
        scene
            .abandon(dropped, Method::DELETE, "", Body::empty())
            .await;
        scene.ends_with(dropped, expected).await;
    }
}

#[tokio::test]
async fn an_abandoned_picture_removal_is_whole_and_journalled() {
    for dropped in ANY_MOMENT {
        let scene = Scene::new().await;
        let expected = Traces {
            picture: None,
            journal: scene.row("overlay.media_artwork", &Method::DELETE, "/artwork"),
            ..scene.traces().await
        };
        scene
            .abandon(dropped, Method::DELETE, "/artwork", Body::empty())
            .await;
        scene.ends_with(dropped, expected).await;
    }
}

#[tokio::test]
async fn a_picture_set_by_an_abandoned_upload_is_journalled() {
    for dropped in [Dropped::DuringThePictureWrite, Dropped::AfterTheAction] {
        let scene = Scene::new().await;
        let expected = Traces {
            picture: Some(scene.new_picture),
            journal: scene.row("overlay.media_artwork", &Method::PUT, "/artwork"),
            ..scene.traces().await
        };
        scene
            .abandon(dropped, Method::PUT, "/artwork", PICTURE.into())
            .await;
        scene.ends_with(dropped, expected).await;
    }
}

#[tokio::test]
async fn an_edit_started_by_an_abandoned_request_is_journalled() {
    let scene = Scene::new().await;
    let dropped = Dropped::AfterTheAction;
    let expected = Traces {
        edits: 1,
        journal: scene.row("overlay.media_edit", &Method::POST, "/edit"),
        ..scene.traces().await
    };
    let body = json!({"replace": true, "recipe": {"speed": 2}});
    scene
        .abandon(dropped, Method::POST, "/edit", body.to_string().into())
        .await;
    scene.ends_with(dropped, expected).await;
}

/// A body too large to be carried is refused, even where nothing reads it: the
/// action would otherwise run without the protection of the layer.
#[tokio::test]
async fn a_deletion_with_a_body_too_large_is_refused() {
    for route in ["", "/artwork"] {
        let scene = Scene::new().await;
        let before = scene.traces().await;
        let body = vec![b' '; crate::app::MAX_REQUEST_BODY_BYTES + 1];
        let response = scene
            .send(Method::DELETE, route, body.into())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{route}");
        assert_eq!(scene.traces().await, before, "{route}");
    }
}

/// The double of `ffmpeg` is a shell script, like the system of production.
#[cfg(unix)]
mod with_a_frame {
    use super::*;

    /// Says that it runs, then writes a picture where `ffmpeg` is asked to, in
    /// its last argument.
    fn write_ffmpeg(scene: &Scene) {
        crate::test_script::write_script(
            &scene.harness.media_path("ffmpeg"),
            "#!/bin/sh\n: > \"$0.started\"\nfor out; do :; done\nsleep 0.05\nhead -c 2048 /dev/zero > \"$out\"\n",
        );
    }

    #[tokio::test]
    async fn a_cover_chosen_by_an_abandoned_request_is_journalled() {
        for dropped in [Dropped::DuringTheCoverWrite, Dropped::AfterTheAction] {
            let scene = Scene::new().await;
            write_ffmpeg(&scene);
            let expected = Traces {
                cover: true,
                journal: scene.row("overlay.media_cover", &Method::POST, "/cover"),
                ..scene.traces().await
            };
            let body = json!({"atSec": 2}).to_string().into();
            scene.abandon(dropped, Method::POST, "/cover", body).await;
            scene.ends_with(dropped, expected).await;
        }
    }

    /// Nobody waits for the upload, the frame or the edit any more: the server
    /// does not go on with work that can be long.
    #[tokio::test]
    async fn the_long_part_of_a_request_stops_with_it() {
        let mut went_on = Vec::new();
        for (dropped, method, route, body) in [
            (
                Dropped::AtFirstWait,
                Method::PUT,
                "/artwork",
                Body::from(PICTURE),
            ),
            (
                Dropped::DuringTheFrame,
                Method::POST,
                "/cover",
                json!({"atSec": 2}).to_string().into(),
            ),
            (
                Dropped::AtFirstWait,
                Method::POST,
                "/edit",
                json!({"replace": true, "recipe": {"speed": 2}})
                    .to_string()
                    .into(),
            ),
        ] {
            let scene = Scene::new().await;
            write_ffmpeg(&scene);
            let before = scene.traces().await;
            scene.abandon(dropped, method, route, body).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            if scene.traces().await != before {
                went_on.push(route);
            }
        }
        assert!(went_on.is_empty(), "went on without a client: {went_on:?}");
    }
}
