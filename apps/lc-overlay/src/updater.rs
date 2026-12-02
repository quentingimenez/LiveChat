//! Automatic updates (Tauri 2 updater plugin).
//!
//! The overlay reads `latest.json` from the GitHub release marked *Latest*
//! right at start, every time the board opens or closes, then every
//! `CHECK_INTERVAL` (15 minutes) while LiveChat runs. A failed check is retried
//! quickly, with an exponential backoff capped at `CHECK_INTERVAL`: a machine
//! started at login often has no network yet, and waiting six hours for the
//! next check kept old versions installed for days. A newer version is
//! downloaded and its minisign signature verified in the background, then kept
//! in memory.
//!
//! Release builds then install it on their own as soon as the overlay is free
//! (no media on screen or queued, no upload running, no placement, board hidden
//! or minimized). During `LAUNCH_INSTALL_WINDOW` after the process starts, an
//! open board does not block the install: an update found at launch is applied
//! right away, as users expect. When the overlay never stays free, the update
//! is installed when LiveChat quits (tray › Quitter), so the download is not
//! lost. The `autoUpdate` device setting turns that zero-click path off: the
//! board then announces the download and offers the installation in a banner,
//! and the quit install is skipped. Manual installs stay available (banner and
//! Settings), and the NSIS installer runs in passive mode and relaunches
//! LiveChat; the quit install skips the relaunch, so the update applies at the
//! next start.
//!
//! Debug builds skip the periodic checks and the automatic install; opening or
//! closing the board and the Settings button still check.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_updater::{Update, UpdaterExt};

/// Delay between two regular checks once the updater works.
const CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// First delay before retrying a failed check (network not ready yet, etc.).
const RETRY_INTERVAL: Duration = Duration::from_secs(60);
/// After a launch, an open board does not delay the install this long: the
/// update found at start is applied immediately, as expected from a startup.
const LAUNCH_INSTALL_WINDOW: Duration = Duration::from_secs(5 * 60);
/// How often the automatic installer looks at the overlay state.
const AUTO_INSTALL_POLL: Duration = Duration::from_secs(2);

/// Updater state shown to the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    Idle,
    Checking,
    Downloading,
    UpToDate,
    Ready,
    Error,
}

/// `settings.update`, `overlay_check_updates` and `overlay_install_update` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub state: UpdateState,
    pub current_version: String,
    pub available_version: Option<String>,
    pub message: String,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Checking,
    Downloading {
        version: String,
    },
    UpToDate,
    Ready {
        update: Box<Update>,
        bytes: Vec<u8>,
    },
    Failed {
        message: String,
    },
}

/// Managed state: the current phase, with the verified package once ready.
pub struct UpdaterState {
    phase: Mutex<Phase>,
    /// Process start, the base of [`LAUNCH_INSTALL_WINDOW`].
    started: Instant,
}

impl Default for UpdaterState {
    fn default() -> Self {
        Self {
            phase: Mutex::new(Phase::default()),
            started: Instant::now(),
        }
    }
}

impl UpdaterState {
    fn phase(&self) -> MutexGuard<'_, Phase> {
        self.phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn status(&self) -> UpdateStatus {
        let phase = self.phase();
        match &*phase {
            Phase::Idle => describe(UpdateState::Idle, None, None),
            Phase::Checking => describe(UpdateState::Checking, None, None),
            Phase::Downloading { version } => {
                describe(UpdateState::Downloading, Some(version), None)
            }
            Phase::UpToDate => describe(UpdateState::UpToDate, None, None),
            Phase::Ready { update, .. } => {
                describe(UpdateState::Ready, Some(&update.version), None)
            }
            Phase::Failed { message } => describe(UpdateState::Error, None, Some(message)),
        }
    }

    /// Version waiting to be installed, if any.
    pub fn ready_version(&self) -> Option<String> {
        match &*self.phase() {
            Phase::Ready { update, .. } => Some(update.version.clone()),
            _ => None,
        }
    }

    fn set(&self, phase: Phase) {
        *self.phase() = phase;
    }
}

