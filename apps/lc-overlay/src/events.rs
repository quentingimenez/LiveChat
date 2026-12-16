//! Événements `overlay://play`, `overlay://stop`, `overlay://pause`,
//! `overlay://seek`, `overlay://settings`, `overlay://media-ingestion`,
//! `overlay://board-changed` et bufferisation tout-ou-rien tant que le renderer
//! overlay n'est pas prêt (docs/rust/overlay-bridge.md §5.3 et §8.1).
//!
//! La fenêtre overlay peut être masquée : on garde au plus le dernier `play`,
//! le dernier `stop`, la dernière `pause` et le dernier `seek`, puis on rejoue
//! dans l'ordre reçu dès que le renderer signale qu'il est prêt. Passé
//! [`READY_TIMEOUT`], les événements en attente sont perdus (même comportement
//! que le legacy Electron).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use lc_protocol::{BoardChangedPayload, MediaIngestionPayload};
use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Emitter, EventTarget, Manager, Wry};

use crate::config::OverlayConfigView;
use crate::state::{AppState, GuildRemoval};
use crate::windows::{overlay_should_show, BOARD_LABEL, OVERLAY_LABEL};

pub const EVENT_PLAY: &str = "overlay://play";
pub const EVENT_STOP: &str = "overlay://stop";
pub const EVENT_PAUSE: &str = "overlay://pause";
pub const EVENT_SEEK: &str = "overlay://seek";
pub const EVENT_SETTINGS: &str = "overlay://settings";
/// Full device settings sent to the board whenever they change.
pub const EVENT_DEVICE_SETTINGS: &str = "overlay://device-settings";
/// Liste des guildes et de leur état de connexion (fenêtre board uniquement).
pub const EVENT_GUILDS: &str = "overlay://guilds";
/// Guilde retirée automatiquement (fenêtre board uniquement).
pub const EVENT_GUILD_REMOVED: &str = "overlay://guild-removed";
/// Indice de changement de file d'attente (fenêtre board uniquement).
pub const EVENT_QUEUE_HINT: &str = "overlay://queue-hint";
/// In-board navigation request (e.g. the `settings` view).
pub const EVENT_NAVIGATE: &str = "overlay://navigate";
/// Result of an asynchronous media ingestion (board window only).
pub const EVENT_MEDIA_INGESTION: &str = "overlay://media-ingestion";
/// The guild's media board changed (board window only).
pub const EVENT_BOARD_CHANGED: &str = "overlay://board-changed";
/// The overlay's effective guild rights changed (board window only).
pub const EVENT_RIGHTS_CHANGED: &str = "overlay://rights-changed";
/// The guild's server settings changed (board window only).
pub const EVENT_GUILD_SETTINGS_CHANGED: &str = "overlay://guild-settings-changed";
/// The guild's administration lists changed (board window only).
pub const EVENT_ADMIN_CHANGED: &str = "overlay://admin-changed";
/// What the soundboard plays (board window only, `soundboard::engine::Playback`).
pub const EVENT_SOUNDBOARD_PLAYBACK: &str = "overlay://soundboard-playback";
/// State of the soundboard's files on this device (board window only).
pub const EVENT_SOUNDBOARD_CACHE: &str = "overlay://soundboard-cache";
/// The active guild's soundboard changed and is synced (board window only).
pub const EVENT_SOUNDBOARD_CHANGED: &str = "overlay://soundboard-changed";
/// Global shortcuts that lost their key combination (board window only).
pub const EVENT_SHORTCUT_CONFLICTS: &str = "overlay://shortcut-conflicts";
/// Windows changed the microphones (plugged, unplugged, enabled, disabled,
/// made the default, effects rewritten): the Soundboard tab, or the settings
/// page and its level meter, read their state again (board window only, no
/// payload).
pub const EVENT_MIC_DEVICES_CHANGED: &str = "overlay://mic-devices-changed";
/// What a run of the microphone helper is doing, `{ "phase": … }`:
/// `consent` (the UAC prompt), `applying` (effects written, the audio engine
/// restarting), `checking` (the microphones just equipped opened) (board
/// window only).
pub const EVENT_MIC_SETUP_PROGRESS: &str = "overlay://mic-setup-progress";
/// A replay was saved; the board opens it in the montage editor (board
/// window only).
pub const EVENT_RECORDER_REPLAY: &str = "overlay://recorder-replay";
/// The « sauver le replay » shortcut could not save: the error's code, for
/// a toast (board window only).
pub const EVENT_RECORDER_SAVE_FAILED: &str = "overlay://recorder-save-failed";
/// Asks the overlay page to draw a few frames (overlay window only, no
/// payload). WebView2's GPU process gives back the memory of a destroyed board
/// only once it draws, and an idle overlay draws nothing
/// (`windows::release_board_page`).
pub const EVENT_REPAINT: &str = "overlay://repaint";

