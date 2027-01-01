//! A moderation of the queue whose client goes away.
//!
//! The server drops a request's future when its client goes away. A moderation
//! changes the queue, then writes its row in the audit journal: stopped in
//! between, the queue is changed and nobody knows who did it. Each test drops
//! its request at a chosen moment and expects the change and its row.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::future::Future as _;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::task::{Context, Waker};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use lc_domain::enums::JobStatus;
use lc_domain::GuildRole;
use serde_json::json;
use sqlx::sqlite::SqliteOperation;
use tower::ServiceExt as _;

use super::guild_admin_tests::{playback_job, seed_job};
use super::guild_tests::{fixed_now, token, Harness};

/// How long an action may go on after its request is gone.
const WHOLE_WITHIN: Duration = Duration::from_secs(10);

/// When a request loses its client.
#[derive(Debug, Clone, Copy)]
enum Dropped {
    /// The first time it waits, before any write.
    AtFirstWait,
    /// While the database commits the change of the queue: its row is all that
    /// is left to write.
    DuringTheCommit,
}

const ANY_MOMENT: [Dropped; 2] = [Dropped::DuringTheCommit, Dropped::AtFirstWait];

/// What a moderation leaves of the queue and in the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Traces {
    /// The jobs still waiting, in their order.
    pending: Vec<String>,
    /// The jobs taken out, and by whom.
    removed: Vec<(String, String)>,
    journal: Vec<String>,
}

/// An admin, and two jobs waiting in the queue.
struct Scene {
    harness: Harness,
    admin_token: String,
    first: String,
    second: String,
}

impl Scene {
    async fn new() -> Self {
        let harness = Harness::new().await;
        let admin = harness
            .join(&harness.server_invite(GuildRole::Admin).await, "Quentin")
            .await;
        let first = playback_job(&harness.guild_id, JobStatus::Pending, None, None);
        let mut second = playback_job(&harness.guild_id, JobStatus::Pending, None, None);
        second.submission_date = fixed_now() + time::Duration::seconds(1);
        seed_job(&harness, &first).await;
        seed_job(&harness, &second).await;
        sqlx::query("DELETE FROM admin_audit")
            .execute(harness.db.pool())
            .await
            .unwrap();
        Self {
            admin_token: token(&admin),
            first: first.id.to_canonical(),
            second: second.id.to_canonical(),
            harness,
        }
    }

    /// The jobs in the other order.
    fn reorder(&self) -> Body {
        json!({"jobIds": [self.second, self.first]})
            .to_string()
            .into()
    }