fn current_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Builds the status shown for a state (pure, for tests).
fn describe(state: UpdateState, version: Option<&str>, error: Option<&str>) -> UpdateStatus {
    let version_text = version.unwrap_or("?");
    let message = match state {
        UpdateState::Idle => "Les mises à jour sont vérifiées automatiquement.".to_string(),
        UpdateState::Checking => "Recherche d'une mise à jour…".to_string(),
        UpdateState::Downloading => format!("Téléchargement de la version {version_text}…"),
        UpdateState::UpToDate => "LiveChat est à jour.".to_string(),
        UpdateState::Ready => format!("La version {version_text} est prête à être installée."),
        UpdateState::Error => format!(
            "Échec de la mise à jour : {}",
            error.unwrap_or("erreur inconnue")
        ),
    };
    UpdateStatus {
        state,
        current_version: current_version(),
        available_version: version.map(str::to_string),
        message,
    }
}

/// Tells the board (Settings › Mise à jour, and the banner) that the updater
/// state changed.
fn publish(app: &AppHandle<Wry>) {
    if let Err(error) = crate::events::emit_device_settings(app) {
        tracing::debug!(%error, "échec d'émission overlay://device-settings (updater)");
    }
}

/// Checks right away, then every `CHECK_INTERVAL` (retrying a failed check
/// sooner), and installs the update on its own once the overlay is free
/// (release builds only).
pub fn start(app: &AppHandle<Wry>) {
    if cfg!(debug_assertions) {
        tracing::info!(
            "build de debug : pas de vérification périodique ni d'installation automatique des mises à jour"
        );
        return;
    }
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut failures = 0_u32;
        loop {
            let status = check_and_download(&handle).await;
            log_check(&status);
            failures = if status.state == UpdateState::Error {
                failures.saturating_add(1)
            } else {
                0
            };
            tokio::time::sleep(next_check_delay(failures)).await;
        }
    });
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        auto_install(&handle).await;
    });
}

/// Checks without waiting for the result (board opening and closing).
pub fn check_in_background(app: &AppHandle<Wry>) {
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        log_check(&check_and_download(&handle).await);
    });
}

fn log_check(status: &UpdateStatus) {
    tracing::info!(state = ?status.state, message = %status.message, "vérification des mises à jour");
}

/// Delay before the next regular check: `CHECK_INTERVAL` once a check
/// succeeded, otherwise an exponential backoff starting at `RETRY_INTERVAL`
/// and capped at `CHECK_INTERVAL` (pure, for tests).
fn next_check_delay(failures: u32) -> Duration {
    if failures == 0 {
        return CHECK_INTERVAL;
    }
    let exponent = failures.saturating_sub(1).min(4);
    RETRY_INTERVAL
        .saturating_mul(1_u32 << exponent)
        .min(CHECK_INTERVAL)
}

/// Whether installing now would disturb nothing (pure, for tests).
///
/// `board_in_the_way` must already ignore a minimized board (visible and not
/// minimized, see `windows::board_blocks_install`). `since_launch` comes from
/// [`UpdaterState::started`]: an update found at launch is installed right away
/// even with the board open, and the board then has to be closed.
fn should_install(
    auto_update: bool,
    ready: bool,
    board_in_the_way: bool,
    placement_active: bool,
    uploading: bool,
    playback_idle: bool,
    since_launch: Duration,
) -> bool {
    auto_update
        && ready
        && !placement_active
        && !uploading
        && playback_idle
        && (!board_in_the_way || since_launch <= LAUNCH_INSTALL_WINDOW)
}

/// Whether installing the ready update right now would interrupt nothing.
fn auto_install_eligible(app: &AppHandle<Wry>, now: Instant) -> bool {
    let updater = app.state::<UpdaterState>();
    let state = app.state::<crate::state::AppState>();
    should_install(
        state.config_snapshot().auto_update,
        updater.ready_version().is_some(),
        crate::windows::board_blocks_install(app),
        crate::placement::is_active(),
        app.state::<crate::net::upload::UploadRegistry>()
            .has_active(),
        state.playback_idle(),
        now.saturating_duration_since(updater.started),
    )
}