/// Délai maximal de rétention des événements avant que le renderer ne soit prêt.
pub const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Nombre maximal d'événements bufferisés (quatre types : play, stop, pause,
/// seek).
pub const MAX_PENDING: usize = 4;

/// Événement en attente de livraison à la fenêtre overlay.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum OverlayEvent {
    Play { payload: Value },
    Stop { payload: Value },
    Pause { payload: Value },
    Seek { payload: Value },
}

impl OverlayEvent {
    pub fn play(payload: Value) -> Self {
        Self::Play { payload }
    }

    pub fn stop(payload: Value) -> Self {
        Self::Stop { payload }
    }

    pub fn pause(payload: Value) -> Self {
        Self::Pause { payload }
    }

    pub fn seek(payload: Value) -> Self {
        Self::Seek { payload }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Play { .. } => EVENT_PLAY,
            Self::Stop { .. } => EVENT_STOP,
            Self::Pause { .. } => EVENT_PAUSE,
            Self::Seek { .. } => EVENT_SEEK,
        }
    }

    pub fn payload(&self) -> &Value {
        match self {
            Self::Play { payload }
            | Self::Stop { payload }
            | Self::Pause { payload }
            | Self::Seek { payload } => payload,
        }
    }

    /// Job named by the payload, `-` when it names none (log lines).
    pub fn job_id(&self) -> &str {
        self.payload()
            .get("jobId")
            .and_then(Value::as_str)
            .unwrap_or("-")
    }

    fn is_same_kind(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Play { .. }, Self::Play { .. })
                | (Self::Stop { .. }, Self::Stop { .. })
                | (Self::Pause { .. }, Self::Pause { .. })
                | (Self::Seek { .. }, Self::Seek { .. })
        )
    }
}

/// Non-empty string field of an event payload.
fn named<'a>(payload: &'a Value, field: &str) -> Option<&'a str> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Whether a `stop` payload stops the media of a `play` payload: the named job
/// (`jobId`), else any media of the named guild (`guildId`), else anything.
/// Same rule as the renderer's (`web/overlay.js`).
fn stop_applies_to(stop: &Value, play: &Value) -> bool {
    if let Some(job_id) = named(stop, "jobId") {
        return named(play, "jobId") == Some(job_id);
    }
    if let Some(guild_id) = named(stop, "guildId") {
        return named(play, "guildId") == Some(guild_id);
    }
    true
}

/// Buffer borné conservant le dernier `play`, le dernier `stop`, la dernière
/// `pause` et le dernier `seek`.
#[derive(Debug, Default)]
pub struct EventBuffer {
    events: Mutex<Vec<OverlayEvent>>,
    timeout_armed: AtomicBool,
}

impl EventBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<OverlayEvent>> {
        self.events
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Ajoute un événement en conservant au plus le dernier de chaque type.
    ///
    /// A stop also removes the pending play it stops: only the last stop is
    /// kept, so a later stop for another media would otherwise leave that play
    /// to be shown once the renderer is ready.
    pub fn enqueue(&self, event: OverlayEvent) {
        let mut events = self.lock();
        if let OverlayEvent::Stop { payload: stop } = &event {
            events.retain(|pending| match pending {
                OverlayEvent::Play { payload: play } => !stop_applies_to(stop, play),
                _ => true,
            });
        }
        events.retain(|pending| !pending.is_same_kind(&event));
        events.push(event);
        while events.len() > MAX_PENDING {
            events.remove(0);
        }
    }

    /// Vide le buffer et retourne les événements dans leur ordre d'arrivée.
    pub fn drain(&self) -> Vec<OverlayEvent> {
        std::mem::take(&mut *self.lock())
    }

