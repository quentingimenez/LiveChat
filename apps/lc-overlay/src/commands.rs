//! Commandes exposées au bridge (`window.livechatOverlay`) et aux pages du
//! shell. Les noms suivent le contrat figé de `docs/rust/overlay-bridge.md`
//! §6.1 (`overlay_get_config`, `overlay_renderer_ready`, ...).
//!
//! Phase 8b : la télémétrie du renderer est traduite en trames WebSocket v2,
//! l'appairage passe par `POST {serverUrl}/overlay/pair/consume`, et les
//! déclenchements de média du board utilisent les trames `media.trigger` /
//! `stop.request` (plus de stub `socket_unavailable`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use lc_protocol::{
    AckOutcome, AckPayload, ClientMessage, MediaTrigger, MediaTriggerPayload, PauseRequestPayload,
    PlaybackEndedPayload, PlaybackEndedReason, PlaybackState as ProtocolPlaybackState,
    PlaybackStatePayload, SeekRequestPayload, StopRequestPayload, StopRequestSource,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager, State, WebviewWindow, Wry};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::config::{LayoutZone, MediaBindings, Membership, OverlayConfigView};
use crate::events;
use crate::layout_preview;
use crate::logfile::{LogHandle, PageLevel, PageReport};
use crate::net::api;
use crate::net::artwork;
use crate::net::fetch;
use crate::net::media_download;
use crate::net::pairing::{self, PairingRequest};
use crate::net::upload::{self, UploadEntry, UploadRegistry};
use crate::net::ws::{self, NetCommand};
use crate::placement;
use crate::screen::OwnedJob;
use crate::settings::{self, SettingsActionResponse, SettingsSetResponse, SettingsView};
use crate::soundboard::mic_setup;
use crate::soundboard::{self, SoundboardAction};
use crate::state::{AppState, GuildRemoval};
use crate::tray;
use crate::updater::{self, UpdateStatus};
use crate::windows;

/// How long `media_board_trigger` waits for the server `ack`.
const TRIGGER_ACK_TIMEOUT: Duration = Duration::from_secs(10);
/// Test card display time plus a small margin for the renderer timer.
const TEST_MEDIA_DURATION: Duration = Duration::from_millis(5_300);
/// `reason` of the `overlay://stop` (and of the renderer's report) for a
/// playback stopped on this device only.
const LOCAL_STOP_REASON: &str = "local";
static TEST_MEDIA_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Matrice d'autorisation IPC par fenêtre (AUD-A6-008).
///
/// Chaque page ne peut appeler que les commandes dont elle a besoin : une page
/// compromise (ex. contenu tiers) ne peut pas récupérer le token via
/// `overlay_get_config` depuis une autre fenêtre, ni déclencher l'updater ou
/// l'écriture du board. Les commandes non listées sont refusées.
const COMMAND_MATRIX: &[(&str, &[&str])] = &[
    (
        "overlay",
        &[
            "overlay_get_config",
            "overlay_renderer_ready",
            "overlay_report_error",
            "overlay_log",
            "overlay_report_playback_state",
            "overlay_report_playback_stop",
            "overlay_request_guild_pause",
            "overlay_placement_finish",
        ],
    ),
    (
        "board",
        &[
            "overlay_get_config",
            "overlay_report_error",
            "overlay_log",
            "media_board_get_bindings",
            "media_board_set_bindings",
            "media_board_trigger",
            "media_board_stop",
            "media_board_stop_local",
            "media_board_pause",
            "media_board_seek",
            "overlay_check_updates",
            "overlay_install_update",
            "open_repository",
            "pairing_consume",
            "guilds_list",
            "guild_select",
            "guild_set_muted",
            "guild_leave",
            "guild_api",
            "board_import",
            "settings_get",
            "settings_set",
            "settings_identify_displays",
            "settings_test_media",
            "settings_preview_layout",
            "settings_placement_start",
            "settings_placement_cancel",
            "board_take_pending_view",
            "board_take_guild_removals",
            "board_release",
            "media_upload_start",
            "media_upload_chunk",
            "media_upload_finish",
            "media_upload_cancel",
            "media_artwork_upload",
            "media_artwork_link",
            "media_download",
            "mic_setup_status",
            "mic_setup_run",
            "mic_test_sound",
            "soundboard_play",
            "soundboard_preview",
            "soundboard_stop",
            "soundboard_pause_toggle",
            "soundboard_replay",
            "soundboard_next",
            "soundboard_previous",
            "soundboard_random",
            "soundboard_playback_get",
            "soundboard_cache_get",
            "soundboard_outputs_get",
            "soundboard_meter_start",
            "soundboard_meter_stop",
            "soundboard_levels_get",
            "soundboard_check_accelerator",
            "shortcut_conflicts_get",
            "recorder_status",
            "recorder_save",
            "recorder_take_replay",
            "recorder_replay_track",
            "recorder_discard_replay",
        ],
    ),
];

/// Indique si `command` est autorisée pour la fenêtre `window_label`.
pub fn command_allowed(window_label: &str, command: &str) -> bool {
    COMMAND_MATRIX
        .iter()
        .find(|(label, _)| *label == window_label)
        .is_some_and(|(_, commands)| commands.contains(&command))
}

/// Refuse l'appel si la fenêtre émettrice n'est pas autorisée (AUD-A6-008).
fn ensure_allowed(window: &WebviewWindow<Wry>, command: &str) -> Result<(), String> {
    if command_allowed(window.label(), command) {
        return Ok(());
    }
    tracing::warn!(
        window = window.label(),
        command,
        "commande IPC refusée : non autorisée pour cette fenêtre"
    );
    Err(format!(
        "commande '{command}' non autorisée pour la fenêtre '{}'",
        window.label()
    ))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaBoardBindingsResponse {
    pub bindings: MediaBindings,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaBoardSetBindingsResponse {
    pub ok: bool,
    pub bindings: MediaBindings,
    pub failed_accelerators: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaBoardActionResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Result of `media_board_trigger`, once the server has acknowledged it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaBoardTriggerResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<AckOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingConsumeResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guild_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_mode: Option<bool>,
    pub message: String,
}

/// Payload de `overlay_report_error` (télémétrie renderer legacy).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RendererErrorPayload {
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// Payload de `overlay_report_playback_state`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RendererPlaybackStatePayload {
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    remaining_ms: Option<f64>,
}

/// Payload de `overlay_report_playback_stop`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RendererPlaybackStopPayload {
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

/// Payload de `media_board_trigger`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaTriggerRequest {
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    trigger: Option<String>,
    /// Guilde visée ; par défaut la guilde active.
    #[serde(default)]
    guild_id: Option<String>,
    /// Légende transitoire de la fenêtre de détails. Absente : le serveur
    /// relit l'ancien message de l'item (client antérieur).
    #[serde(default)]
    message: Option<String>,
}

/// Payload des commandes ciblant une guilde.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GuildRequest {
    #[serde(default)]
    guild_id: Option<String>,
    #[serde(default)]
    muted: Option<bool>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    body: Option<Value>,
}

/// Payload of `media_board_stop`: the guild and the media the board shows as
/// playing.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BoardStopRequest {
    #[serde(default)]
    guild_id: Option<String>,
    #[serde(default)]
    job_id: Option<String>,
}

/// Payload de `media_board_pause` / `overlay_request_guild_pause`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GuildPauseRequest {
    /// Guilde visée ; par défaut la guilde active.
    #[serde(default)]
    guild_id: Option<String>,
    #[serde(default)]
    paused: bool,
    /// Temps restant connu du demandeur, en millisecondes.
    #[serde(default)]
    remaining_ms: Option<u64>,
}

/// Payload de `media_board_seek` : déplacement relatif ou absolu de la lecture
/// partagée. Un seul des deux champs est renseigné.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GuildSeekRequest {
    /// Guilde visée ; par défaut la guilde active.
    #[serde(default)]
    guild_id: Option<String>,
    /// Déplacement relatif en secondes (négatif pour reculer).
    #[serde(default)]
    delta_sec: Option<f64>,
    /// Position cible dans le job, en fraction de sa durée (0.0 à 1.0).
    #[serde(default)]
    position_ratio: Option<f64>,
}

/// Paramètres of `media_upload_start`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaUploadStartRequest {
    #[serde(default)]
    guild_id: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    content_type: Option<String>,
    /// Size of the file, in bytes.
    #[serde(default)]
    size: Option<u64>,
    /// Board item whose media the uploaded file replaces (optional).
    #[serde(default)]
    replace_item_id: Option<String>,
    /// The file is played once on the overlays instead of joining the board.
    #[serde(default)]
    play_once: bool,
    /// Display time of the play once, in whole seconds (1..=600).
    #[serde(default)]
    display_duration_sec: Option<Value>,
    /// SHA-256 of the file, when the board could compute it.
    #[serde(default)]
    sha256: Option<String>,
    /// The bytes are sent and converted again, even when already cached.
    #[serde(default)]
    force_refresh: bool,
    /// `montage`: a temporary source of the montage editor, not a board item.
    #[serde(default)]
    purpose: Option<String>,
}

/// Payload of `media_upload_finish` / `media_upload_cancel`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaUploadRequest {
    #[serde(default)]
    upload_id: Option<String>,
}

/// Résultat d'une commande de gestion des guildes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuildActionResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// État à jour des guildes (même forme que `guilds_list`).
    pub guilds: Value,
}

/// Guilde visée par une commande : celle demandée, sinon la guilde active.
fn target_guild(state: &AppState, requested: Option<&str>) -> Option<String> {
    requested
        .map(str::trim)
        .filter(|guild_id| !guild_id.is_empty())
        .map(ToString::to_string)
        .or_else(|| state.active_guild())
}

/// Envoie une trame à une guilde précise.
fn send_protocol_to(
    app: &AppHandle<Wry>,
    guild_id: &str,
    message: ClientMessage,
    label: &str,
) -> bool {
    let sent = ws::send_command_to(app, guild_id, NetCommand::Send(message));
    if !sent {
        tracing::debug!(
            action = label,
            guild_id,
            "trame non envoyée : connexion WebSocket inactive"
        );
    }
    sent
}

/// Guilde à qui router une trame de télémétrie d'un job : la guilde
/// propriétaire du job (à l'écran, ou dernier affiché), sinon la guilde dont
/// le média est à l'écran, sinon la guilde active.
///
/// Passer par le propriétaire du job est indispensable en multi-guilde : un
/// rapport de fin tardif ne doit pas partir vers la guilde du média suivant.
fn playback_target(state: &AppState, job_id: &str) -> Option<String> {
    state
        .job_owner(job_id)
        .or_else(|| state.playback_guild())
        .or_else(|| state.active_guild())
}

/// Répercute un changement de guildes : raccourcis, settings renderer, tray,
/// événement `overlay://guilds`.
fn publish_guilds(app: &AppHandle<Wry>) {
    let state = app.state::<AppState>();
    crate::shortcuts::reapply_for_session(app);
    crate::soundboard::on_guilds_changed(app);
    if state.overlay_ready() {
        if let Err(error) = events::emit_settings(app, &state.view()) {
            tracing::debug!(%error, "échec d'émission des settings après changement de guilde");
        }
    }
    if let Err(error) = events::emit_device_settings(app) {
        tracing::debug!(%error, "échec d'émission de overlay://device-settings");
    }
    tray::refresh_tray(app);
    if let Err(error) = events::emit_guilds_changed(app) {
        tracing::debug!(%error, "échec d'émission de l'état des guildes");
    }
}

fn guild_action(state: &AppState, reason: Option<&str>) -> GuildActionResponse {
    GuildActionResponse {
        ok: reason.is_none(),
        reason: reason.map(ToString::to_string),
        guilds: state.guilds_payload(),
    }
}

fn playback_state_from_label(label: &str) -> Option<ProtocolPlaybackState> {
    match label.trim().to_ascii_lowercase().as_str() {
        "playing" | "play" => Some(ProtocolPlaybackState::Playing),
        "paused" | "pause" => Some(ProtocolPlaybackState::Paused),
        _ => None,
    }
}

fn ended_reason_from_label(label: Option<&str>) -> PlaybackEndedReason {
    match label.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("manual") => PlaybackEndedReason::Manual,
        Some("error") => PlaybackEndedReason::Error,
        _ => PlaybackEndedReason::Completed,
    }
}

