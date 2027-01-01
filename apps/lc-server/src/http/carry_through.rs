//! Actions that go on when the client that asked for them goes away.
//!
//! The server drops a handler's future when its client disconnects or when the
//! request timeout expires, at whatever step it was waiting. An action made of
//! several writes then stops half-way: a banned member still in the guild with
//! their session open, a revoked device still connected, a change missing from
//! the audit journal.

use std::future::Future;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::Method;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::{stream, StreamExt as _};
use tracing::Instrument as _;

use super::error::ApiError;
use crate::app::MAX_REQUEST_BODY_BYTES;

/// Middleware that runs a mutation in a task of its own: the request waits for
/// it, but dropping the request does not stop it. Reads are left alone, nobody
/// waits for their answer any more.
///
/// It goes outside the audit middleware, so that the action and its journal row
/// go together. The body is read first: a slow one is still stopped by the
/// request timeout. The login routes stay out of it: a session nobody receives
/// is of no use.
///
/// A body over the limit or broken is not waited for: the request goes on
/// uncarried, so that the layers inside see it and journal it, and
/// [`refuse_uncarried`] stops it before the handler. The two go together.
///
/// A route whose body is large or whose work is long stays out of it too: it
/// gives only its last writes to [`carried`].
///
/// The end of the process still stops the action. The bans are then completed
/// at the next start (`reconcile_member_bans`).
pub(crate) async fn carry_through(request: Request, next: Next) -> Response {
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return next.run(request).await;
    }
    let (mut request, uncarried) = received(request).await;
    if let Some(uncarried) = uncarried {
        request.extensions_mut().insert(uncarried);
        return next.run(request).await;
    }
    carried(next.run(request)).await
}

/// Why [`carry_through`] let a request go without carrying it.
#[derive(Debug, Clone, Copy)]
enum Uncarried {
    /// Its body goes over the limit of the server.
    TooLarge,
    /// Its body stopped before its end.
    Broken,
}

/// Middleware that refuses the requests [`carry_through`] did not carry: a
/// handler that does not read its body would otherwise act on them, and stop
/// half-way if the client went away.
///
/// It goes right around the handlers, inside the layers that journal or set
/// headers. It answers before the handler checks any right.
pub(crate) async fn refuse_uncarried(request: Request, next: Next) -> Response {
    let (status, code) = match request.extensions().get::<Uncarried>() {
        None => return next.run(request).await,
        Some(Uncarried::TooLarge) => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
        Some(Uncarried::Broken) => (StatusCode::BAD_REQUEST, "invalid_payload"),
    };
    ApiError::new(status, code).into_response()
}

/// Runs `action` in a task of its own, and waits for its answer: dropping the
/// caller does not stop it.
///
/// The task starts when this is first awaited, without waiting for anything: a
/// caller that gets there has its action carried to the end.
pub(crate) async fn carried(action: impl Future<Output = Response> + Send + 'static) -> Response {
    match tokio::spawn(action.in_current_span()).await {
        Ok(response) => response,
        Err(failure) => match failure.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // Nothing cancels the task but the runtime, on its way out.
            Err(cancelled) => {
                tracing::error!(error = %cancelled, "action interrupted by the server's stop");
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error").into_response()
            }
        },
    }
}

