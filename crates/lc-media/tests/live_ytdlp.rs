//! Lives seen through yt-dlp, with test doubles of yt-dlp (no network).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use lc_media::config::MediaConfig;
use lc_media::download::{download_with_ytdlp, YtdlpOptions};
use lc_media::live::{probe_live, LiveProbe};
use lc_media::MediaErrorCode;

/// yt-dlp test double shipped with the sources.
fn fake_ytdlp(name: &str) -> PathBuf {
    let extension = if cfg!(windows) { "cmd" } else { "sh" };
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.{extension}"))
}

fn config_with(ytdlp: PathBuf) -> MediaConfig {
    let mut config = MediaConfig::default();
    config.tools.ytdlp = ytdlp;
    config
}

#[tokio::test]
async fn a_download_that_turns_out_live_reports_a_live_stream() {
    let config = config_with(fake_ytdlp("fake-ytdlp-skips-live"));
    let temp_dir = tempfile::tempdir().unwrap();
    let error = download_with_ytdlp(
        &config,
        "https://www.youtube.com/watch?v=jfKfPfyJRdk",
        temp_dir.path(),
        &YtdlpOptions::default(),
    )
    .await
    .expect_err("un direct ne se télécharge pas");
    assert_eq!(error.code(), MediaErrorCode::LiveStream, "{error:?}");
}

#[tokio::test]
async fn a_running_live_is_probed_online() {
    let config = config_with(fake_ytdlp("fake-ytdlp-probe-online"));
    let probe = probe_live(&config, "https://www.twitch.tv/somechannel")
        .await
        .unwrap();
    let LiveProbe::Online(stream) = probe else {
        panic!("direct en cours attendu : {probe:?}");
    };
    assert_eq!(stream.title.as_deref(), Some("lofi radio"));
    assert_eq!(stream.inputs.len(), 1);
    assert_eq!(stream.inputs[0].url, "https://usher.example/live.m3u8");
}

#[tokio::test]
async fn an_offline_channel_is_probed_offline_not_failed() {
    let config = config_with(fake_ytdlp("fake-ytdlp-probe-offline"));
    let probe = probe_live(&config, "https://www.twitch.tv/somechannel")
        .await
        .unwrap();
    assert_eq!(probe, LiveProbe::Offline);
}

#[tokio::test]
async fn another_probe_failure_stays_an_error() {
    let config = config_with(fake_ytdlp("fake-ytdlp-probe-broken"));
    let error = probe_live(&config, "https://www.youtube.com/@x/live")
        .await
        .expect_err("une vidéo indisponible n'est pas un direct hors ligne");
    assert_ne!(error.code(), MediaErrorCode::LiveOffline);
}