/// Reason of the `playback.ended` sent for an end report of the renderer;
/// `None` when the server is told nothing.
///
/// The shell that asks a stop on this device only (`local`) tells the server
/// itself and frees the screen before the renderer obeys: the renderer's
/// report then finds the job off screen and ends nothing. A local stop can
/// also name a media that came back on screen meanwhile (a catch-up stop sent
/// just before the guild reconnected and played it again). The renderer
/// removed it, so this report freed the screen (`screen_freed`): the guild is
/// told, as a stop of this device only, instead of leaving a job on a screen
/// that shows nothing.
fn ended_reason_for_report(
    local: bool,
    screen_freed: bool,
    label: Option<&str>,
) -> Option<PlaybackEndedReason> {
    if !local {
        return Some(ended_reason_from_label(label));
    }
    screen_freed.then_some(PlaybackEndedReason::Local)
}

/// The renderer reports the end of a playback stopped on this device only.
fn is_local_stop_report(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| reason.trim().eq_ignore_ascii_case(LOCAL_STOP_REASON))
}

/// Converts a server `ack` into the board-facing trigger response (pure).
fn trigger_response_from_ack(ack: AckPayload) -> MediaBoardTriggerResponse {
    if ack.ok {
        return MediaBoardTriggerResponse {
            ok: true,
            reason: None,
            message: None,
            outcome: ack.outcome,
            position: ack.position,
            job_id: ack.job_id,
        };
    }
    let (reason, message) = match ack.error {
        Some(error) => (error.code, Some(error.message)),
        None => ("trigger_refused".to_string(), None),
    };
    MediaBoardTriggerResponse {
        ok: false,
        reason: Some(reason),
        message,
        outcome: None,
        position: None,
        job_id: None,
    }
}

/// Failure response for `media_board_trigger` (no ack involved).
fn trigger_failure(reason: &str) -> MediaBoardTriggerResponse {
    MediaBoardTriggerResponse {
        ok: false,
        reason: Some(reason.to_string()),
        message: None,
        outcome: None,
        position: None,
        job_id: None,
    }
}

fn action_failure(reason: &str) -> MediaBoardActionResponse {
    MediaBoardActionResponse {
        ok: false,
        reason: Some(reason.to_string()),
    }
}

/// A REST 401 means the guild token must be revalidated: ask the WebSocket
/// supervisor to reconnect (a 4401 close then purges the guild).
fn reconnect_on_unauthorized(app: &AppHandle<Wry>, guild_id: &str, response: &api::ApiResponse) {
    if response.status != 401 {
        return;
    }
    tracing::info!(
        guild_id,
        "401 REST : reconnexion WebSocket pour revalider le jeton"
    );
    if !ws::send_command_to(app, guild_id, NetCommand::Reconnect) {
        tracing::debug!(guild_id, "reconnexion non transmise : superviseur absent");
    }
}

fn upload_id_from_payload(payload: &Value) -> Option<String> {
    let parsed = serde_json::from_value::<MediaUploadRequest>(payload.clone()).unwrap_or_default();
    parsed
        .upload_id
        .map(|upload_id| upload_id.trim().to_string())
        .filter(|upload_id| !upload_id.is_empty())
}

/// Projette la configuration pour une fenêtre donnée (AUD-V2-O-002).
///
/// Le `clientToken` n'est utile qu'au board (via `authorizedFetch`) : il est
/// retiré de la projection de la fenêtre overlay (moindre privilège), et absent
/// pour tout label inconnu.
fn config_view_for_window(window_label: &str, mut view: OverlayConfigView) -> OverlayConfigView {
    if window_label != windows::BOARD_LABEL {
        view.client_token = None;
    }
    view
}

/// `board_take_pending_view` — view requested by the tray before the board was
/// loaded, consumed once (`null` when absent).
#[tauri::command]
pub fn board_take_pending_view(
    window: WebviewWindow<Wry>,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    ensure_allowed(&window, "board_take_pending_view")?;
    Ok(state.take_pending_board_view())
}

/// `board_release` — the page of a board left closed gives itself back: the
/// shell destroys the board's window and builds it again when the board is
/// shown (`windows::show_board`).
/// `false` when the shell keeps it (board on screen or minimized, upload in
/// progress, show on its way); the page asks again later.
#[tauri::command]
pub fn board_release(window: WebviewWindow<Wry>, app: AppHandle<Wry>) -> Result<bool, String> {
    ensure_allowed(&window, "board_release")?;
    Ok(windows::release_board_page(&app))
}

/// `board_take_guild_removals` — guilds purged automatically since the last
/// call (consumed once, empty when nothing was removed).
#[tauri::command]
pub fn board_take_guild_removals(
    window: WebviewWindow<Wry>,
    state: State<'_, AppState>,
) -> Result<Vec<GuildRemoval>, String> {
    ensure_allowed(&window, "board_take_guild_removals")?;
    Ok(state.take_guild_removals())
}

/// `settings_get` — full settings view for the board.
#[tauri::command]
pub fn settings_get(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<SettingsView, String> {
    ensure_allowed(&window, "settings_get")?;
    Ok(settings::settings_view(&app))
}

/// `settings_set` — validates the whole payload, then persists and applies it.
///
/// Shortcut registration and autostart are attempted before the configuration
/// is written so a refusal leaves everything untouched. If persistence itself
/// fails, both side effects are rolled back.
#[tauri::command]
pub fn settings_set(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<SettingsSetResponse, String> {
    ensure_allowed(&window, "settings_set")?;
    let state = app.state::<AppState>();
    let base = state.config_snapshot();
    let (displays, _primary) = windows::collect_displays(&app);
    let candidate = match settings::apply_settings_patch(&base, &payload, &displays) {
        Ok(candidate) => candidate,
        Err(error) => {
            return Ok(SettingsSetResponse::failure(
                error.field,
                error.message,
                settings::settings_view(&app),
            ));
        }
    };

    let shortcuts_changed = base.shortcuts != candidate.shortcuts;
    if shortcuts_changed {
        if let Err(error) =
            crate::shortcuts::check_new_shortcuts(&app, &base.shortcuts, &candidate.shortcuts)
                .and_then(|()| {
                    crate::shortcuts::replace_configured_shortcuts(
                        &app,
                        &base.shortcuts,
                        &candidate.shortcuts,
                    )
                })
        {
            return Ok(SettingsSetResponse::failure(
                error.field,
                error.message,
                settings::settings_view(&app),
            ));
        }
    }

    let autostart_changed = base.auto_start != candidate.auto_start;
    let previous_autostart = if autostart_changed {
        crate::device_settings::autostart_enabled(&app)
    } else {
        base.auto_start
    };
    if autostart_changed {
        if let Err(message) = crate::device_settings::set_autostart(&app, candidate.auto_start) {
            if shortcuts_changed {
                let _restored = crate::shortcuts::replace_configured_shortcuts(
                    &app,
                    &candidate.shortcuts,
                    &base.shortcuts,
                );
            }
            return Ok(SettingsSetResponse::failure(
                "autoStart",
                message,
                settings::settings_view(&app),
            ));
        }
    }

    if let Err(error) = state.update_config(|config| *config = candidate.clone()) {
        if autostart_changed {
            if let Err(rollback) = crate::device_settings::set_autostart(&app, previous_autostart) {
                tracing::warn!(%rollback, "restauration du démarrage automatique impossible");
            }
        }
        if shortcuts_changed {
            if let Err(rollback) = crate::shortcuts::replace_configured_shortcuts(
                &app,
                &candidate.shortcuts,
                &base.shortcuts,
            ) {
                tracing::warn!(
                    field = rollback.field,
                    message = rollback.message,
                    "restauration des raccourcis impossible"
                );
            }
        }
        return Ok(SettingsSetResponse::failure(
            "settings",
            error,
            settings::settings_view(&app),
        ));
    }

    let saved = state.config_snapshot();
    // Remote device control: report the guild settings the user just changed.
    for membership in &saved.memberships {
        let changed = base
            .membership(&membership.guild_id)
            .is_none_or(|previous| {
                previous.volume != membership.volume
                    || previous.media_muted != membership.media_muted
                    || previous.muted != membership.muted
            });
        if changed {
            ws::publish_device_state(&app, &membership.guild_id);
        }
    }
    if base.display_key != saved.display_key || base.display_index != saved.display_index {
        let _positioned = windows::position_overlay_without_persisting(&app);
    }
    // Idempotent: the engine takes the same settings again without effect.
    // The latest ones, not `saved`: the voice thread may have saved the
    // voice's loudness since, and reconfigured the engine with it.
    soundboard::reconfigure(&app);
    // The recorder starts, stops or restarts only when its own settings
    // changed (`recorder::engine_change`).
    crate::recorder::apply_settings(&app);
    if base.enabled != saved.enabled {
        tray::apply_general_mute_effect(&app, saved.enabled);
        if let Err(error) = events::emit_guilds_changed(&app) {
            tracing::debug!(%error, "échec d'émission de l'état des guildes après coupe locale");
        }
    }
    tray::refresh_tray(&app);
    if let Err(error) = events::emit_settings(&app, &state.view()) {
        tracing::debug!(%error, "échec d'émission overlay://settings après settings_set");
    }
    if let Err(error) = events::emit_device_settings(&app) {
        tracing::debug!(%error, "échec d'émission overlay://device-settings après settings_set");
    }
    Ok(SettingsSetResponse::success(settings::settings_view(&app)))
}

/// `mic_setup_status` — state of the soundboard microphone (helper status
/// and active microphones). Async: it runs `lc-mic-setup status` and lists
/// the capture endpoints off the main thread.
#[tauri::command]
pub async fn mic_setup_status(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<mic_setup::MicSetupView, String> {
    ensure_allowed(&window, "mic_setup_status")?;
    let helper = mic_setup::find_helper(app.path().resource_dir().ok().as_deref());
    tauri::async_runtime::spawn_blocking(move || mic_setup::read_view(helper.as_deref()))
        .await
        .map_err(|error| error.to_string())
}

/// `mic_setup_run` — installs, repairs, removes, disables or enables the
/// microphone APO through the elevated helper (one UAC prompt, owned by the
/// board). Async: the run waits for the prompt and the audio services.
#[tauri::command]
pub async fn mic_setup_run(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<mic_setup::MicRunResponse, String> {
    ensure_allowed(&window, "mic_setup_run")?;
    let helper = mic_setup::find_helper(app.path().resource_dir().ok().as_deref());
    let parent = board_hwnd(&window);
    let state = app.state::<soundboard::SoundboardState>();
    let board = app.clone();
    run_mic_setup(&state, move || {
        let progress = |phase: &'static str| {
            if let Err(error) = events::emit_mic_setup_progress(&board, phase) {
                tracing::debug!(%error, phase, "échec d'émission de l'avancement du micro");
            }
        };
        mic_setup::run(helper.as_deref(), &payload, parent, &progress)
    })
    .await
}

/// A run of the microphone helper: `run` (blocking) off the async runtime,
/// then, whatever came of it, the voice thread looks at the microphones
/// again: the component may have moved, even in a run that failed midway.
async fn run_mic_setup<T: Send + 'static>(
    state: &soundboard::SoundboardState,
    run: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let response = tauri::async_runtime::spawn_blocking(run)
        .await
        .map_err(|error| error.to_string());
    state.microphones_changed();
    response
}

/// `mic_test_sound` — plays a short chime into the microphone, through the
/// APO, for the applications that use it.
#[tauri::command]
pub fn mic_test_sound(window: WebviewWindow<Wry>) -> Result<mic_setup::MicTestResponse, String> {
    ensure_allowed(&window, "mic_test_sound")?;
    Ok(mic_setup::play_test_sound())
}

/// `soundboard_play` and `soundboard_preview` payload.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SoundboardItemRequest {
    item_id: Option<String>,
}

/// `soundboard_random` payload.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SoundboardRandomRequest {
    category_id: Option<String>,
}

/// A soundboard action for the board: `()` or the contract's error code.
fn run_soundboard(
    window: &WebviewWindow<Wry>,
    app: &AppHandle<Wry>,
    command: &str,
    action: SoundboardAction,
) -> Result<(), String> {
    ensure_allowed(window, command)?;
    soundboard::run_action(app, &action).map_err(|error| error.code().to_owned())
}

/// A non-empty identifier of a payload.
fn payload_id(raw: Option<String>) -> Option<String> {
    raw.map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}

