#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Backups of a running server (AUD-A5-014), on the real `lc-server` binary.
//!
//! With `BACKUP_DIR` set, the server must write a snapshot of its base at
//! startup, a snapshot that restores the data it held, and `/health` must
//! report `backup: ok`. A backup that cannot be written, or an off-site copy
//! older than `BACKUP_OFFSITE_MAX_AGE_HOURS`, must turn `backup` to `stale`
//! without degrading `status`: playback keeps working, the outside probe is
//! what raises the alert.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use reqwest::Client;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::time::{sleep, Instant};

/// Budget for the server to reach an expected state.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Polling cadence of the files and of `/health`.
const POLL: Duration = Duration::from_millis(200);

async fn reserve_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

/// A server process killed when the test ends, whatever its outcome.
struct Server {
    child: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.child.start_kill().ok();
    }
}

impl Server {
    async fn start(dir: &Path, extra: &[(&str, String)]) -> Self {
        let port = reserve_port().await;
        let media = dir.join("media");
        std::fs::create_dir_all(&media).unwrap();
        let mut command = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_lc-server")));
        command
            .env("PORT", port.to_string())
            .env("LISTEN_ADDRESS", "127.0.0.1")
            .env("API_URL", format!("http://127.0.0.1:{port}"))
            .env(
                "DATABASE_URL",
                format!("file:{}", dir.join("livechat.sqlite").display()),
            )
            .env("MEDIA_STORAGE_DIR", &media)
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        for (name, value) in extra {
            command.env(name, value);
        }
        Self {
            child: command.spawn().unwrap(),
            port,
        }
    }

    /// Polls `/health` until `accept` holds, and returns that body.
    async fn health_until(&mut self, what: &str, accept: impl Fn(&Value) -> bool) -> Value {
        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let url = format!("http://127.0.0.1:{}/health", self.port);
        let deadline = Instant::now() + TIMEOUT;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("lc-server exited: {status}");
            }
            if let Ok(response) = client.get(&url).send().await {
                if let Ok(body) = response.json::<Value>().await {
                    if accept(&body) {
                        return body;
                    }
                    last = body;
                }
            }
            sleep(POLL).await;
        }
        panic!("/health never reported {what} within {TIMEOUT:?}; last body: {last}");
    }
}

/// Writes a row the snapshot must carry, in a base the server then opens.
async fn seed(dir: &Path) {
    let db = lc_db::Db::open(dir.join("livechat.sqlite"), &lc_db::DbConfig::default())
        .await
        .unwrap();
    db.set_metadata("backup_probe", "seeded before start")
        .await
        .unwrap();
    db.close().await;
}

fn snapshots(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("livechat-") && name.ends_with(".sqlite"))
        })
        .collect();
    found.sort();
    found
}

fn backup_is(value: &'static str) -> impl Fn(&Value) -> bool {
    move |body| body.get("backup").and_then(Value::as_str) == Some(value)
}

#[tokio::test]
async fn a_running_server_writes_a_snapshot_that_restores_its_data() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;
    let backups = dir.path().join("backups");
    let mut server =
        Server::start(dir.path(), &[("BACKUP_DIR", backups.display().to_string())]).await;

    let body = server.health_until("backup ok", backup_is("ok")).await;
    assert_eq!(body["status"], "ok");
    let deadline = Instant::now() + TIMEOUT;
    while snapshots(&backups).is_empty() {
        assert!(
            Instant::now() < deadline,
            "no snapshot in {}",
            backups.display()
        );
        sleep(POLL).await;
    }
    let snapshot = snapshots(&backups).remove(0);
    drop(server);

    lc_db::verify_snapshot(&snapshot)
        .await
        .expect("the snapshot must pass the integrity check");
    let restored = lc_db::Db::open(&snapshot, &lc_db::DbConfig::default())
        .await
        .expect("the snapshot must open as a production base");
    assert_eq!(
        restored
            .get_metadata("backup_probe")
            .await
            .unwrap()
            .as_deref(),
        Some("seeded before start"),
        "the snapshot must hold the data of the running server"
    );
    restored.close().await;
}

#[tokio::test]
async fn an_unusable_backup_dir_is_stale_without_degrading_the_server() {
    let dir = tempfile::tempdir().unwrap();
    // A file where the directory should be: it cannot be created.
    let blocked = dir.path().join("not-a-directory");
    std::fs::write(&blocked, b"file").unwrap();
    let mut server =
        Server::start(dir.path(), &[("BACKUP_DIR", blocked.display().to_string())]).await;

    let body = server
        .health_until("backup stale", backup_is("stale"))
        .await;

    assert_eq!(
        body["status"], "ok",
        "a stale backup must not degrade playback"
    );
    assert_eq!(body["db"], "ok");
}

#[tokio::test]
async fn the_offsite_marker_age_drives_the_backup_state() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let marker = backups.join("offsite-ok");
    std::fs::write(&marker, b"").unwrap();
    let two_hours_ago = SystemTime::now() - Duration::from_secs(2 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&marker)
        .unwrap()
        .set_modified(two_hours_ago)
        .unwrap();
    let mut server = Server::start(
        dir.path(),
        &[
            ("BACKUP_DIR", backups.display().to_string()),
            ("BACKUP_OFFSITE_MAX_AGE_HOURS", "1".to_owned()),
        ],
    )
    .await;

    server
        .health_until("backup stale (old off-site marker)", backup_is("stale"))
        .await;

    // The host script touches the marker after a successful upload.
    std::fs::File::options()
        .write(true)
        .open(&marker)
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    let body = server
        .health_until("backup ok (fresh off-site marker)", backup_is("ok"))
        .await;
    assert_eq!(body["status"], "ok");
}