/// Installs the ready update as soon as nothing would be interrupted: right
/// away at launch (the board may still be open), then once the board is
/// hidden and no media, upload or placement is active. Nothing is downloaded
/// here: only the package already verified by `check_and_download` is
/// installed.
async fn auto_install(app: &AppHandle<Wry>) {
    loop {
        if auto_install_eligible(app, Instant::now()) {
            match install(app) {
                Ok(()) => tracing::info!("mise à jour lancée automatiquement"),
                // The failed phase makes the updater empty again; a later check
                // can download the update anew and retry.
                Err(error) => tracing::warn!(%error, "installation automatique impossible"),
            }
        }
        tokio::time::sleep(AUTO_INSTALL_POLL).await;
    }
}

/// Checks for a newer version and downloads it. Does nothing while a check
/// runs or an update is already waiting to be installed.
pub async fn check_and_download(app: &AppHandle<Wry>) -> UpdateStatus {
    let state = app.state::<UpdaterState>();
    {
        let mut phase = state.phase();
        if matches!(
            *phase,
            Phase::Checking | Phase::Downloading { .. } | Phase::Ready { .. }
        ) {
            drop(phase);
            return state.status();
        }
        *phase = Phase::Checking;
    }
    publish(app);

    let next = match find_update(app).await {
        Ok(None) => Phase::UpToDate,
        Ok(Some(update)) => {
            state.set(Phase::Downloading {
                version: update.version.clone(),
            });
            publish(app);
            match update.download(|_, _| {}, || {}).await {
                Ok(bytes) => {
                    tracing::info!(version = %update.version, "mise à jour téléchargée et vérifiée");
                    Phase::Ready {
                        update: Box::new(update),
                        bytes,
                    }
                }
                Err(error) => Phase::Failed {
                    message: error.to_string(),
                },
            }
        }
        Err(message) => Phase::Failed { message },
    };
    state.set(next);
    publish(app);
    state.status()
}

async fn find_update(app: &AppHandle<Wry>) -> Result<Option<Update>, String> {
    let updater = app.updater().map_err(|error| error.to_string())?;
    updater.check().await.map_err(|error| error.to_string())
}

/// Installs the downloaded update and relaunches LiveChat: the NSIS installer
/// runs in passive mode. On Windows this does not return when it succeeds.
pub fn install(app: &AppHandle<Wry>) -> Result<(), String> {
    install_with(app, true)
}

/// Whether quitting should install the ready update: only when automatic
/// installs are on (pure, for tests).
fn quit_install_planned(auto_update: bool, ready: bool) -> bool {
    auto_update && ready
}

/// Installs the downloaded update when LiveChat is quitting, without relaunching
/// it: the update applies at the next start instead of being lost. A device
/// that turned automatic installs off keeps the update for a manual install.
pub fn install_on_quit(app: &AppHandle<Wry>) -> Result<(), String> {
    let auto_update = app
        .state::<crate::state::AppState>()
        .config_snapshot()
        .auto_update;
    let ready = app.state::<UpdaterState>().ready_version().is_some();
    if !quit_install_planned(auto_update, ready) {
        return Ok(());
    }
    install_with(app, false)
}