    pub fn clear(&self) {
        self.lock().clear();
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Arme le timeout de purge ; retourne `true` si c'est cet appel qui l'arme.
    pub fn arm_timeout(&self) -> bool {
        !self.timeout_armed.swap(true, Ordering::SeqCst)
    }

    pub fn disarm_timeout(&self) {
        self.timeout_armed.store(false, Ordering::SeqCst);
    }

    pub fn timeout_armed(&self) -> bool {
        self.timeout_armed.load(Ordering::SeqCst)
    }
}

/// Émet un événement vers la seule fenêtre overlay.
pub fn emit_to_overlay(app: &AppHandle<Wry>, event: &OverlayEvent) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(OVERLAY_LABEL),
        event.name(),
        event.payload().clone(),
    )
}

/// Émet `overlay://pause` vers la seule fenêtre overlay.
pub fn emit_pause(app: &AppHandle<Wry>, payload: Value) -> tauri::Result<()> {
    app.emit_to(EventTarget::labeled(OVERLAY_LABEL), EVENT_PAUSE, payload)
}

/// Emits `overlay://repaint` to the overlay window only.
pub fn emit_repaint(app: &AppHandle<Wry>) -> tauri::Result<()> {
    app.emit_to(EventTarget::labeled(OVERLAY_LABEL), EVENT_REPAINT, ())
}

/// Emits `overlay://settings` to the overlay window only.
///
/// AUD-A6-011: the renderer does not need `clientToken` (the board reads it
/// through `overlay_get_config`, scoped per window), so it is never sent in the
/// settings event.
pub fn emit_settings(app: &AppHandle<Wry>, view: &OverlayConfigView) -> tauri::Result<()> {
    let redacted = settings_view_without_token(view);
    app.emit_to(
        EventTarget::labeled(OVERLAY_LABEL),
        EVENT_SETTINGS,
        redacted,
    )
}

/// Emits the full `SettingsView` to the board after any device settings change.
pub fn emit_device_settings(app: &AppHandle<Wry>) -> tauri::Result<()> {
    let settings = crate::settings::settings_view(app);
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_DEVICE_SETTINGS,
        settings,
    )
}

/// Émet `overlay://guilds` vers le board : adhésions (sans jeton) et état de
/// connexion de chaque guilde.
pub fn emit_guilds_changed(app: &AppHandle<Wry>) -> tauri::Result<()> {
    let payload = app.state::<AppState>().guilds_payload();
    app.emit_to(EventTarget::labeled(BOARD_LABEL), EVENT_GUILDS, payload)
}

/// Emits `overlay://guild-removed` to the board with the removal details.
pub fn emit_guild_removed(app: &AppHandle<Wry>, removal: &GuildRemoval) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_GUILD_REMOVED,
        removal.clone(),
    )
}

/// Emits `overlay://shortcut-conflicts` to the board: every global shortcut
/// that is not registered (same payload as `shortcut_conflicts_get`).
pub fn emit_shortcut_conflicts(
    app: &AppHandle<Wry>,
    conflicts: &[crate::shortcuts::plan::ConflictView],
) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_SHORTCUT_CONFLICTS,
        conflicts,
    )
}

/// Signals the board that a guild's queue probably changed
/// (play/stop received). Payload: `{ "guildId": "<id>" }`.
pub fn emit_queue_hint(app: &AppHandle<Wry>, guild_id: &str) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_QUEUE_HINT,
        serde_json::json!({ "guildId": guild_id }),
    )
}

/// `overlay://media-ingestion` payload: the ingestion result (camelCase) plus
/// the guild it belongs to.
fn media_ingestion_payload(payload: &MediaIngestionPayload, guild_id: &str) -> Value {
    let mut value = serde_json::to_value(payload).unwrap_or_default();
    if let Value::Object(map) = &mut value {
        map.insert("guildId".to_string(), Value::String(guild_id.to_string()));
    }
    value
}

/// `overlay://board-changed` payload.
fn board_changed_payload(payload: &BoardChangedPayload, guild_id: &str) -> Value {
    serde_json::json!({
        "guildId": guild_id,
        "change": payload.change,
        "itemId": payload.item_id,
    })
}

/// Emits `overlay://media-ingestion` to the board window.
pub fn emit_media_ingestion(
    app: &AppHandle<Wry>,
    guild_id: &str,
    payload: &MediaIngestionPayload,
) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_MEDIA_INGESTION,
        media_ingestion_payload(payload, guild_id),
    )
}