/// Waits for the whole body of `request`.
///
/// When the body is broken or goes over the limit of the server, the request
/// has what came of it, and the rest as it comes.
async fn received(request: Request) -> (Request, Option<Uncarried>) {
    let (parts, body) = request.into_parts();
    let mut incoming = body.into_data_stream();
    let mut start = Vec::new();
    let (uncarried, failure) = loop {
        match incoming.next().await {
            None => return (Request::from_parts(parts, Body::from(start)), None),
            Some(Err(error)) => break (Uncarried::Broken, Some(Err(error))),
            Some(Ok(chunk)) => start.extend_from_slice(&chunk),
        }
        if start.len() > MAX_REQUEST_BODY_BYTES {
            break (Uncarried::TooLarge, None);
        }
    };
    let body = stream::iter([Ok(Bytes::from(start))].into_iter().chain(failure)).chain(incoming);
    let request = Request::from_parts(parts, Body::from_stream(body));
    (request, Some(uncarried))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use axum::routing::get;
    use axum::Router;
    use tokio::sync::Semaphore;
    use tower::ServiceExt as _;

    use super::*;

    /// A route whose handler waits for `gate`, then counts itself in `done`.
    fn gated(gate: &Arc<Semaphore>, done: &Arc<Semaphore>) -> Router {
        let (gate, done) = (Arc::clone(gate), Arc::clone(done));
        let handler = move || {
            let (gate, done) = (Arc::clone(&gate), Arc::clone(&done));
            async move {
                gate.acquire().await.unwrap().forget();
                done.add_permits(1);
                "done"
            }
        };
        Router::new()
            .route("/", get(handler.clone()).post(handler))
            .layer(axum::middleware::from_fn(carry_through))
    }

    /// Starts a request, lets its handler reach the gate, then drops it and
    /// opens the gate.
    async fn abandoned(method: Method, gate: &Semaphore, app: Router) {
        let request = Request::builder()
            .method(method)
            .uri("/")
            .body(Body::empty())
            .unwrap();
        drop_when_waiting(app, request).await;
        gate.add_permits(1);
    }

    /// Starts a request, leaves it the time to settle, then drops it.
    async fn drop_when_waiting(app: Router, request: Request) {
        let mut response = pin!(app.oneshot(request));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(
            response.as_mut().poll(&mut context),
            Poll::Pending
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[tokio::test]
    async fn a_running_mutation_survives_its_request() {
        let (gate, done) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
        abandoned(Method::POST, &gate, gated(&gate, &done)).await;
        tokio::time::timeout(Duration::from_secs(10), done.acquire())
            .await
            .expect("the mutation stopped with its request")
            .unwrap()
            .forget();
    }

    #[tokio::test]
    async fn a_read_stops_with_its_request() {
        let (gate, done) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
        abandoned(Method::GET, &gate, gated(&gate, &done)).await;
        // The gate is open: only a handler that still runs would go through it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(done.available_permits(), 0);
        assert_eq!(gate.available_permits(), 1);
    }

    #[tokio::test]
    async fn a_body_still_arriving_stops_with_its_request() {
        async fn read(_body: Bytes) {}
        let app: Router = Router::new()
            .route("/", axum::routing::post(read))
            .layer(axum::middleware::from_fn(carry_through));
        let held = Arc::new(());
        let connection = Arc::clone(&held);
        let endless = futures_util::stream::poll_fn(move |_| {
            let _open = &connection;
            Poll::<Option<Result<Bytes, std::io::Error>>>::Pending
        });
        let request = Request::post("/").body(Body::from_stream(endless)).unwrap();
        drop_when_waiting(app, request).await;
        assert_eq!(Arc::strong_count(&held), 1, "the body is still awaited");
    }

    #[tokio::test]
    async fn a_body_reaches_the_handler_within_the_limit_of_its_route() {
        async fn echo(body: Bytes) -> Bytes {
            body
        }
        let app: Router = Router::new()
            .route("/", axum::routing::post(echo))
            .layer(axum::middleware::from_fn(carry_through))
            .layer(axum::extract::DefaultBodyLimit::max(4));
        for (sent, status) in [
            ("1234", StatusCode::OK),
            ("12345", StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let request = Request::post("/").body(Body::from(sent)).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), status, "{sent}");
            if status == StatusCode::OK {
                let body = axum::body::to_bytes(response.into_body(), 16).await;
                assert_eq!(body.unwrap(), sent);
            }
        }
    }

    #[tokio::test]
    async fn a_body_over_the_limit_or_broken_reaches_the_route_as_it_came() {
        async fn read(body: Body) -> String {
            let (mut size, mut failures) = (0, 0);
            let mut chunks = body.into_data_stream();
            while let Some(chunk) = chunks.next().await {
                match chunk {
                    Ok(chunk) => size += chunk.len(),
                    Err(_) => failures += 1,
                }
            }
            format!("{size} bytes, {failures} failures")
        }
        let app: Router = Router::new()
            .route("/", axum::routing::post(read))
            .layer(axum::middleware::from_fn(carry_through));
        let half = Bytes::from(vec![0; MAX_REQUEST_BODY_BYTES / 2 + 1]);
        let large = vec![Ok(half.clone()), Ok(half.clone()), Ok(half.clone())];
        let broken = vec![Ok(half.clone()), Err(std::io::Error::other("cut"))];
        for (chunks, expected) in [
            (large, format!("{} bytes, 0 failures", half.len() * 3)),
            (broken, format!("{} bytes, 1 failures", half.len())),
        ] {
            let body = Body::from_stream(stream::iter(chunks));
            let request = Request::post("/").body(body).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let body = axum::body::to_bytes(response.into_body(), 64).await;
            assert_eq!(body.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn a_handler_that_reads_no_body_never_runs_uncarried() {
        let runs = Arc::new(Semaphore::new(0));
        let counter = Arc::clone(&runs);
        let app: Router = Router::new()
            .route(
                "/",
                axum::routing::delete(move || async move { counter.add_permits(1) }),
            )
            .layer(axum::middleware::from_fn(refuse_uncarried))
            .layer(axum::middleware::from_fn(carry_through));
        let limit = Bytes::from(vec![0; MAX_REQUEST_BODY_BYTES]);
        let one = Bytes::from_static(b"1");
        let broken = || Err(std::io::Error::other("cut"));
        for (chunks, status, ran) in [
            (vec![Ok(limit.clone())], StatusCode::OK, 1),
            (
                vec![Ok(limit), Ok(one.clone())],
                StatusCode::PAYLOAD_TOO_LARGE,
                1,
            ),
            (vec![Ok(one), broken()], StatusCode::BAD_REQUEST, 1),
            (Vec::new(), StatusCode::OK, 2),
        ] {
            let body = Body::from_stream(stream::iter(chunks));
            let request = Request::delete("/").body(body).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(runs.available_permits(), ran, "{status}");
        }
    }

    #[tokio::test]
    async fn no_more_of_a_body_is_kept_than_the_limit_asks() {
        async fn refuse(_body: Body) {}
        let app: Router = Router::new()
            .route("/", axum::routing::post(refuse))
            .layer(axum::middleware::from_fn(carry_through));
        let half = Bytes::from(vec![0; MAX_REQUEST_BODY_BYTES / 2]);
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&sent);
        let chunks = stream::iter(0..10).map(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok::<_, std::io::Error>(half.clone())
        });
        let request = Request::post("/").body(Body::from_stream(chunks)).unwrap();
        drop(app.oneshot(request).await);
        // Two halves are within the limit, the third goes over it.
        assert_eq!(sent.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    #[tokio::test]
    #[should_panic(expected = "a bug in the handler")]
    async fn a_panic_still_reaches_the_request() {
        async fn broken() {
            panic!("a bug in the handler");
        }
        let app: Router = Router::new()
            .route("/", axum::routing::post(broken))
            .layer(axum::middleware::from_fn(carry_through));
        let request = Request::post("/").body(Body::empty()).unwrap();
        drop(app.oneshot(request).await);
    }
}