/// Installs the ready update. `restart` relaunches LiveChat once the installer
/// ran; quitting for good passes `false`.
fn install_with(app: &AppHandle<Wry>, restart: bool) -> Result<(), String> {
    let state = app.state::<UpdaterState>();
    let (update, bytes) = match std::mem::take(&mut *state.phase()) {
        Phase::Ready { update, bytes } => (update, bytes),
        other => {
            state.set(other);
            return Err("Aucune mise à jour prête à installer.".to_string());
        }
    };
    tracing::info!(version = %update.version, restart, "installation de la mise à jour");
    // The plugin cleans the tray up and exits the process once the installer
    // is launched: Windows then closes the sockets and frees the shortcuts.
    let update = (*update).restart_after_install(restart);
    if let Err(error) = update.install(&bytes) {
        let message = error.to_string();
        tracing::warn!(%message, "échec du lancement de l'installeur");
        state.set(Phase::Failed {
            message: message.clone(),
        });
        publish(app);
        return Err(message);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Directly after the process started.
    const AT_LAUNCH: Duration = Duration::ZERO;

    /// One second after the launch install window closed.
    fn after_launch() -> Duration {
        LAUNCH_INSTALL_WINDOW + Duration::from_secs(1)
    }

    /// Update ready, automatic installs on, overlay free and board hidden.
    fn free_at(since_launch: Duration) -> bool {
        should_install(true, true, false, false, false, true, since_launch)
    }

    #[test]
    fn status_serializes_in_camel_case_with_snake_case_states() {
        let status = describe(UpdateState::Ready, Some("3.2.0"), None);
        let value = serde_json::to_value(&status).expect("sérialisation");
        assert_eq!(value["state"], "ready");
        assert_eq!(value["currentVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(value["availableVersion"], "3.2.0");
        assert_eq!(
            value["message"],
            "La version 3.2.0 est prête à être installée."
        );
        let value = serde_json::to_value(describe(UpdateState::UpToDate, None, None))
            .expect("sérialisation");
        assert_eq!(value["state"], "up_to_date");
        assert!(value["availableVersion"].is_null());
    }

    /// Regression: the installer used to wait for the overlay to stay free for
    /// a full minute, so a free overlay at launch never installed right away.
    #[test]
    fn installs_as_soon_as_the_overlay_is_free() {
        assert!(free_at(AT_LAUNCH));
        assert!(free_at(Duration::from_secs(1)));
        assert!(free_at(Duration::from_secs(5)));
    }

    #[test]
    fn installs_at_launch_even_with_the_board_open() {
        assert!(should_install(
            true, true, true, false, false, true, AT_LAUNCH
        ));
        assert!(should_install(
            true,
            true,
            true,
            false,
            false,
            true,
            LAUNCH_INSTALL_WINDOW
        ));
    }

    #[test]
    fn waits_for_the_board_to_close_after_the_launch_window() {
        assert!(!should_install(
            true,
            true,
            true,
            false,
            false,
            true,
            after_launch()
        ));
        // A hidden or minimized board is not in the way anymore.
        assert!(free_at(after_launch()));
    }

    #[test]
    fn never_installs_while_the_overlay_is_busy() {
        // Placement in progress.
        assert!(!should_install(
            true, true, false, true, false, true, AT_LAUNCH
        ));
        // Upload in progress.
        assert!(!should_install(
            true, true, false, false, true, true, AT_LAUNCH
        ));
        // Media playing or queued.
        assert!(!should_install(
            true, true, false, false, false, false, AT_LAUNCH
        ));
        // The launch window does not lift those guards either.
        assert!(!should_install(
            true, true, true, false, false, false, AT_LAUNCH
        ));
    }

    #[test]
    fn never_installs_with_the_setting_off_or_without_a_ready_update() {
        assert!(!should_install(
            false, true, false, false, false, true, AT_LAUNCH
        ));
        assert!(!should_install(
            true, false, false, false, false, true, AT_LAUNCH
        ));
        assert!(!should_install(
            false,
            true,
            false,
            false,
            false,
            true,
            after_launch()
        ));
    }

    #[test]
    fn retries_a_failed_check_quickly_then_backs_off_to_the_regular_interval() {
        assert_eq!(next_check_delay(0), CHECK_INTERVAL);
        assert_eq!(next_check_delay(1), Duration::from_secs(60));
        assert_eq!(next_check_delay(2), Duration::from_secs(120));
        assert_eq!(next_check_delay(3), Duration::from_secs(240));
        assert_eq!(next_check_delay(4), Duration::from_secs(480));
        // 16 × 60 s is capped at the regular interval.
        assert_eq!(next_check_delay(5), CHECK_INTERVAL);
        assert_eq!(next_check_delay(u32::MAX), CHECK_INTERVAL);
    }

    #[test]
    fn quitting_only_installs_when_automatic_installs_are_on() {
        assert!(quit_install_planned(true, true));
        assert!(!quit_install_planned(false, true));
        assert!(!quit_install_planned(true, false));
        assert!(!quit_install_planned(false, false));
    }

    #[test]
    fn errors_carry_the_cause() {
        let status = describe(UpdateState::Error, None, Some("signature invalide"));
        assert_eq!(
            status.message,
            "Échec de la mise à jour : signature invalide"
        );
    }

    #[test]
    fn a_new_state_starts_idle_with_nothing_to_install() {
        let state = UpdaterState::default();
        assert_eq!(state.status().state, UpdateState::Idle);
        assert_eq!(state.ready_version(), None);
    }
}