/// Emits `overlay://board-changed` to the board window.
pub fn emit_board_changed(
    app: &AppHandle<Wry>,
    guild_id: &str,
    payload: &BoardChangedPayload,
) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_BOARD_CHANGED,
        board_changed_payload(payload, guild_id),
    )
}

/// Asks the board to reload `GET /overlay/guild` for `guild_id` (session mode
/// or effective rights changed server-side).
pub fn emit_rights_changed(app: &AppHandle<Wry>, guild_id: &str) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_RIGHTS_CHANGED,
        serde_json::json!({ "guildId": guild_id }),
    )
}

/// Asks the board to reload `GET /overlay/guild` after a guild setting changed
/// on another device. The payload carries the guild so a stale event cannot
/// make the board refresh the wrong guild.
pub fn emit_guild_settings_changed(app: &AppHandle<Wry>, guild_id: &str) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_GUILD_SETTINGS_CHANGED,
        serde_json::json!({ "guildId": guild_id }),
    )
}

/// Asks the board to reload the administration sub-tab it displays after an
/// admin mutation elsewhere. The payload is only a hint.
pub fn emit_admin_changed(
    app: &AppHandle<Wry>,
    guild_id: &str,
    kind: lc_protocol::AdminChangeKind,
) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_ADMIN_CHANGED,
        serde_json::json!({ "guildId": guild_id, "kind": kind }),
    )
}

/// `overlay://navigate` payload: the view the board must display.
fn navigate_payload(view: &str) -> Value {
    serde_json::json!({ "view": view })
}

/// Asks the board to display a view (e.g. `settings`).
pub fn emit_board_navigate(app: &AppHandle<Wry>, view: &str) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_NAVIGATE,
        navigate_payload(view),
    )
}

/// Announces a saved replay to the board.
pub fn emit_recorder_replay(
    app: &AppHandle<Wry>,
    replay: &crate::recorder::replay::ReplayInfo,
) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_RECORDER_REPLAY,
        replay,
    )
}

/// Tells the board what the microphone helper's run is doing.
pub fn emit_mic_setup_progress(app: &AppHandle<Wry>, phase: &str) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_MIC_SETUP_PROGRESS,
        serde_json::json!({ "phase": phase }),
    )
}

/// Tells the board why the shortcut could not save a replay.
pub fn emit_recorder_save_failed(
    app: &AppHandle<Wry>,
    error: crate::recorder::replay::ReplayError,
) -> tauri::Result<()> {
    app.emit_to(
        EventTarget::labeled(BOARD_LABEL),
        EVENT_RECORDER_SAVE_FAILED,
        crate::recorder::replay::SaveFailed::from(error),
    )
}

/// Projection settings sans secret (pure, testable).
fn settings_view_without_token(view: &OverlayConfigView) -> OverlayConfigView {
    let mut redacted = view.clone();
    redacted.client_token = None;
    redacted
}

/// Émet immédiatement un `overlay://stop` vers l'overlay puis vide le buffer.
/// Utilisé quand l'utilisateur désactive l'overlay : la fenêtre est masquée
/// juste après, et une lecture en cours doit être interrompue (AUD-A6-006).
pub fn stop_overlay_now(app: &AppHandle<Wry>, reason: &str) {
    let state = app.state::<AppState>();
    state.pending_events().clear();
    let event = OverlayEvent::stop(serde_json::json!({ "reason": reason }));
    if let Err(error) = emit_to_overlay(app, &event) {
        tracing::debug!(%error, "échec d'émission du stop de désactivation");
    }
}

/// Livre immédiatement si le renderer est prêt, sinon bufferise et arme le
/// timeout de purge. Ne panique jamais (les erreurs d'émission sont loguées).
///
/// Aucun événement n'est livré ni bufferisé quand l'overlay est désactivé ou
/// non appairé (AUD-A6-006 : pas de lecture sans overlay actif).
pub fn deliver_or_buffer(app: &AppHandle<Wry>, overlay_ready: bool, event: OverlayEvent) {
    let state = app.state::<AppState>();
    if !overlay_should_show(&state.config_snapshot()) {
        tracing::info!(
            event = event.name(),
            job_id = event.job_id(),
            "événement overlay ignoré : overlay désactivé ou appareil non appairé"
        );
        return;
    }

    if overlay_ready {
        match emit_to_overlay(app, &event) {
            Ok(()) => tracing::info!(
                event = event.name(),
                job_id = event.job_id(),
                "événement remis à la page overlay"
            ),
            Err(error) => {
                tracing::warn!(event = event.name(), %error, "échec d'émission de l'événement overlay");
            }
        }
        return;
    }

    tracing::info!(
        event = event.name(),
        job_id = event.job_id(),
        "page overlay pas encore prête : événement mis en attente"
    );
    let buffer = state.pending_events();
    buffer.enqueue(event);
    if buffer.arm_timeout() {
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(READY_TIMEOUT);
            let state = handle.state::<AppState>();
            let buffer = state.pending_events();
            if !state.overlay_ready() {
                let dropped = buffer.drain();
                if !dropped.is_empty() {
                    tracing::warn!(
                        count = dropped.len(),
                        "renderer overlay non prêt après 5 s, événements abandonnés"
                    );
                }
            }
            buffer.disarm_timeout();
        });
    }
}

