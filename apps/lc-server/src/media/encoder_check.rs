//! GPU encoder check, run once at startup.
//!
//! The check starts ffmpeg twice (about one second). Run in the background at
//! startup, it no longer delays the first media of a restarted server.

use lc_media::config::VideoEncoder;
use lc_media::transcode::warm_nvenc;
use tokio::task::JoinHandle;

use super::settings::media_config_for_state;
use crate::app::AppState;

/// Checks the GPU encoder in the background; startup never waits for it.
///
/// A check that failed, or was still running when the first media arrived, only
/// means that this media runs its own. A server set to encode on its processor
/// needs no check.
pub fn spawn_encoder_check(state: &AppState) -> JoinHandle<bool> {
    let config = media_config_for_state(state);
    tokio::spawn(async move {
        if config.video.encoder == VideoEncoder::LibX264 {
            return false;
        }
        warm_nvenc(&config.tools.ffmpeg, config.download.timeout).await
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::path::Path;
    use std::sync::Arc;

    use super::super::normalizing::nvenc_is_available;
    use super::super::normalizing_tests::ffmpeg_with_nvenc;
    use super::*;
    use crate::config::Config;
    use crate::shutdown::Shutdown;

    fn state(ffmpeg: &Path, encoder: &str) -> AppState {
        let config = Config::from_pairs(
            [
                ("API_URL", "http://localhost:3000"),
                ("FFMPEG_BINARY", ffmpeg.to_str().unwrap()),
                ("MEDIA_VIDEO_ENCODER", encoder),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned())),
        )
        .expect("valid test configuration");
        AppState::new(Arc::new(config), None, Shutdown::detached())
    }

    /// The media that follow must not run the check again: here ffmpeg is gone
    /// and the answer still comes back.
    #[tokio::test]
    async fn the_startup_check_answers_for_the_media_that_follow() {
        let directory = tempfile::tempdir().unwrap();
        let ffmpeg = ffmpeg_with_nvenc(directory.path());
        let state = state(&ffmpeg, "auto");

        assert!(spawn_encoder_check(&state).await.unwrap());

        std::fs::remove_file(&ffmpeg).unwrap();
        assert!(nvenc_is_available(&media_config_for_state(&state)).await);
    }

    /// A GPU that was not ready at startup is found by the first media.
    #[tokio::test]
    async fn a_failed_startup_check_is_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let ffmpeg = ffmpeg_with_nvenc(directory.path());
        let state = state(&ffmpeg, "auto");
        std::fs::remove_file(&ffmpeg).unwrap();

        assert!(!spawn_encoder_check(&state).await.unwrap());

        ffmpeg_with_nvenc(directory.path());
        assert!(nvenc_is_available(&media_config_for_state(&state)).await);
    }

    #[tokio::test]
    async fn the_software_encoder_needs_no_check() {
        let directory = tempfile::tempdir().unwrap();
        let ffmpeg = ffmpeg_with_nvenc(directory.path());
        assert!(!spawn_encoder_check(&state(&ffmpeg, "libx264"))
            .await
            .unwrap());
    }
}