/// `soundboard_play` `{ itemId }` — plays a sound of the active soundboard
/// on this device (`not_cached`, `unknown_item`, `no_engine`).
#[tauri::command]
pub fn soundboard_play(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<(), String> {
    let request = serde_json::from_value::<SoundboardItemRequest>(payload).unwrap_or_default();
    let item_id = payload_id(request.item_id).unwrap_or_default();
    run_soundboard(
        &window,
        &app,
        "soundboard_play",
        SoundboardAction::Play { item_id },
    )
}

/// `soundboard_preview` `{ itemId }` — the settings' test sound: a sound of
/// the active soundboard, found like `soundboard_play` (same errors), heard
/// in the headphones only (even when the sounds are not monitored), never
/// sent to the microphone nor to the recorder; a new preview replaces the
/// previous one, `soundboard_stop` stops it.
#[tauri::command]
pub fn soundboard_preview(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<(), String> {
    let request = serde_json::from_value::<SoundboardItemRequest>(payload).unwrap_or_default();
    let item_id = payload_id(request.item_id).unwrap_or_default();
    run_soundboard(
        &window,
        &app,
        "soundboard_preview",
        SoundboardAction::Preview { item_id },
    )
}

/// `soundboard_stop` — stops every sound, and the preview.
#[tauri::command]
pub fn soundboard_stop(window: WebviewWindow<Wry>, app: AppHandle<Wry>) -> Result<(), String> {
    run_soundboard(&window, &app, "soundboard_stop", SoundboardAction::Stop)
}

/// `soundboard_pause_toggle` — pauses or resumes the sounds.
#[tauri::command]
pub fn soundboard_pause_toggle(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<(), String> {
    run_soundboard(
        &window,
        &app,
        "soundboard_pause_toggle",
        SoundboardAction::PauseToggle,
    )
}

/// `soundboard_replay` — plays the last sound again from its start.
#[tauri::command]
pub fn soundboard_replay(window: WebviewWindow<Wry>, app: AppHandle<Wry>) -> Result<(), String> {
    run_soundboard(&window, &app, "soundboard_replay", SoundboardAction::Replay)
}

/// `soundboard_next` — the sound after the last one started.
#[tauri::command]
pub fn soundboard_next(window: WebviewWindow<Wry>, app: AppHandle<Wry>) -> Result<(), String> {
    run_soundboard(&window, &app, "soundboard_next", SoundboardAction::Next)
}

/// `soundboard_previous` — the sound before the last one started.
#[tauri::command]
pub fn soundboard_previous(window: WebviewWindow<Wry>, app: AppHandle<Wry>) -> Result<(), String> {
    run_soundboard(
        &window,
        &app,
        "soundboard_previous",
        SoundboardAction::Previous,
    )
}

/// `soundboard_random` `{ categoryId: string | null }` — a random sound of
/// the category, or of the whole soundboard.
#[tauri::command]
pub fn soundboard_random(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<(), String> {
    let request = serde_json::from_value::<SoundboardRandomRequest>(payload).unwrap_or_default();
    run_soundboard(
        &window,
        &app,
        "soundboard_random",
        SoundboardAction::Random {
            category_id: payload_id(request.category_id),
        },
    )
}

/// `soundboard_playback_get` — what the soundboard plays now.
#[tauri::command]
pub fn soundboard_playback_get(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<soundboard::engine::Playback, String> {
    ensure_allowed(&window, "soundboard_playback_get")?;
    Ok(app.state::<soundboard::SoundboardState>().playback())
}

/// `soundboard_cache_get` — whether each sound can be played now (ready,
/// still converted by the server, failed); nothing of it is on this device.
#[tauri::command]
pub fn soundboard_cache_get(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<soundboard::sounds::CacheView, String> {
    ensure_allowed(&window, "soundboard_cache_get")?;
    Ok(app.state::<soundboard::SoundboardState>().cache_view())
}

/// `soundboard_outputs_get` — the outputs the headphones can be, for the
/// settings. Async: listing them goes through COM.
#[tauri::command]
pub async fn soundboard_outputs_get(
    window: WebviewWindow<Wry>,
) -> Result<soundboard::OutputsView, String> {
    ensure_allowed(&window, "soundboard_outputs_get")?;
    tauri::async_runtime::spawn_blocking(soundboard::outputs)
        .await
        .map_err(|error| error.to_string())
}

/// `soundboard_meter_start` — starts the level meter of the settings (or
/// renews its 2 s lease) and holds the APO's microphone open while it runs;
/// an APO now missing or off closes the stream and is answered. Async: it
/// runs the helper, and the first start opens the microphone. The board
/// calls it when the settings page shows, never on a poll: each call runs
/// the helper (`soundboard_levels_get`, polled, renews the lease). With
/// the board hidden or minimised nothing opens: `{ voice: "off_screen" }`.
#[tauri::command]
pub async fn soundboard_meter_start(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<soundboard::meter::MeterStart, String> {
    ensure_allowed(&window, "soundboard_meter_start")?;
    let helper = mic_setup::find_helper(app.path().resource_dir().ok().as_deref());
    tauri::async_runtime::spawn_blocking(move || soundboard::meter_start(&app, helper))
        .await
        .map_err(|error| error.to_string())
}

/// `soundboard_meter_stop` — ends the meter and closes the microphone.
/// Async: it waits for the meter's thread (and a start in progress).
#[tauri::command]
pub async fn soundboard_meter_stop(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<(), String> {
    ensure_allowed(&window, "soundboard_meter_stop")?;
    tauri::async_runtime::spawn_blocking(move || soundboard::meter_stop(&app))
        .await
        .map_err(|error| error.to_string())
}

/// `soundboard_levels_get` — the voice and sound levels now, the voice's
/// learned loudness and the gain applied to the sounds (meter running or
/// not); renews the lease of a running meter, never starts one, and ends
/// it while the board is hidden or minimised.
#[tauri::command]
pub fn soundboard_levels_get(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<soundboard::meter::Levels, String> {
    ensure_allowed(&window, "soundboard_levels_get")?;
    Ok(soundboard::levels(&app))
}

/// `soundboard_check_accelerator` input of the soundboard tab.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckAcceleratorRequest {
    pub accelerator: String,
    pub item_id: Option<String>,
    pub category_id: Option<String>,
}

/// `soundboard_check_accelerator` — refuses a soundboard sound or category
/// shortcut that another shortcut already uses (the edited one left out),
/// before the tab saves it on the server.
#[tauri::command]
pub fn soundboard_check_accelerator(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: CheckAcceleratorRequest,
) -> Result<crate::shortcuts::plan::AcceleratorCheck, String> {
    ensure_allowed(&window, "soundboard_check_accelerator")?;
    crate::shortcuts::check_accelerator(
        &app,
        &payload.accelerator,
        payload.item_id.as_deref(),
        payload.category_id.as_deref(),
    )
}

/// `shortcut_conflicts_get` — the global shortcuts that lost their key
/// combination at the last apply (also pushed as
/// `overlay://shortcut-conflicts`).
#[tauri::command]
pub fn shortcut_conflicts_get(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<Vec<crate::shortcuts::plan::ConflictView>, String> {
    ensure_allowed(&window, "shortcut_conflicts_get")?;
    Ok(crate::shortcuts::conflicts(&app))
}

/// Raw handle of the board, to own the UAC prompt (0: none).
fn board_hwnd(window: &WebviewWindow<Wry>) -> isize {
    #[cfg(windows)]
    {
        window.hwnd().map_or(0, |hwnd| hwnd.0 as isize)
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        0
    }
}

/// `settings_identify_displays` — shows an index card on every monitor for 3 s.
///
/// Async on purpose: a synchronous command runs on the main thread inside the
/// WebView2 IPC callback, where building a webview window deadlocks on Windows
/// (the command never returned and the button stayed on « Identification… »).
#[tauri::command]
pub async fn settings_identify_displays(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<settings::SettingsIdentifyDisplaysResponse, String> {
    ensure_allowed(&window, "settings_identify_displays")?;
    Ok(settings::SettingsIdentifyDisplaysResponse {
        count: windows::identify_displays(&app),
    })
}

/// `settings_test_media` — local five-second test card, never sent to a server.
#[tauri::command]
pub fn settings_test_media(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<SettingsActionResponse, String> {
    ensure_allowed(&window, "settings_test_media")?;
    let state = app.state::<AppState>();
    if state.playback_job().is_some() || placement::is_active() {
        return Ok(SettingsActionResponse {
            ok: false,
            reason: Some("overlay_busy".to_string()),
        });
    }
    let payload = settings::test_media_payload(&state.config_snapshot());
    let generation = TEST_MEDIA_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    // The test card replaces the layout preview template, if any.
    layout_preview::cancel();
    windows::show_overlay_preview(&app);
    events::emit_to_overlay(&app, &events::OverlayEvent::play(payload))
        .map_err(|error| error.to_string())?;
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(TEST_MEDIA_DURATION);
        let timer_handle = handle.clone();
        if let Err(error) = handle.run_on_main_thread(move || {
            if TEST_MEDIA_GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            let state = timer_handle.state::<AppState>();
            if state.playback_job().is_some() || layout_preview::is_active() {
                return;
            }
            if !windows::overlay_should_show(&state.config_snapshot()) {
                windows::hide_overlay(&timer_handle);
            }
        }) {
            tracing::debug!(%error, "fermeture de l'aperçu local impossible");
        }
    });
    Ok(SettingsActionResponse {
        ok: true,
        reason: None,
    })
}

/// `settings_preview_layout` — shows a draft layout on the overlay, with a
/// template card when nothing plays, without saving it (see `layout_preview`).
///
/// Synchronous on purpose: it runs on the main thread, where the preview's
/// end is decided too.
#[tauri::command]
pub fn settings_preview_layout(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<(), String> {
    ensure_allowed(&window, "settings_preview_layout")?;
    let config = app.state::<AppState>().config_snapshot();
    let layout = settings::preview_layout(&config, &payload)
        .map_err(|error| format!("{} : {}", error.field, error.message))?;
    layout_preview::show(&app, layout);
    Ok(())
}

/// `settings_placement_start` — turns the overlay into a window the user moves
/// and resizes to set the display zone (see `placement`).
///
/// Asynchronous: it shows and focuses the overlay window, which must not run
/// inside the board's IPC callback on the main thread.
#[tauri::command]
pub async fn settings_placement_start(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Option<Value>,
) -> Result<SettingsActionResponse, String> {
    ensure_allowed(&window, "settings_placement_start")?;
    // `{ "guildId": "…" }` places that guild's own zone.
    let guild_id = payload
        .as_ref()
        .and_then(|payload| payload.get("guildId"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let (sender, receiver) = oneshot::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let _sent = sender.send(placement::start(&handle, guild_id));
    })
    .map_err(|error| error.to_string())?;
    let started = receiver.await.map_err(|error| error.to_string())?;
    Ok(match started {
        Ok(()) => SettingsActionResponse {
            ok: true,
            reason: None,
        },
        Err(error) => SettingsActionResponse {
            ok: false,
            reason: Some(error.reason().to_string()),
        },
    })
}

/// `settings_placement_cancel` — ends the placement from the board without
/// saving, when the overlay screen is out of reach.
#[tauri::command]
pub async fn settings_placement_cancel(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<(), String> {
    ensure_allowed(&window, "settings_placement_cancel")?;
    finish_placement_on_main_thread(app, None).await
}

/// `overlay_placement_finish` — the overlay saves the placed zone
/// (`{ "zone": {...} }`) or cancels (`{ "zone": null }`).
#[tauri::command]
pub async fn overlay_placement_finish(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<(), String> {
    ensure_allowed(&window, "overlay_placement_finish")?;
    let zone = placement::parse_finish(&payload)?;
    finish_placement_on_main_thread(app, zone).await
}

async fn finish_placement_on_main_thread(
    app: AppHandle<Wry>,
    zone: Option<LayoutZone>,
) -> Result<(), String> {
    let (sender, receiver) = oneshot::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let _sent = sender.send(placement::finish(&handle, zone));
    })
    .map_err(|error| error.to_string())?;
    receiver.await.map_err(|error| error.to_string())?
}

/// `overlay_get_config` — projection 8 champs consommée par le renderer.
#[tauri::command]
pub fn overlay_get_config(
    window: WebviewWindow<Wry>,
    state: State<'_, AppState>,
) -> Result<OverlayConfigView, String> {
    ensure_allowed(&window, "overlay_get_config")?;
    let view = config_view_for_window(window.label(), state.view());
    tracing::debug!(
        window = window.label(),
        has_server_url = view.server_url.is_some(),
        has_token = view.client_token.is_some(),
        has_guild = view.guild_id.is_some(),
        "overlay_get_config demandé par le renderer"
    );
    Ok(view)
}

/// `overlay_renderer_ready` — handshake : envoie `overlay://settings` puis
/// rejoue les événements bufferisés.
#[tauri::command]
pub fn overlay_renderer_ready(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    ensure_allowed(&window, "overlay_renderer_ready")?;
    state.mark_overlay_ready();
    // A reloaded page lost the placement editor: give the screen back.
    if let Err(error) = placement::finish(&app, None) {
        tracing::warn!(%error, "échec de fin du placement au rechargement de l'overlay");
    }
    tracing::info!("renderer overlay prêt : envoi des settings et rejeu du buffer");
    if let Err(error) = events::emit_settings(&app, &state.view()) {
        tracing::warn!(%error, "échec d'émission des settings initiaux");
    }
    events::flush_pending(&app);
    Ok(())
}

/// `overlay_report_error` — erreur remontée par le renderer : écrite dans le
/// journal de ce PC (dans la limite de débit de la page), puis relayée au serveur.
#[tauri::command]
pub fn overlay_report_error(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    log: State<'_, LogHandle>,
    payload: Value,
) -> Result<(), String> {
    ensure_allowed(&window, "overlay_report_error")?;
    let parsed =
        serde_json::from_value::<RendererErrorPayload>(payload.clone()).unwrap_or_default();
    let code = parsed
        .code
        .filter(|code| !code.trim().is_empty())
        .unwrap_or_else(|| "renderer_error".to_string());
    let message = parsed
        .message
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| payload.to_string());
    let state = app.state::<AppState>();
    let job_id = parsed
        .job_id
        .filter(|job_id| !job_id.trim().is_empty())
        .unwrap_or_default();
    // Not a `tracing::warn!`: a page in an error loop would fill the log file.
    log.page_report(
        window.label(),
        &PageReport::new(PageLevel::Error, Some(&code), Some(&job_id), &message),
        Instant::now(),
    );
    tracing::debug!(%code, "erreur signalée par le renderer");
    let message = ClientMessage::Error(lc_protocol::ClientErrorPayload {
        job_id: job_id.clone(),
        code,
        message,
    });
    match playback_target(&state, &job_id) {
        Some(guild_id) => {
            send_protocol_to(&app, &guild_id, message, "overlay_report_error");
        }
        None => tracing::debug!("erreur renderer non relayée : aucune guilde destinataire"),
    }
    Ok(())
}

/// `overlay_log` — a page writes one line to the log file of this PC. Nothing
/// is sent to the server; the shell bounds the length and the rate.
#[tauri::command]
pub fn overlay_log(
    window: WebviewWindow<Wry>,
    log: State<'_, LogHandle>,
    payload: Value,
) -> Result<(), String> {
    ensure_allowed(&window, "overlay_log")?;
    log.page_report(
        window.label(),
        &PageReport::from_payload(&payload),
        Instant::now(),
    );
    Ok(())
}

/// `overlay_report_playback_state` — position de lecture, limitée à 1 msg/s.
#[tauri::command]
pub fn overlay_report_playback_state(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<(), String> {
    ensure_allowed(&window, "overlay_report_playback_state")?;
    let parsed =
        serde_json::from_value::<RendererPlaybackStatePayload>(payload.clone()).unwrap_or_default();
    let state = app.state::<AppState>();
    let Some(playback_state) = parsed.state.as_deref().and_then(playback_state_from_label) else {
        tracing::debug!(payload = %payload, "état de lecture ignoré (état inconnu)");
        return Ok(());
    };
    let job_id = parsed
        .job_id
        .filter(|job_id| !job_id.trim().is_empty())
        .or_else(|| state.playback_job())
        .unwrap_or_default();
    if job_id.is_empty() {
        tracing::debug!("état de lecture ignoré : aucun job courant");
        return Ok(());
    }
    if !state.try_record_playback_state() {
        tracing::trace!("playback.state limité à 1 msg/s");
        return Ok(());
    }
    // The renderer still plays a media that left this screen: it missed the
    // stop. Name the media again, as a local stop so its end report ends
    // nothing for the other overlays. The server is told nothing: for it,
    // this device no longer plays that job.
    if state.released_job(&job_id).is_some() {
        tracing::warn!(job_id = %job_id, "le renderer joue encore un média retiré de l'écran : stop renvoyé");
        let stop = events::OverlayEvent::stop(local_stop_payload(&job_id));
        events::deliver_or_buffer(&app, state.overlay_ready(), stop);
        return Ok(());
    }
    let remaining_ms = parsed
        .remaining_ms
        .filter(|remaining| remaining.is_finite() && *remaining > 0.0)
        .map(|remaining| (remaining as u64).min(lc_protocol::MAX_PLAYBACK_REMAINING_MS));
    let message = ClientMessage::PlaybackState(PlaybackStatePayload {
        job_id: job_id.clone(),
        state: playback_state,
        remaining_ms,
    });
    match playback_target(&state, &job_id) {
        Some(guild_id) => {
            send_protocol_to(&app, &guild_id, message, "overlay_report_playback_state");
        }
        None => tracing::debug!("état de lecture non relayé : aucune guilde destinataire"),
    }
    Ok(())
}

/// `overlay_report_playback_stop` — fin de lecture envoyée comme `playback.ended`.
#[tauri::command]
pub fn overlay_report_playback_stop(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<(), String> {
    ensure_allowed(&window, "overlay_report_playback_stop")?;
    let parsed = serde_json::from_value::<RendererPlaybackStopPayload>(payload).unwrap_or_default();
    let local = is_local_stop_report(parsed.reason.as_deref());
    let state = app.state::<AppState>();
    let job_id = parsed.job_id.filter(|job_id| !job_id.trim().is_empty());
    if local && job_id.is_none() {
        // Without its job, the report cannot be matched to the screen: the
        // media now on screen must not be released for it.
        tracing::info!("fin de lecture ignorée : arrêt local sans job");
        return Ok(());
    }
    let showable = crate::windows::overlay_should_show(&state.config_snapshot());
    let decision = state.report_stop(job_id.as_deref(), showable);
    ws::publish_guilds_change(&app);
    let Some(ended_for) = decision.ended_for else {
        tracing::info!(
            job_id = ?job_id,
            "fin de lecture ignorée : plus rien à l'écran pour ce job"
        );
        return Ok(());
    };
    let Some(reason) =
        ended_reason_for_report(local, decision.display_cleared, parsed.reason.as_deref())
    else {
        tracing::info!(
            job_id = %ended_for.job_id,
            "fin de lecture ignorée : arrêt local déjà signalé"
        );
        return Ok(());
    };
    tracing::info!(
        job_id = %ended_for.job_id,
        guild_id = %ended_for.guild_id,
        reason = ?parsed.reason,
        "fin de lecture signalée par la page"
    );
    // La trame part vers la guilde qui possédait ce job, pas vers celle du
    // média qui a pris sa place entre-temps.
    send_protocol_to(
        &app,
        &ended_for.guild_id,
        ClientMessage::PlaybackEnded(PlaybackEndedPayload {
            job_id: ended_for.job_id.clone(),
            reason,
        }),
        "overlay_report_playback_stop",
    );
    if let Some(next) = decision.next {
        ws::show_queued_play(&app, next);
    }
    Ok(())
}

/// `pairing_consume` — appairage HTTP réel puis reconnexion WebSocket.
#[tauri::command]
pub async fn pairing_consume(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    state: State<'_, AppState>,
    payload: Value,
) -> Result<PairingConsumeResponse, String> {
    ensure_allowed(&window, "pairing_consume")?;
    let server_url = payload
        .get("serverUrl")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let code = payload
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let text = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map(ToString::to_string)
    };
    let device_name = text("deviceName");
    let display_name = text("displayName");
    let avatar = text("avatar");
    tracing::info!(server_url = %server_url, "demande d'appairage reçue");
    let outcome = pairing::consume(
        &state,
        PairingRequest {
            server_url,
            code,
            device_name,
            display_name,
            avatar,
        },
    )
    .await;
    if !outcome.ok {
        tracing::warn!(message = %outcome.message, "appairage refusé");
        return Ok(PairingConsumeResponse {
            ok: false,
            server_url: None,
            guild_id: None,
            guest_mode: None,
            message: outcome.message,
        });
    }
    crate::shortcuts::reapply_for_session(&app);
    crate::device_settings::publish_settings(&app);
    tray::refresh_tray(&app);
    if state.config_snapshot().enabled {
        windows::show_overlay(&app);
    }
    ws::request_reconnect(&app);
    if let Err(error) = events::emit_guilds_changed(&app) {
        tracing::debug!(%error, "échec d'émission de l'état des guildes après appairage");
    }
    Ok(PairingConsumeResponse {
        ok: true,
        server_url: outcome.server_url,
        guild_id: outcome.guild_id,
        guest_mode: Some(outcome.guest_mode),
        message: outcome.message,
    })
}

/// `media_board_get_bindings` — bindings actuellement enregistrés.
#[tauri::command]
pub fn media_board_get_bindings(
    window: WebviewWindow<Wry>,
    state: State<'_, AppState>,
) -> Result<MediaBoardBindingsResponse, String> {
    ensure_allowed(&window, "media_board_get_bindings")?;
    Ok(MediaBoardBindingsResponse {
        bindings: state.active_bindings(),
    })
}

/// `media_board_set_bindings` — applique puis persiste les bindings (strict).
#[tauri::command]
pub fn media_board_set_bindings(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<MediaBoardSetBindingsResponse, String> {
    ensure_allowed(&window, "media_board_set_bindings")?;
    let bindings = payload
        .get("bindings")
        .cloned()
        .map(serde_json::from_value::<MediaBindings>)
        .transpose()
        .map_err(|error| format!("bindings invalides : {error}"))?
        .unwrap_or_default();
    let result = crate::shortcuts::apply_media_bindings(&app, bindings);
    tray::refresh_tray(&app);
    Ok(MediaBoardSetBindingsResponse {
        ok: result.ok,
        bindings: result.applied_bindings,
        failed_accelerators: result.failed_accelerators,
    })
}

/// `media_board_trigger` — déclenchement manuel via `media.trigger`, puis
/// attente de l'`ack` du serveur (rang en file, `jobId`, refus).
#[tauri::command]
pub async fn media_board_trigger(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<MediaBoardTriggerResponse, String> {
    ensure_allowed(&window, "media_board_trigger")?;
    let parsed = serde_json::from_value::<MediaTriggerRequest>(payload).unwrap_or_default();
    let item_id = parsed
        .item_id
        .map(|item_id| item_id.trim().to_string())
        .filter(|item_id| !item_id.is_empty());
    let Some(item_id) = item_id else {
        return Ok(trigger_failure("invalid_item_id"));
    };
    let trigger = match parsed.trigger.as_deref() {
        Some("shortcut") => MediaTrigger::Shortcut,
        _ => MediaTrigger::Ui,
    };
    let (reply, receiver) = oneshot::channel();
    let guild_id = {
        let state = app.state::<AppState>();
        target_guild(&state, parsed.guild_id.as_deref())
    };
    let Some(guild_id) = guild_id else {
        return Ok(trigger_failure("socket_unavailable"));
    };
    let sent = ws::send_command_to(
        &app,
        &guild_id,
        NetCommand::SendWithAck {
            message: ClientMessage::MediaTrigger(MediaTriggerPayload {
                item_id,
                trigger,
                message: parsed.message,
            }),
            reply,
        },
    );
    if !sent {
        return Ok(trigger_failure(ws::undeliverable_reason_for(
            &app.state::<AppState>(),
            &guild_id,
        )));
    }
    match tokio::time::timeout(TRIGGER_ACK_TIMEOUT, receiver).await {
        Ok(Ok(ack)) => Ok(trigger_response_from_ack(ack)),
        Ok(Err(_)) => Ok(trigger_failure("socket_unavailable")),
        Err(_) => Ok(trigger_failure("ack_timeout")),
    }
}

/// Media named by a stop asked on this device, with the guild to ask.
///
/// A stop always names the media its user sees. The server then stops that
/// media only: an overlay still showing a finished media cannot stop the next
/// one, already playing for the others.
///
/// - The board names the media it shows as playing (`job_id`) in `guild_id`.
/// - Without a named media, the stop is for the media on `screen`: the stop
///   shortcut (no guild either), or a board that names none (then only when
///   the screen shows that guild).
///
/// `None`: nothing to ask the server.
fn stop_target(
    screen: Option<&OwnedJob>,
    guild_id: Option<&str>,
    job_id: Option<&str>,
) -> Option<OwnedJob> {
    let named = job_id.map(str::trim).filter(|job_id| !job_id.is_empty());
    if let (Some(guild_id), Some(job_id)) = (guild_id, named) {
        return Some(OwnedJob {
            guild_id: guild_id.to_string(),
            job_id: job_id.to_string(),
        });
    }
    screen
        .filter(|owner| guild_id.is_none_or(|guild_id| owner.guild_id == guild_id))
        .cloned()
}

/// `stop.request` of one media.
fn targeted_stop(job_id: &str) -> ClientMessage {
    ClientMessage::StopRequest(StopRequestPayload {
        job_id: Some(job_id.to_string()),
        source: Some(StopRequestSource::User),
    })
}

/// Stops, for its whole guild, the media on this device's screen
/// (`shortcuts.stop`). Returns `false` when nothing was asked to the server.
///
/// With a free screen nothing is asked: this device does not show what the
/// guild plays. A renderer still showing a media the shell released is caught
/// up by its own reports (see `overlay_report_playback_state`).
pub(crate) fn stop_active_media(app: &AppHandle<Wry>) -> bool {
    let state = app.state::<AppState>();
    let Some(target) = stop_target(state.screen_job().as_ref(), None, None) else {
        tracing::info!("arrêt demandé sans média à l'écran : rien à arrêter");
        return false;
    };
    send_protocol_to(
        app,
        &target.guild_id,
        targeted_stop(&target.job_id),
        "media_board_stop",
    )
}

/// `media_board_stop` — arrêt manuel via `stop.request`, for the media the
/// board names (`{ guildId, jobId }`).
#[tauri::command]
pub fn media_board_stop(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Option<Value>,
) -> Result<MediaBoardActionResponse, String> {
    ensure_allowed(&window, "media_board_stop")?;
    let parsed = payload
        .map(|payload| serde_json::from_value::<BoardStopRequest>(payload).unwrap_or_default())
        .unwrap_or_default();
    let state = app.state::<AppState>();
    let Some(guild_id) = target_guild(&state, parsed.guild_id.as_deref()) else {
        return Ok(action_failure("socket_unavailable"));
    };
    let Some(target) = stop_target(
        state.screen_job().as_ref(),
        Some(&guild_id),
        parsed.job_id.as_deref(),
    ) else {
        return Ok(action_failure("nothing_playing"));
    };
    let sent = send_protocol_to(
        &app,
        &target.guild_id,
        targeted_stop(&target.job_id),
        "media_board_stop",
    );
    tracing::info!(
        guild_id = %target.guild_id,
        job_id = %target.job_id,
        sent,
        "arrêt de lecture demandé depuis la board"
    );
    if !sent {
        return Ok(action_failure(ws::undeliverable_reason_for(
            &app.state::<AppState>(),
            &target.guild_id,
        )));
    }
    Ok(MediaBoardActionResponse {
        ok: true,
        reason: None,
    })
}

/// Stops the media on screen on this device only (board button and
/// `shortcuts.stopLocal`). Returns `false` when nothing is playing.
///
/// The owning guild is told with `playback.ended {reason: "local"}`: the
/// server releases the job only if no other overlay is connected, so the
/// other overlays keep playing. The screen is freed at once and the next
/// locally queued `play` (another guild) is shown.
pub(crate) fn stop_local_playback(app: &AppHandle<Wry>) -> bool {
    let state = app.state::<AppState>();
    let showable = crate::windows::overlay_should_show(&state.config_snapshot());
    let decision = state.report_stop(None, showable);
    ws::publish_guilds_change(app);
    let Some(ended_for) = decision.ended_for else {
        tracing::debug!("arrêt local ignoré : aucun média à l'écran");
        return false;
    };
    // The frame leaves before the screen is freed: it must reach the guild
    // owning the job, not the one of the next `play`.
    send_protocol_to(
        app,
        &ended_for.guild_id,
        ClientMessage::PlaybackEnded(PlaybackEndedPayload {
            job_id: ended_for.job_id.clone(),
            reason: PlaybackEndedReason::Local,
        }),
        "media_board_stop_local",
    );
    let stop = events::OverlayEvent::stop(local_stop_payload(&ended_for.job_id));
    events::deliver_or_buffer(app, state.overlay_ready(), stop);
    if let Some(next) = decision.next {
        ws::show_queued_play(app, next);
    }
    true
}

/// `overlay://stop` payload of a local stop. The renderer echoes `reason` in
/// its `overlay_report_playback_stop`, which the shell then ignores.
fn local_stop_payload(job_id: &str) -> Value {
    serde_json::json!({ "reason": LOCAL_STOP_REASON, "jobId": job_id })
}

/// `media_board_stop_local` — stops the media on this device only.
#[tauri::command]
pub fn media_board_stop_local(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<MediaBoardActionResponse, String> {
    ensure_allowed(&window, "media_board_stop_local")?;
    let stopped = stop_local_playback(&app);
    tracing::info!(stopped, "arrêt local demandé depuis la board");
    Ok(MediaBoardActionResponse {
        ok: stopped,
        reason: if stopped {
            None
        } else {
            Some("nothing_playing".to_string())
        },
    })
}

/// `media_board_pause` — pauses or resumes the guild playback for every
/// overlay of the guild (`pause.request`, acknowledged by the server).
#[tauri::command]
pub async fn media_board_pause(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Option<Value>,
) -> Result<MediaBoardActionResponse, String> {
    ensure_allowed(&window, "media_board_pause")?;
    let parsed = payload
        .map(|payload| serde_json::from_value::<GuildPauseRequest>(payload).unwrap_or_default())
        .unwrap_or_default();
    let guild_id = {
        let state = app.state::<AppState>();
        target_guild(&state, parsed.guild_id.as_deref())
    };
    let Some(guild_id) = guild_id else {
        return Ok(action_failure("no_active_guild"));
    };
    let (reply, receiver) = oneshot::channel();
    let sent = ws::send_command_to(
        &app,
        &guild_id,
        NetCommand::SendWithAck {
            message: ClientMessage::PauseRequest(PauseRequestPayload {
                paused: parsed.paused,
                remaining_ms: parsed.remaining_ms,
            }),
            reply,
        },
    );
    if !sent {
        return Ok(action_failure(ws::undeliverable_reason_for(
            &app.state::<AppState>(),
            &guild_id,
        )));
    }
    match tokio::time::timeout(TRIGGER_ACK_TIMEOUT, receiver).await {
        Ok(Ok(ack)) => Ok(MediaBoardActionResponse {
            ok: ack.ok,
            reason: ack.error.map(|error| error.code),
        }),
        Ok(Err(_)) => Ok(action_failure("socket_unavailable")),
        Err(_) => Ok(action_failure("ack_timeout")),
    }
}

/// `media_board_seek` — moves the guild playback for every overlay of the
/// guild (`seek.request`, acknowledged by the server). Exactly one of
/// `deltaSec` and `positionRatio` is required.
#[tauri::command]
pub async fn media_board_seek(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Option<Value>,
) -> Result<MediaBoardActionResponse, String> {
    ensure_allowed(&window, "media_board_seek")?;
    let parsed = payload
        .map(|payload| serde_json::from_value::<GuildSeekRequest>(payload).unwrap_or_default())
        .unwrap_or_default();
    let guild_id = {
        let state = app.state::<AppState>();
        target_guild(&state, parsed.guild_id.as_deref())
    };
    let Some(guild_id) = guild_id else {
        return Ok(action_failure("no_active_guild"));
    };
    let (reply, receiver) = oneshot::channel();
    let sent = ws::send_command_to(
        &app,
        &guild_id,
        NetCommand::SendWithAck {
            message: ClientMessage::SeekRequest(SeekRequestPayload {
                delta_sec: parsed.delta_sec,
                position_ratio: parsed.position_ratio,
            }),
            reply,
        },
    );
    if !sent {
        return Ok(action_failure(ws::undeliverable_reason_for(
            &app.state::<AppState>(),
            &guild_id,
        )));
    }
    match tokio::time::timeout(TRIGGER_ACK_TIMEOUT, receiver).await {
        Ok(Ok(ack)) => Ok(MediaBoardActionResponse {
            ok: ack.ok,
            reason: ack.error.map(|error| error.code),
        }),
        Ok(Err(_)) => Ok(action_failure("socket_unavailable")),
        Err(_) => Ok(action_failure("ack_timeout")),
    }
}

/// `overlay_request_guild_pause` — the renderer forwards a pause/resume
/// requested by the OS media keys (or by the overlay itself) to the guild.
#[tauri::command]
pub fn overlay_request_guild_pause(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Option<Value>,
) -> Result<(), String> {
    ensure_allowed(&window, "overlay_request_guild_pause")?;
    let parsed = payload
        .map(|payload| serde_json::from_value::<GuildPauseRequest>(payload).unwrap_or_default())
        .unwrap_or_default();
    let guild_id = {
        let state = app.state::<AppState>();
        target_guild(&state, parsed.guild_id.as_deref())
    }
    .ok_or_else(|| "no_active_guild".to_string())?;
    let sent = send_protocol_to(
        &app,
        &guild_id,
        ClientMessage::PauseRequest(PauseRequestPayload {
            paused: parsed.paused,
            remaining_ms: parsed.remaining_ms,
        }),
        "overlay_request_guild_pause",
    );
    if sent {
        Ok(())
    } else {
        Err(ws::undeliverable_reason_for(&app.state::<AppState>(), &guild_id).to_string())
    }
}

/// `guilds_list` — guildes rejointes et état de connexion (sans jeton).
#[tauri::command]
pub fn guilds_list(
    window: WebviewWindow<Wry>,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    ensure_allowed(&window, "guilds_list")?;
    Ok(state.guilds_payload())
}

/// `guild_select` — change la guilde active (board, raccourcis, tray).
#[tauri::command]
pub fn guild_select(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    state: State<'_, AppState>,
    payload: Value,
) -> Result<GuildActionResponse, String> {
    ensure_allowed(&window, "guild_select")?;
    let parsed = serde_json::from_value::<GuildRequest>(payload).unwrap_or_default();
    let Some(guild_id) = parsed.guild_id.filter(|id| !id.trim().is_empty()) else {
        return Ok(guild_action(&state, Some("invalid_guild_id")));
    };
    let mut known = false;
    state.update_config(|config| known = config.activate(&guild_id))?;
    if !known {
        return Ok(guild_action(&state, Some("unknown_guild")));
    }
    publish_guilds(&app);
    Ok(guild_action(&state, None))
}

/// Applies a guild mute then broadcasts the change.
///
/// Shared by the tray checkbox and the `guild_set_muted` command. Returns
/// `false` when the guild is unknown.
pub fn set_guild_muted(app: &AppHandle<Wry>, guild_id: &str, muted: bool) -> Result<bool, String> {
    let guild_id = guild_id.trim();
    if guild_id.is_empty() {
        return Ok(false);
    }
    let state = app.state::<AppState>();
    let mut known = false;
    state.update_config(|config| {
        known = config.update_membership(guild_id, |membership| membership.muted = muted);
    })?;
    if !known {
        return Ok(false);
    }
    // Report the new `paused` value before a local cut closes the session; an
    // uncut reports itself again after the next `welcome`.
    ws::publish_device_state(app, guild_id);
    ws::ensure_supervisor(app, guild_id);
    ws::send_command_to(app, guild_id, NetCommand::Reconnect);
    publish_guilds(app);
    Ok(true)
}

/// `guild_set_muted` — coupe ou rétablit une guilde. Une guilde coupée est
/// déconnectée : plus aucun de ses médias ne s'affiche.
#[tauri::command]
pub fn guild_set_muted(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    state: State<'_, AppState>,
    payload: Value,
) -> Result<GuildActionResponse, String> {
    ensure_allowed(&window, "guild_set_muted")?;
    let parsed = serde_json::from_value::<GuildRequest>(payload).unwrap_or_default();
    let (Some(guild_id), Some(muted)) = (
        target_guild(&state, parsed.guild_id.as_deref()),
        parsed.muted,
    ) else {
        return Ok(guild_action(&state, Some("invalid_payload")));
    };
    if !set_guild_muted(&app, &guild_id, muted)? {
        return Ok(guild_action(&state, Some("unknown_guild")));
    }
    Ok(guild_action(&state, None))
}

/// `guild_leave` — quitte une guilde : départ côté serveur puis retrait local.
///
/// Si le serveur refuse (`last_admin` : dernier admin de la guilde), l'adhésion
/// est conservée. Si le serveur est injoignable ou ne connaît plus le jeton,
/// l'adhésion est retirée localement malgré tout.
#[tauri::command]
pub async fn guild_leave(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    state: State<'_, AppState>,
    payload: Value,
) -> Result<GuildActionResponse, String> {
    ensure_allowed(&window, "guild_leave")?;
    let parsed = serde_json::from_value::<GuildRequest>(payload).unwrap_or_default();
    let Some(guild_id) = parsed.guild_id.filter(|id| !id.trim().is_empty()) else {
        return Ok(guild_action(&state, Some("invalid_guild_id")));
    };
    let Some(membership) = state.config_snapshot().membership(&guild_id).cloned() else {
        return Ok(guild_action(&state, Some("unknown_guild")));
    };
    match api::request(&membership, "POST", "/overlay/leave", None).await {
        Ok(response) if response.status == 409 => {
            let reason = response
                .body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("conflict")
                .to_string();
            return Ok(guild_action(&state, Some(&reason)));
        }
        Ok(response) => {
            tracing::info!(guild_id = %guild_id, status = response.status, "départ de la guilde");
        }
        Err(error) => {
            tracing::warn!(guild_id = %guild_id, %error, "départ non confirmé par le serveur");
        }
    }
    state.update_config(|config| {
        config.leave(&guild_id);
    })?;
    // Réveille le superviseur : il constate le retrait et s'arrête.
    ws::send_command_to(&app, &guild_id, NetCommand::Reconnect);
    publish_guilds(&app);
    if !state.config_snapshot().has_pairing_config() {
        windows::hide_overlay(&app);
    }
    Ok(guild_action(&state, None))
}

/// `guild_api` — appel REST authentifié `/overlay/...` pour une guilde. Le
/// jeton reste dans le shell.
#[tauri::command]
pub async fn guild_api(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    state: State<'_, AppState>,
    payload: Value,
) -> Result<api::ApiResponse, String> {
    ensure_allowed(&window, "guild_api")?;
    let parsed = serde_json::from_value::<GuildRequest>(payload).unwrap_or_default();
    let guild_id = target_guild(&state, parsed.guild_id.as_deref())
        .ok_or_else(|| "aucune guilde".to_string())?;
    let membership = state
        .config_snapshot()
        .membership(&guild_id)
        .cloned()
        .ok_or_else(|| "guilde inconnue".to_string())?;
    let response = api::request(
        &membership,
        parsed.method.as_deref().unwrap_or("GET"),
        parsed.path.as_deref().unwrap_or_default(),
        parsed.body,
    )
    .await?;
    reconnect_on_unauthorized(&app, &guild_id, &response);
    Ok(response)
}

/// Path of the server route copying board items from another guild.
const BOARD_IMPORT_PATH: &str = "/overlay/media-board/import";
/// Header carrying the source guild's overlay token on [`BOARD_IMPORT_PATH`].
const SOURCE_TOKEN_HEADER: &str = "X-LiveChat-Source-Token";

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct BoardImportRequest {
    source_guild_id: Option<String>,
    target_guild_id: Option<String>,
    item_ids: Vec<String>,
}

/// `true` when both memberships talk to the same server (the media files are
/// shared only there).
fn same_server(a: &Membership, b: &Membership) -> bool {
    fn key(url: &str) -> String {
        url.trim().trim_end_matches('/').to_ascii_lowercase()
    }
    key(&a.server_url) == key(&b.server_url)
}

/// `board_import` — copies board items of `sourceGuildId` to the board of
/// `targetGuildId`. Both tokens stay in the shell: the target's is the bearer,
/// the source's goes in `X-LiveChat-Source-Token`.
#[tauri::command]
pub async fn board_import(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    state: State<'_, AppState>,
    payload: Value,
) -> Result<api::ApiResponse, String> {
    ensure_allowed(&window, "board_import")?;
    let parsed = serde_json::from_value::<BoardImportRequest>(payload).unwrap_or_default();
    let config = state.config_snapshot();
    let find = |id: Option<&str>| {
        id.and_then(|id| config.membership(id))
            .cloned()
            .ok_or_else(|| "guilde inconnue".to_string())
    };
    let source = find(parsed.source_guild_id.as_deref())?;
    let target = find(parsed.target_guild_id.as_deref())?;
    if source.guild_id == target.guild_id {
        return Err("même guilde".to_string());
    }
    if !same_server(&source, &target) {
        return Err("serveurs différents".to_string());
    }
    let response = api::request_with_headers(
        &target,
        "POST",
        BOARD_IMPORT_PATH,
        Some(serde_json::json!({ "itemIds": parsed.item_ids })),
        &[(SOURCE_TOKEN_HEADER, source.client_token.as_str())],
    )
    .await?;
    reconnect_on_unauthorized(
        &app,
        import_unauthorized_guild(&source, &target, &response),
        &response,
    );
    Ok(response)
}

/// Guild whose token a `401` of [`board_import`] puts in doubt: the source's
/// when the server names its header, the target's (the bearer) otherwise.
fn import_unauthorized_guild<'a>(
    source: &'a Membership,
    target: &'a Membership,
    response: &api::ApiResponse,
) -> &'a str {
    if response.body.get("error").and_then(Value::as_str) == Some("invalid_source_token") {
        &source.guild_id
    } else {
        &target.guild_id
    }
}

/// Builds the description that opens an upload from its parsed request.
///
/// Kept outside the command so a test can prove every field of the request
/// reaches [`upload::upload_description`].
fn upload_start_description(
    parsed: &MediaUploadStartRequest,
    filename: &str,
    display_duration_sec: Option<i64>,
) -> Result<Value, String> {
    upload::upload_description(&upload::UploadFile {
        filename,
        size: parsed.size.unwrap_or_default(),
        title: parsed.title.as_deref(),
        message: parsed.message.as_deref(),
        content_type: parsed.content_type.as_deref(),
        replace_item_id: parsed.replace_item_id.as_deref(),
        play_once: parsed.play_once,
        display_duration_sec: if parsed.play_once {
            display_duration_sec
        } else {
            None
        },
        sha256: parsed.sha256.as_deref(),
        force_refresh: parsed.force_refresh,
        purpose: parsed.purpose.as_deref(),
    })
}

/// `media_upload_start` — begins a file upload to the board, sent in parts.
#[tauri::command]
pub fn media_upload_start(
    window: WebviewWindow<Wry>,
    state: State<'_, AppState>,
    uploads: State<'_, UploadRegistry>,
    payload: Value,
) -> Result<upload::MediaUploadStartResponse, String> {
    ensure_allowed(&window, "media_upload_start")?;
    let parsed = serde_json::from_value::<MediaUploadStartRequest>(payload).unwrap_or_default();
    // The display time only belongs to a play once; its media kind is decided
    // by the server's ingestion, so only the bounds are checked here.
    let display_duration_sec = match parsed.display_duration_sec.as_ref() {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(seconds) if lc_domain::entities::is_valid_display_duration(seconds) => {
                Some(seconds)
            }
            _ => return Err("durée d'affichage invalide".to_string()),
        },
    };
    if !parsed.play_once && display_duration_sec.is_some() {
        return Err("durée d'affichage réservée au « Jouer une fois »".to_string());
    }
    let guild_id = target_guild(&state, parsed.guild_id.as_deref())
        .ok_or_else(|| "guilde inconnue".to_string())?;
    let membership = state
        .config_snapshot()
        .membership(&guild_id)
        .cloned()
        .ok_or_else(|| "guilde inconnue".to_string())?;
    let filename = upload::validate_filename(parsed.filename.as_deref())?;
    let description = upload_start_description(&parsed, &filename, display_duration_sec)?;
    let insecure = crate::net::tls::insecure_tls_enabled();
    let target = upload::UploadTarget {
        client: upload::build_client(insecure)?,
        server_url: membership.server_url,
        allow_insecure: insecure,
        token: membership.client_token,
        part_sizes: upload::PartSizes::DEFAULT,
    };
    let (sender, receiver) = mpsc::channel::<upload::UploadChunk>(4);
    let task = tauri::async_runtime::spawn(upload::run_upload(target, description, receiver));
    let upload_id = Uuid::new_v4().to_string();
    uploads.insert(
        upload_id.clone(),
        UploadEntry {
            guild_id,
            sender,
            task,
        },
    )?;
    Ok(upload::MediaUploadStartResponse::new(upload_id))
}

/// `media_upload_chunk` — appends raw bytes to an in-flight upload.
#[tauri::command]
pub async fn media_upload_chunk(
    window: WebviewWindow<Wry>,
    uploads: State<'_, UploadRegistry>,
    request: tauri::ipc::Request<'_>,
) -> Result<(), String> {
    ensure_allowed(&window, "media_upload_chunk")?;
    let upload_id = request
        .headers()
        .get("x-upload-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|upload_id| !upload_id.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| "envoi inconnu".to_string())?;
    let bytes = match request.body() {
        tauri::ipc::InvokeBody::Raw(bytes) => bytes.clone(),
        tauri::ipc::InvokeBody::Json(_) => return Err("corps binaire attendu".to_string()),
    };
    if bytes.is_empty() {
        return Err("morceau vide".to_string());
    }
    if bytes.len() > upload::MAX_CHUNK_BYTES {
        return Err("morceau trop volumineux".to_string());
    }
    // The registry lock is released before awaiting the send.
    let sender = uploads.sender(&upload_id)?;
    sender
        .send(bytes)
        .await
        .map_err(|_| "upload_closed".to_string())
}

/// `media_upload_finish` — ends the body and returns the server response
/// (same shape as `guild_api`).
#[tauri::command]
pub async fn media_upload_finish(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    uploads: State<'_, UploadRegistry>,
    payload: Value,
) -> Result<api::ApiResponse, String> {
    ensure_allowed(&window, "media_upload_finish")?;
    let upload_id = upload_id_from_payload(&payload).ok_or_else(|| "envoi inconnu".to_string())?;
    let UploadEntry {
        guild_id,
        sender,
        task,
    } = uploads
        .take(&upload_id)
        .ok_or_else(|| "envoi inconnu".to_string())?;
    // Closing the sender ends the file: the last part, then the completion.
    drop(sender);
    match task.await {
        Ok(Ok(response)) => {
            reconnect_on_unauthorized(&app, &guild_id, &response);
            Ok(response)
        }
        Ok(Err(message)) => Err(message),
        Err(error) => Err(format!("envoi du fichier interrompu : {error}")),
    }
}

/// `media_artwork_upload` — sends the picture of a board item. The raw bytes
/// are the body; `x-guild-id`, `x-item-id`, `x-filename` and
/// `x-content-type` describe them.
#[tauri::command]
pub async fn media_artwork_upload(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    state: State<'_, AppState>,
    request: tauri::ipc::Request<'_>,
) -> Result<api::ApiResponse, String> {
    ensure_allowed(&window, "media_artwork_upload")?;
    let header = |name: &str| {
        request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    };
    let guild_id = target_guild(&state, header("x-guild-id").as_deref())
        .ok_or_else(|| "guilde inconnue".to_string())?;
    let item_id = header("x-item-id").ok_or_else(|| "média inconnu".to_string())?;
    let filename = upload::validate_filename(header("x-filename").as_deref())?;
    let content_type = upload::normalize_content_type(header("x-content-type").as_deref())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let bytes = match request.body() {
        tauri::ipc::InvokeBody::Raw(bytes) => bytes.clone(),
        tauri::ipc::InvokeBody::Json(_) => return Err("corps binaire attendu".to_string()),
    };
    if bytes.is_empty() {
        return Err("image vide".to_string());
    }
    if bytes.len() > upload::MAX_ARTWORK_BYTES {
        return Err("image trop volumineuse (10 Mo au plus)".to_string());
    }
    let membership = state
        .config_snapshot()
        .membership(&guild_id)
        .cloned()
        .ok_or_else(|| "guilde inconnue".to_string())?;
    let response =
        upload::put_artwork(&membership, &item_id, &filename, &content_type, bytes).await?;
    reconnect_on_unauthorized(&app, &guild_id, &response);
    Ok(response)
}

/// Réponse de `media_artwork_link` : l'image téléchargée par le shell, prête à
/// être prévisualisée puis envoyée par `media_artwork_upload`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtworkLinkResponse {
    pub content_type: String,
    pub data_base64: String,
}

/// `media_artwork_link` — downloads the picture of a link for the board.
///
/// The webview cannot fetch a site that sends no CORS header: the shell does it
/// here and returns the bytes, base64-encoded, so the board previews them and
/// uploads them like a local file.
#[tauri::command]
pub async fn media_artwork_link(
    window: WebviewWindow<Wry>,
    payload: Value,
) -> Result<ArtworkLinkResponse, String> {
    ensure_allowed(&window, "media_artwork_link")?;
    let link = payload
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|link| !link.is_empty())
        .ok_or_else(|| artwork::LinkError::Invalid.code())?;
    let picture = artwork::download(link)
        .await
        .map_err(|error| error.code())?;
    Ok(ArtworkLinkResponse {
        content_type: picture.content_type,
        data_base64: base64::engine::general_purpose::STANDARD.encode(picture.bytes),
    })
}

/// Réponse de `media_download` : fichier choisi puis écrit, ou annulation.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaDownloadResponse {
    pub canceled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl MediaDownloadResponse {
    /// L'utilisateur a fermé la boîte de dialogue : rien n'a été écrit.
    fn canceled() -> Self {
        Self {
            canceled: true,
            file_name: None,
            path: None,
        }
    }
}

/// `media_download` — asks where to save a board media, then writes it there.
///
/// The board only has a signed media URL and the webview cannot write files:
/// the shell opens a native "save as" dialog (suggesting the media title) and
/// streams the media into the chosen file. Cancelling writes nothing.
#[tauri::command]
pub async fn media_download(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
    payload: Value,
) -> Result<MediaDownloadResponse, String> {
    ensure_allowed(&window, "media_download")?;
    let url = payload
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| fetch::LinkError::Invalid.code())?
        .to_string();
    let label = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let suggested = media_download::suggested_name(&url, label);
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Enregistrer le média")
        .set_file_name(suggested)
        .save_file(move |path| {
            drop(sender.send(path));
        });
    let Some(target) = receiver.await.map_err(|_| "io".to_string())? else {
        return Ok(MediaDownloadResponse::canceled());
    };
    let target = target.into_path().map_err(|_| "io".to_string())?;
    let saved = media_download::save(&url, &target)
        .await
        .map_err(|error| error.code())?;
    Ok(MediaDownloadResponse {
        canceled: false,
        file_name: Some(saved.file_name),
        path: Some(saved.path.to_string_lossy().into_owned()),
    })
}

/// `media_upload_cancel` — aborts an in-flight upload (`true` if it existed).
#[tauri::command]
pub fn media_upload_cancel(
    window: WebviewWindow<Wry>,
    uploads: State<'_, UploadRegistry>,
    payload: Value,
) -> Result<bool, String> {
    ensure_allowed(&window, "media_upload_cancel")?;
    let Some(upload_id) = upload_id_from_payload(&payload) else {
        return Ok(false);
    };
    Ok(uploads.cancel(&upload_id))
}

/// `overlay_check_updates` — checks now and downloads a newer version.
#[tauri::command]
pub async fn overlay_check_updates(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<UpdateStatus, String> {
    ensure_allowed(&window, "overlay_check_updates")?;
    Ok(updater::check_and_download(&app).await)
}

/// `overlay_install_update` — installs the downloaded update and relaunches
/// LiveChat (does not return on Windows when it succeeds).
#[tauri::command]
pub async fn overlay_install_update(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<(), String> {
    ensure_allowed(&window, "overlay_install_update")?;
    updater::install(&app)
}

#[cfg(test)]
mod tests {
    use super::{
        command_allowed, ended_reason_for_report, import_unauthorized_guild, is_local_stop_report,
        local_stop_payload, same_server, stop_target, targeted_stop, upload_start_description,
        BoardStopRequest,
    };
    use crate::config::Membership;
    use crate::net::api::ApiResponse;
    use crate::screen::OwnedJob;
    use lc_protocol::{ClientMessage, PlaybackEndedReason, StopRequestSource};

    #[test]
    fn an_upload_start_keeps_the_montage_purpose() {
        let parsed: super::MediaUploadStartRequest = serde_json::from_value(
            serde_json::json!({"filename": "clip.mp4", "size": 10, "purpose": "montage"}),
        )
        .expect("request");
        assert_eq!(parsed.purpose.as_deref(), Some("montage"));
    }

    /// `mic_setup_run`: the voice thread looks at the microphones again
    /// once each run of the helper is over, one that failed or panicked
    /// included (the component may have moved midway).
    #[test]
    #[allow(clippy::panic)]
    fn each_run_of_the_mic_helper_counts_a_change_once_it_is_over() {
        let dir = tempfile::tempdir().expect("dir");
        let state = std::sync::Arc::new(crate::soundboard::SoundboardState::with_leftover_cache(
            dir.path().to_path_buf(),
        ));
        let during = std::sync::Arc::clone(&state);
        let run = move || during.microphone_changes();
        let done = tauri::async_runtime::block_on(super::run_mic_setup(&state, run));
        assert_eq!(done, Ok(0), "not counted before the run is over");
        assert_eq!(state.microphone_changes(), 1);
        let crashed = || -> u64 { panic!("the helper crashed (test)") };
        let failed = tauri::async_runtime::block_on(super::run_mic_setup(&state, crashed));
        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(state.microphone_changes(), 2);
    }

    #[test]
    fn an_upload_start_description_carries_the_montage_purpose() {
        let request = |purpose: Option<&str>| super::MediaUploadStartRequest {
            filename: Some("clip.mp4".to_string()),
            size: Some(10),
            purpose: purpose.map(str::to_string),
            ..super::MediaUploadStartRequest::default()
        };

        let montage = request(Some("montage"));
        let description =
            upload_start_description(&montage, "clip.mp4", None).expect("montage description");
        assert_eq!(description["purpose"].as_str(), Some("montage"));

        let board = request(None);
        let description =
            upload_start_description(&board, "clip.mp4", None).expect("board description");
        assert!(
            description.get("purpose").is_none(),
            "a board upload has no purpose key"
        );
    }

    /// The `media_upload_start` payload `uploads.js` builds for a board file.
    fn upload_start_payload(
        sha256: serde_json::Value,
        force_refresh: bool,
    ) -> super::MediaUploadStartRequest {
        serde_json::from_value(serde_json::json!({
            "guildId": "111",
            "filename": "clip.mp4",
            "title": "Clip",
            "message": null,
            "contentType": "video/mp4",
            "size": 10,
            "replaceItemId": null,
            "playOnce": false,
            "displayDurationSec": null,
            "sha256": sha256,
            "forceRefresh": force_refresh,
            "purpose": null,
        }))
        .expect("request")
    }

    #[test]
    fn an_upload_start_description_carries_the_digest_and_the_forced_refresh() {
        let digest = "0f".repeat(32);
        let parsed = upload_start_payload(serde_json::json!(digest), true);
        assert_eq!(
            upload_start_description(&parsed, "clip.mp4", None).expect("description"),
            serde_json::json!({
                "filename": "clip.mp4",
                "size": 10,
                "title": "Clip",
                "contentType": "video/mp4",
                "sha256": digest,
                "forceRefresh": true,
            })
        );
    }

    #[test]
    fn an_upload_start_without_a_digest_keeps_its_body() {
        // The digest could not be computed and the box is not ticked.
        let parsed = upload_start_payload(serde_json::Value::Null, false);
        assert_eq!(
            upload_start_description(&parsed, "clip.mp4", None).expect("description"),
            serde_json::json!({
                "filename": "clip.mp4",
                "size": 10,
                "title": "Clip",
                "contentType": "video/mp4",
            })
        );
    }

    fn on(server_url: &str) -> Membership {
        Membership {
            server_url: server_url.to_string(),
            ..Membership::default()
        }
    }

    #[test]
    fn same_server_ignores_case_and_trailing_slash() {
        assert!(same_server(
            &on("https://LC.example.test/"),
            &on(" https://lc.example.test")
        ));
    }

    #[test]
    fn same_server_refuses_another_host() {
        assert!(!same_server(&on("https://a.test"), &on("https://b.test")));
    }

    #[test]
    fn a_rejected_source_token_puts_the_source_guild_in_doubt() {
        let source = Membership {
            guild_id: "a".to_string(),
            ..Membership::default()
        };
        let target = Membership {
            guild_id: "b".to_string(),
            ..Membership::default()
        };
        let response = |error: &str| ApiResponse {
            ok: false,
            status: 401,
            body: serde_json::json!({ "error": error }),
        };
        assert_eq!(
            import_unauthorized_guild(&source, &target, &response("invalid_source_token")),
            "a"
        );
        assert_eq!(
            import_unauthorized_guild(&source, &target, &response("unauthorized")),
            "b"
        );
    }

    #[test]
    fn board_import_is_a_board_command_only() {
        assert!(command_allowed("board", "board_import"));
        assert!(!command_allowed("overlay", "board_import"));
    }

    #[test]
    fn local_stop_is_a_board_command_only() {
        assert!(command_allowed("board", "media_board_stop_local"));
        assert!(!command_allowed("overlay", "media_board_stop_local"));
    }

    #[test]
    fn shared_pause_is_split_between_the_board_and_the_renderer() {
        assert!(command_allowed("board", "media_board_pause"));
        assert!(!command_allowed("overlay", "media_board_pause"));
        assert!(command_allowed("overlay", "overlay_request_guild_pause"));
        assert!(!command_allowed("board", "overlay_request_guild_pause"));
    }

    #[test]
    fn shared_seek_is_a_board_command_only() {
        assert!(command_allowed("board", "media_board_seek"));
        assert!(!command_allowed("overlay", "media_board_seek"));
    }

    #[test]
    fn local_stop_payload_names_the_job_and_the_reason() {
        let payload = local_stop_payload("job-1");
        assert_eq!(payload["reason"], "local");
        assert_eq!(payload["jobId"], "job-1");
    }

    fn owned(guild_id: &str, job_id: &str) -> OwnedJob {
        OwnedJob {
            guild_id: guild_id.to_string(),
            job_id: job_id.to_string(),
        }
    }

    #[test]
    fn the_stop_shortcut_names_the_media_on_screen() {
        // Whatever guild the board has open: the user stops what they see.
        let screen = owned("222", "job-b");
        assert_eq!(stop_target(Some(&screen), None, None), Some(screen));
    }

    #[test]
    fn the_stop_shortcut_asks_nothing_for_a_free_screen() {
        // Asking the guild to stop « whatever plays » would stop, for everyone,
        // a media this device does not show.
        assert_eq!(stop_target(None, None, None), None);
    }

    #[test]
    fn the_board_stop_names_the_media_the_board_shows() {
        let screen = owned("111", "job-a");
        for shown in [None, Some(&screen)] {
            assert_eq!(
                stop_target(shown, Some("111"), Some("job-b")),
                Some(owned("111", "job-b"))
            );
        }
        // The board may show another guild than the one on screen.
        assert_eq!(
            stop_target(Some(&screen), Some("222"), Some(" job-c ")),
            Some(owned("222", "job-c"))
        );
    }

    #[test]
    fn a_board_stop_naming_no_media_stops_the_screen_of_its_guild_only() {
        let screen = owned("111", "job-a");
        for job_id in [None, Some(""), Some("  ")] {
            assert_eq!(
                stop_target(Some(&screen), Some("111"), job_id),
                Some(screen.clone())
            );
            assert_eq!(stop_target(Some(&screen), Some("222"), job_id), None);
            assert_eq!(stop_target(None, Some("111"), job_id), None);
        }
    }

    #[test]
    fn a_stop_request_names_its_media() {
        let ClientMessage::StopRequest(request) = targeted_stop("job-a") else {
            panic!("stop.request attendu");
        };
        assert_eq!(request.job_id.as_deref(), Some("job-a"));
        assert_eq!(request.source, Some(StopRequestSource::User));
    }

    #[test]
    fn the_board_stop_payload_reads_the_guild_and_the_media() {
        let parsed: BoardStopRequest =
            serde_json::from_value(serde_json::json!({ "guildId": "111", "jobId": "job-a" }))
                .expect("payload");
        assert_eq!(parsed.guild_id.as_deref(), Some("111"));
        assert_eq!(parsed.job_id.as_deref(), Some("job-a"));
        let empty: BoardStopRequest =
            serde_json::from_value(serde_json::json!({})).expect("payload vide");
        assert!(empty.guild_id.is_none() && empty.job_id.is_none());
    }

    #[test]
    fn an_end_report_tells_the_server_how_the_media_ended() {
        for screen_freed in [false, true] {
            assert_eq!(
                ended_reason_for_report(false, screen_freed, None),
                Some(PlaybackEndedReason::Completed)
            );
            assert_eq!(
                ended_reason_for_report(false, screen_freed, Some("manual")),
                Some(PlaybackEndedReason::Manual)
            );
        }
    }

    #[test]
    fn the_end_report_of_a_local_stop_tells_the_server_nothing() {
        // The shell that asked the stop already told the server and freed the
        // screen: a second frame would end the job for every overlay.
        assert_eq!(ended_reason_for_report(true, false, Some("local")), None);
    }

    #[test]
    fn a_local_stop_that_removed_the_media_on_screen_is_told_as_local() {
        // The named media came back on screen before the renderer obeyed: the
        // screen was freed by the report, never as a completed playback.
        assert_eq!(
            ended_reason_for_report(true, true, Some("local")),
            Some(PlaybackEndedReason::Local)
        );
    }

    #[test]
    fn only_a_local_reason_marks_a_local_stop_report() {
        // The renderer echoes the reason of the `overlay://stop` it obeyed.
        let echoed = local_stop_payload("job-1");
        assert!(is_local_stop_report(echoed["reason"].as_str()));
        assert!(is_local_stop_report(Some(" Local ")));
        assert!(!is_local_stop_report(Some("manual")));
        assert!(!is_local_stop_report(Some("completed")));
        assert!(!is_local_stop_report(None));
    }

    #[test]
    fn command_matrix_is_window_scoped() {
        // Fenêtre overlay : télémetrie et handshake uniquement.
        assert!(command_allowed("overlay", "overlay_get_config"));
        assert!(command_allowed("overlay", "overlay_renderer_ready"));
        assert!(command_allowed("overlay", "overlay_report_error"));
        assert!(command_allowed("overlay", "overlay_log"));
        assert!(command_allowed("board", "overlay_log"));
        assert!(!command_allowed("identify-0", "overlay_log"));
        assert!(!command_allowed("", "overlay_log"));
        assert!(command_allowed("overlay", "overlay_placement_finish"));
        assert!(!command_allowed("board", "overlay_placement_finish"));
        assert!(!command_allowed("overlay", "pairing_consume"));
        assert!(!command_allowed("overlay", "media_board_set_bindings"));
        assert!(!command_allowed("overlay", "overlay_install_update"));
        assert!(!command_allowed("overlay", "open_repository"));

        // Board : gestion des médias du board et mises à jour.
        assert!(command_allowed("board", "media_board_set_bindings"));
        assert!(command_allowed("board", "media_board_trigger"));
        assert!(command_allowed("board", "overlay_check_updates"));
        assert!(command_allowed("board", "overlay_install_update"));
        assert!(command_allowed("board", "open_repository"));
        // Le board est l'application principale : il rejoint et gère les guildes.
        assert!(command_allowed("board", "pairing_consume"));
        assert!(command_allowed("board", "guild_api"));
        assert!(command_allowed("board", "guild_leave"));
        assert!(command_allowed("board", "settings_get"));
        assert!(command_allowed("board", "settings_set"));
        assert!(command_allowed("board", "settings_identify_displays"));
        assert!(command_allowed("board", "settings_test_media"));
        assert!(command_allowed("board", "settings_preview_layout"));
        assert!(command_allowed("board", "settings_placement_start"));
        assert!(command_allowed("board", "settings_placement_cancel"));
        assert!(command_allowed("board", "board_take_pending_view"));
        assert!(command_allowed("board", "board_take_guild_removals"));
        assert!(command_allowed("board", "board_release"));
        assert!(command_allowed("board", "media_upload_start"));
        assert!(command_allowed("board", "media_upload_chunk"));
        assert!(command_allowed("board", "media_artwork_upload"));
        assert!(command_allowed("board", "media_artwork_link"));
        assert!(command_allowed("board", "media_download"));
        assert!(command_allowed("board", "media_upload_finish"));
        assert!(command_allowed("board", "media_upload_cancel"));
        // The soundboard microphone is set up from the board's settings.
        assert!(command_allowed("board", "mic_setup_status"));
        assert!(command_allowed("board", "mic_setup_run"));
        assert!(command_allowed("board", "mic_test_sound"));
        // Global shortcut checks and conflicts belong to the board.
        assert!(command_allowed("board", "soundboard_check_accelerator"));
        assert!(command_allowed("board", "shortcut_conflicts_get"));
        assert!(!command_allowed("board", "overlay_renderer_ready"));
        // The soundboard plays from the board only.
        for command in SOUNDBOARD_COMMANDS {
            assert!(command_allowed("board", command), "{command}");
            assert!(!command_allowed("overlay", command), "{command}");
        }
        // Les commandes de guilde restent fermées aux autres fenêtres.
        for command in [
            "guilds_list",
            "guild_select",
            "guild_set_muted",
            "guild_leave",
            "guild_api",
            "settings_get",
            "settings_set",
            "settings_identify_displays",
            "settings_test_media",
            "settings_preview_layout",
            "settings_placement_start",
            "settings_placement_cancel",
            "board_take_guild_removals",
            "media_upload_start",
            "media_upload_chunk",
            "media_upload_finish",
            "media_upload_cancel",
            "media_artwork_upload",
            "media_artwork_link",
            "media_download",
            "mic_setup_status",
            "mic_setup_run",
            "mic_test_sound",
            "soundboard_check_accelerator",
            "shortcut_conflicts_get",
        ] {
            assert!(!command_allowed("overlay", command), "{command}");
        }

        // The pending view can only be consumed by the board.
        assert!(!command_allowed("overlay", "board_take_pending_view"));
        // Only the board page can give itself back: the overlay page never
        // makes the shell unload the board.
        assert!(!command_allowed("overlay", "board_release"));
        assert!(!command_allowed("unknown", "board_release"));

        // Fenêtre inconnue : tout est refusé.
        assert!(!command_allowed("unknown", "overlay_get_config"));
        assert!(!command_allowed("unknown", "board_take_pending_view"));
        assert!(!command_allowed("", "overlay_get_config"));
    }

    /// Every command of the soundboard engine (contract of P4).
    const SOUNDBOARD_COMMANDS: [&str; 14] = [
        "soundboard_play",
        "soundboard_preview",
        "soundboard_stop",
        "soundboard_pause_toggle",
        "soundboard_replay",
        "soundboard_next",
        "soundboard_previous",
        "soundboard_random",
        "soundboard_playback_get",
        "soundboard_cache_get",
        "soundboard_outputs_get",
        "soundboard_meter_start",
        "soundboard_meter_stop",
        "soundboard_levels_get",
    ];

    #[test]
    fn soundboard_payload_ids_are_trimmed_and_never_blank() {
        use super::{payload_id, SoundboardItemRequest, SoundboardRandomRequest};
        assert_eq!(payload_id(Some("  abc ".into())).as_deref(), Some("abc"));
        assert_eq!(payload_id(Some("   ".into())), None);
        assert_eq!(payload_id(None), None);
        let request: SoundboardItemRequest =
            serde_json::from_value(serde_json::json!({ "itemId": "x" })).unwrap();
        assert_eq!(request.item_id.as_deref(), Some("x"));
        let request: SoundboardRandomRequest =
            serde_json::from_value(serde_json::json!({ "categoryId": null })).unwrap();
        assert_eq!(request.category_id, None);
    }

    #[test]
    fn a_download_response_reports_the_file_or_the_cancel() {
        use super::MediaDownloadResponse;
        use serde_json::json;

        let canceled = serde_json::to_value(MediaDownloadResponse::canceled()).expect("json");
        assert_eq!(canceled, json!({ "canceled": true }));

        let saved = serde_json::to_value(MediaDownloadResponse {
            canceled: false,
            file_name: Some("Clip Discord.mp4".to_string()),
            path: Some("C:\\Téléchargements\\Clip Discord.mp4".to_string()),
        })
        .expect("json");
        assert_eq!(
            saved,
            json!({
                "canceled": false,
                "fileName": "Clip Discord.mp4",
                "path": "C:\\Téléchargements\\Clip Discord.mp4",
            })
        );
    }

    #[test]
    fn config_view_is_window_scoped() {
        use crate::config::{MediaBindings, OverlayConfigView};

        fn view_with_token() -> OverlayConfigView {
            OverlayConfigView {
                server_url: Some("https://example.test".to_string()),
                client_token: Some("secret-token".to_string()),
                guild_id: Some("42".to_string()),
                client_id: Some("client-1".to_string()),
                guest_mode: false,
                show_text: true,
                volume: 1.0,
                guild_volumes: Default::default(),
                media_muted: false,
                media_muted_guilds: Vec::new(),
                media_bindings: MediaBindings::new(),
                layout: crate::config::OverlayLayout::default(),
            }
        }

        // Board : le token est nécessaire à `authorizedFetch`.
        let board = super::config_view_for_window("board", view_with_token());
        assert_eq!(board.client_token.as_deref(), Some("secret-token"));

        // Overlay et label inconnu : token retiré, reste de la projection intact.
        for label in ["overlay", "unknown"] {
            let view = super::config_view_for_window(label, view_with_token());
            assert!(
                view.client_token.is_none(),
                "le token ne doit pas être exposé à la fenêtre '{label}'"
            );
            assert_eq!(view.server_url.as_deref(), Some("https://example.test"));
            assert_eq!(view.guild_id.as_deref(), Some("42"));
        }
    }

    #[test]
    fn ack_is_projected_into_the_trigger_response() {
        use lc_protocol::{AckError, AckOutcome, AckPayload};

        let queued = super::trigger_response_from_ack(AckPayload {
            ref_id: "cli-1".to_string(),
            ok: true,
            error: None,
            outcome: Some(AckOutcome::Queued),
            position: Some(2),
            job_id: Some("job-42".to_string()),
        });
        assert!(queued.ok);
        assert_eq!(queued.outcome, Some(AckOutcome::Queued));
        assert_eq!(queued.position, Some(2));
        assert_eq!(queued.job_id.as_deref(), Some("job-42"));
        assert_eq!(
            serde_json::to_value(&queued).expect("json"),
            serde_json::json!({
                "ok": true,
                "outcome": "queued",
                "position": 2,
                "jobId": "job-42",
            })
        );

        // Ancien serveur : ok sans outcome/position/jobId.
        let playing = super::trigger_response_from_ack(AckPayload {
            ref_id: "cli-2".to_string(),
            ok: true,
            error: None,
            outcome: Some(AckOutcome::Playing),
            position: None,
            job_id: None,
        });
        assert_eq!(
            serde_json::to_value(&playing).expect("json"),
            serde_json::json!({ "ok": true, "outcome": "playing" })
        );

        let refused = super::trigger_response_from_ack(AckPayload {
            ref_id: "cli-3".to_string(),
            ok: false,
            error: Some(AckError {
                code: "read_only".to_string(),
                message: "session invitée".to_string(),
            }),
            outcome: None,
            position: None,
            job_id: None,
        });
        assert!(!refused.ok);
        assert_eq!(refused.reason.as_deref(), Some("read_only"));
        assert_eq!(refused.message.as_deref(), Some("session invitée"));

        let bare_refusal = super::trigger_response_from_ack(AckPayload {
            ref_id: "cli-4".to_string(),
            ok: false,
            error: None,
            outcome: None,
            position: None,
            job_id: None,
        });
        assert!(!bare_refusal.ok);
        assert_eq!(bare_refusal.reason.as_deref(), Some("trigger_refused"));
        assert!(bare_refusal.message.is_none());
    }
}