/// Rejoue les événements en attente, puis libère le timeout.
///
/// Si l'overlay a été désactivé ou désappairé entre-temps, le buffer est vidé
/// sans rejeu (AUD-A6-006).
pub fn flush_pending(app: &AppHandle<Wry>) {
    let state = app.state::<AppState>();
    let buffer = state.pending_events();
    let pending = buffer.drain();
    buffer.disarm_timeout();
    if !overlay_should_show(&state.config_snapshot()) {
        if !pending.is_empty() {
            tracing::debug!(
                count = pending.len(),
                "rejeu overlay annulé : overlay désactivé ou appareil non appairé"
            );
        }
        return;
    }
    for event in pending {
        match emit_to_overlay(app, &event) {
            Ok(()) => tracing::info!(
                event = event.name(),
                job_id = event.job_id(),
                "événement en attente remis à la page overlay"
            ),
            Err(error) => {
                tracing::warn!(event = event.name(), %error, "échec de rejeu d'un événement overlay");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lc_protocol::{BoardChange, MediaIngestionError};
    use serde_json::json;

    #[test]
    fn buffer_keeps_last_event_of_each_kind_in_arrival_order() {
        let buffer = EventBuffer::new();
        buffer.enqueue(OverlayEvent::play(json!({"jobId": "a"})));
        buffer.enqueue(OverlayEvent::stop(json!({"jobId": "a"})));
        buffer.enqueue(OverlayEvent::play(json!({"jobId": "b"})));
        let pending = buffer.drain();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].name(), EVENT_STOP);
        assert_eq!(pending[1].name(), EVENT_PLAY);
        assert_eq!(pending[1].payload(), &json!({"jobId": "b"}));
        assert!(buffer.is_empty());
    }

    #[test]
    fn an_event_names_its_job_for_the_log() {
        assert_eq!(
            OverlayEvent::stop(json!({"jobId": "job-7"})).job_id(),
            "job-7"
        );
        assert_eq!(OverlayEvent::play(json!({"reason": "local"})).job_id(), "-");
        assert_eq!(OverlayEvent::pause(json!({"jobId": 7})).job_id(), "-");
    }

    #[test]
    fn buffer_is_bounded_by_max_pending() {
        let buffer = EventBuffer::new();
        buffer.enqueue(OverlayEvent::stop(json!({})));
        buffer.enqueue(OverlayEvent::play(json!({})));
        buffer.enqueue(OverlayEvent::stop(json!({"jobId": "c"})));
        assert!(buffer.len() <= MAX_PENDING);
        let pending = buffer.drain();
        assert_eq!(pending.last().map(OverlayEvent::name), Some(EVENT_STOP));
    }

    #[test]
    fn a_buffered_stop_removes_the_buffered_play_it_stops() {
        // The media was stopped before the renderer was ready, then a stop for
        // another media replaced the buffered stop: the stopped media must not
        // be shown at the flush.
        let buffer = EventBuffer::new();
        buffer.enqueue(OverlayEvent::play(json!({"jobId": "a", "guildId": "g1"})));
        buffer.enqueue(OverlayEvent::stop(
            json!({"reason": "manual", "jobId": "a", "guildId": "g1"}),
        ));
        buffer.enqueue(OverlayEvent::stop(
            json!({"reason": "manual", "jobId": "z", "guildId": "g2"}),
        ));
        let pending = buffer.drain();
        assert_eq!(
            pending.iter().map(OverlayEvent::name).collect::<Vec<_>>(),
            vec![EVENT_STOP]
        );
    }

    #[test]
    fn a_buffered_stop_keeps_the_buffered_play_of_another_media() {
        let play = json!({"jobId": "b", "guildId": "g1"});
        for stop in [
            json!({"reason": "manual", "jobId": "a", "guildId": "g1"}),
            json!({"reason": "purge", "jobId": null, "guildId": "g2"}),
        ] {
            let buffer = EventBuffer::new();
            buffer.enqueue(OverlayEvent::play(play.clone()));
            buffer.enqueue(OverlayEvent::stop(stop.clone()));
            let pending = buffer.drain();
            assert_eq!(
                pending.iter().map(OverlayEvent::name).collect::<Vec<_>>(),
                vec![EVENT_PLAY, EVENT_STOP],
                "stop {stop}"
            );
            assert_eq!(pending[0].payload(), &play);
        }
    }

    #[test]
    fn a_stop_stops_its_job_else_its_guild_else_anything() {
        let play = json!({"jobId": "b", "guildId": "g1"});
        // The job, whatever the guild says; blanks around it do not count.
        assert!(stop_applies_to(
            &json!({"jobId": "b", "guildId": "g2"}),
            &play
        ));
        assert!(stop_applies_to(&json!({"jobId": " b "}), &play));
        assert!(!stop_applies_to(
            &json!({"jobId": "a", "guildId": "g1"}),
            &play
        ));
        // No job named (purge, revocation): the guild.
        for job_id in [json!(null), json!(""), json!("  ")] {
            assert!(stop_applies_to(
                &json!({"jobId": job_id, "guildId": "g1"}),
                &play
            ));
            assert!(!stop_applies_to(
                &json!({"jobId": job_id, "guildId": "g2"}),
                &play
            ));
        }
        // A local preview belongs to no guild: a guild stop leaves it.
        assert!(!stop_applies_to(
            &json!({"guildId": "g1"}),
            &json!({"test": true})
        ));
        // The shell's own stops name nothing.
        assert!(stop_applies_to(&json!({"reason": "disabled"}), &play));
        assert!(stop_applies_to(
            &json!({"reason": "disabled"}),
            &json!({"test": true})
        ));
    }

    #[test]
    fn buffer_keeps_the_last_pause_seek_with_the_play_and_stop() {
        let buffer = EventBuffer::new();
        buffer.enqueue(OverlayEvent::play(json!({"jobId": "a"})));
        buffer.enqueue(OverlayEvent::pause(json!({"paused": true})));
        buffer.enqueue(OverlayEvent::seek(json!({"positionMs": 1_000})));
        buffer.enqueue(OverlayEvent::stop(json!({"jobId": "a"})));
        buffer.enqueue(OverlayEvent::play(json!({"jobId": "b"})));
        let pending = buffer.drain();
        assert_eq!(
            pending.iter().map(OverlayEvent::name).collect::<Vec<_>>(),
            vec![EVENT_PAUSE, EVENT_SEEK, EVENT_STOP, EVENT_PLAY]
        );
        assert_eq!(pending[0].payload(), &json!({"paused": true}));
        assert_eq!(pending[1].payload(), &json!({"positionMs": 1_000}));
        assert_eq!(buffer.len(), 0);
    }

    #[test]
    fn timeout_can_only_be_armed_once_until_disarmed() {
        let buffer = EventBuffer::new();
        assert!(buffer.arm_timeout());
        assert!(!buffer.arm_timeout());
        buffer.disarm_timeout();
        assert!(buffer.arm_timeout());
    }

    #[test]
    fn event_names_match_bridge_contract() {
        assert_eq!(OverlayEvent::play(json!({})).name(), "overlay://play");
        assert_eq!(OverlayEvent::stop(json!({})).name(), "overlay://stop");
        assert_eq!(OverlayEvent::pause(json!({})).name(), "overlay://pause");
        assert_eq!(OverlayEvent::seek(json!({})).name(), "overlay://seek");
        assert_eq!(EVENT_SETTINGS, "overlay://settings");
        assert_eq!(EVENT_DEVICE_SETTINGS, "overlay://device-settings");
        assert_eq!(EVENT_NAVIGATE, "overlay://navigate");
        assert_eq!(EVENT_GUILD_REMOVED, "overlay://guild-removed");
        assert_eq!(EVENT_REPAINT, "overlay://repaint");
    }

    #[test]
    fn navigate_payload_carries_the_requested_view() {
        assert_eq!(navigate_payload("settings"), json!({"view": "settings"}));
    }

    #[test]
    fn media_ingestion_payload_is_camel_case_and_carries_the_guild() {
        let payload = MediaIngestionPayload {
            ingestion_id: "ing-1".to_string(),
            ok: true,
            created: Some(false),
            item_id: Some("item-1".to_string()),
            job_id: None,
            error: None,
        };
        assert_eq!(
            media_ingestion_payload(&payload, "guild-1"),
            json!({
                "ingestionId": "ing-1",
                "ok": true,
                "created": false,
                "itemId": "item-1",
                "guildId": "guild-1",
            })
        );
    }

    #[test]
    fn media_ingestion_payload_carries_a_play_once_job() {
        let payload = MediaIngestionPayload {
            ingestion_id: "ing-3".to_string(),
            ok: true,
            created: Some(false),
            item_id: None,
            job_id: Some("job-1".to_string()),
            error: None,
        };
        assert_eq!(
            media_ingestion_payload(&payload, "guild-1"),
            json!({
                "ingestionId": "ing-3",
                "ok": true,
                "created": false,
                "jobId": "job-1",
                "guildId": "guild-1",
            })
        );
    }

    #[test]
    fn media_ingestion_payload_keeps_the_failure_detail() {
        let payload = MediaIngestionPayload {
            ingestion_id: "ing-2".to_string(),
            ok: false,
            created: None,
            item_id: None,
            job_id: None,
            error: Some(MediaIngestionError {
                code: "unsupported_media".to_string(),
                message: Some("format inconnu".to_string()),
            }),
        };
        assert_eq!(
            media_ingestion_payload(&payload, "guild-1"),
            json!({
                "ingestionId": "ing-2",
                "ok": false,
                "error": { "code": "unsupported_media", "message": "format inconnu" },
                "guildId": "guild-1",
            })
        );
    }

    #[test]
    fn media_ingestion_payload_keeps_a_cache_miss_without_a_message() {
        // What the server sends when the cached copy of a known file is gone:
        // the board sends the bytes again when it reads this code.
        let payload: MediaIngestionPayload = serde_json::from_value(json!({
            "ingestionId": "ing-4",
            "ok": false,
            "error": { "code": "cache_miss" },
        }))
        .expect("payload");
        assert_eq!(
            media_ingestion_payload(&payload, "guild-1"),
            json!({
                "ingestionId": "ing-4",
                "ok": false,
                "error": { "code": "cache_miss" },
                "guildId": "guild-1",
            })
        );
    }

    #[test]
    fn board_changed_payload_carries_the_guild_and_change() {
        let payload = BoardChangedPayload {
            change: BoardChange::Added,
            item_id: "item-1".to_string(),
        };
        assert_eq!(
            board_changed_payload(&payload, "guild-1"),
            json!({"guildId": "guild-1", "change": "added", "itemId": "item-1"})
        );
    }

    #[test]
    fn board_event_names_match_the_board_contract() {
        assert_eq!(EVENT_MEDIA_INGESTION, "overlay://media-ingestion");
        assert_eq!(EVENT_BOARD_CHANGED, "overlay://board-changed");
        assert_eq!(EVENT_RIGHTS_CHANGED, "overlay://rights-changed");
        assert_eq!(
            EVENT_GUILD_SETTINGS_CHANGED,
            "overlay://guild-settings-changed"
        );
        assert_eq!(EVENT_ADMIN_CHANGED, "overlay://admin-changed");
    }

    #[test]
    fn settings_event_never_carries_client_token() {
        let mut view = OverlayConfigView {
            server_url: Some("https://example.test".to_string()),
            client_token: Some("secret-token".to_string()),
            guild_id: Some("guild".to_string()),
            client_id: Some("client".to_string()),
            guest_mode: false,
            show_text: true,
            volume: 1.0,
            guild_volumes: Default::default(),
            media_muted: false,
            media_muted_guilds: Vec::new(),
            media_bindings: Default::default(),
            layout: Default::default(),
        };
        let redacted = settings_view_without_token(&view);
        assert_eq!(redacted.client_token, None);
        assert_eq!(redacted.server_url, view.server_url);
        assert_eq!(redacted.guild_id, view.guild_id);

        view.client_token = None;
        assert_eq!(settings_view_without_token(&view), view);
    }
}