    fn request(&self, method: Method, uri: &str, body: Body) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {}", self.admin_token))
            .header("content-type", "application/json")
            .body(body)
            .unwrap()
    }

    /// Sends a request of the admin and drops it at the chosen moment.
    async fn abandon(&self, dropped: Dropped, method: Method, uri: &str, body: Body) {
        let committing = Arc::new(AtomicBool::new(false));
        // The commit goes on when this returns, once the request is dropped.
        let _release = self.hold_commit(Arc::clone(&committing)).await;
        let request = self.request(method, uri, body);
        let mut request = pin!(self.harness.app.clone().oneshot(request));
        let deadline = tokio::time::Instant::now() + WHOLE_WITHIN;
        loop {
            let answer = request
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            assert!(answer.is_pending(), "{uri}: answered {answer:?}");
            if matches!(dropped, Dropped::AtFirstWait) || committing.load(Ordering::SeqCst) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{uri}: no change in sight"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Makes the database wait in the commit of the first change of the queue,
    /// until the result is dropped. `committing` tells that it waits.
    async fn hold_commit(&self, committing: Arc<AtomicBool>) -> mpsc::Sender<()> {
        let (release, released) = mpsc::channel::<()>();
        let changed = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&changed);
        // The only connection of the test database: every write goes through it.
        let mut connection = self.harness.db.pool().acquire().await.unwrap();
        let mut handle = connection.lock_handle().await.unwrap();
        handle.set_update_hook(move |write| {
            if write.table == "playback_jobs" && write.operation == SqliteOperation::Update {
                seen.store(true, Ordering::SeqCst);
            }
        });
        handle.set_commit_hook(move || {
            if changed.load(Ordering::SeqCst) {
                committing.store(true, Ordering::SeqCst);
                // Ends with an error once the other end is dropped.
                let _dropped = released.recv();
            }
            true
        });
        release
    }

    async fn traces(&self) -> Traces {
        let pool = self.harness.db.pool();
        Traces {
            pending: sqlx::query_scalar(
                "SELECT id FROM playback_jobs WHERE status = 'PENDING' \
                  ORDER BY queue_position, submission_date, id",
            )
            .fetch_all(pool)
            .await
            .unwrap(),
            removed: sqlx::query_as(
                "SELECT id, removed_by FROM playback_jobs WHERE removed_at IS NOT NULL \
                  ORDER BY submission_date",
            )
            .fetch_all(pool)
            .await
            .unwrap(),
            journal: sqlx::query_scalar(
                "SELECT actor_name || ' ' || action || ' ' || path FROM admin_audit",
            )
            .fetch_all(pool)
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

#[tokio::test]
async fn an_abandoned_reorder_is_whole_and_journalled() {
    for dropped in ANY_MOMENT {
        let scene = Scene::new().await;
        let uri = "/overlay/queue/reorder";
        scene
            .abandon(dropped, Method::POST, uri, scene.reorder())
            .await;
        let expected = Traces {
            pending: vec![scene.second.clone(), scene.first.clone()],
            removed: Vec::new(),
            journal: vec![format!("Quentin overlay.queue_reorder {uri}")],
        };
        scene.ends_with(dropped, expected).await;
    }
}

#[tokio::test]
async fn an_abandoned_job_removal_is_whole_and_journalled() {
    for dropped in ANY_MOMENT {
        let scene = Scene::new().await;
        let uri = format!("/overlay/queue/{}", scene.first);
        scene
            .abandon(dropped, Method::DELETE, &uri, Body::empty())
            .await;
        let expected = Traces {
            pending: vec![scene.second.clone()],
            removed: vec![(scene.first.clone(), "Quentin".to_owned())],
            journal: vec![format!("Quentin overlay.queue_remove {uri}")],
        };
        scene.ends_with(dropped, expected).await;
    }
}

#[tokio::test]
async fn an_abandoned_clearing_is_whole_and_journalled() {
    for dropped in ANY_MOMENT {
        let scene = Scene::new().await;
        let uri = "/overlay/queue";
        scene
            .abandon(dropped, Method::DELETE, uri, Body::empty())
            .await;
        let by_quentin = |job: &String| (job.clone(), "Quentin".to_owned());
        let expected = Traces {
            pending: Vec::new(),
            removed: vec![by_quentin(&scene.first), by_quentin(&scene.second)],
            journal: vec![format!("Quentin overlay.queue_clear {uri}")],
        };
        scene.ends_with(dropped, expected).await;
    }
}

/// A body too large to be carried is refused, even where nothing reads it: the
/// action would otherwise run without the protection of the layer.
#[tokio::test]
async fn a_moderation_with_a_body_too_large_is_refused() {
    let scene = Scene::new().await;
    let before = scene.traces().await;
    let job = format!("/overlay/queue/{}", scene.first);
    for (method, uri) in [
        (Method::POST, "/overlay/queue/reorder"),
        (Method::DELETE, job.as_str()),
        (Method::DELETE, "/overlay/queue"),
    ] {
        let body = vec![b' '; crate::app::MAX_REQUEST_BODY_BYTES + 1];
        let request = scene.request(method, uri, body.into());
        let response = scene.harness.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{uri}");
        assert_eq!(scene.traces().await, before, "{uri}");
    }
}
