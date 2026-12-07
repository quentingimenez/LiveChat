//! Global shortcuts of the shell.
//!
//! One reconciler owns every global shortcut. [`plan::plan`] picks the owner
//! of each key combination by priority, strongest first:
//!
//! 1. the manual reload of the overlay;
//! 2. the device shortcuts of [`ShortcutSettings`] (stop, mute, board);
//! 3. the soundboard actions of [`ShortcutSettings`] (stop, pause, replay,
//!    random, next, previous);
//! 4. the board media bound to a key (`mediaBindings`);
//! 5. the soundboard sounds and category random shortcuts of the server.
//!
//! [`registry::Registry`] brings the operating system's registrations to that
//! plan. A shortcut that loses (a conflict created from another PC, or a
//! combination the OS refuses) is reported by `shortcut_conflicts_get` and
//! `overlay://shortcut-conflicts`. At input, every conflict is refused
//! instead (`settings_set`, `media_board_set_bindings`,
//! `soundboard_check_accelerator`). In guest mode only levels 1 and 2 are
//! registered.
//!
//! Registrations only change on the main thread: the plugin registers there
//! anyway, so a worker holding the registry while it waits for the main
//! thread would deadlock with a shortcut pressed meanwhile.
//! [`reapply_for_session`] posts its work there; the strict entry points are
//! called by synchronous commands, which already run there.

pub mod plan;
pub mod registry;
#[cfg(test)]
mod tests;

use std::sync::{Mutex, PoisonError};

use lc_protocol::{ClientMessage, MediaTrigger, MediaTriggerPayload};
use serde::Serialize;
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};

use crate::config::{normalize_media_bindings, MediaBindings, OverlayConfig, ShortcutSettings};
use crate::net::ws::{self, NetCommand};
use crate::soundboard::SoundboardBinding;
use crate::state::AppState;
use crate::windows::OVERLAY_LABEL;
pub use plan::MANUAL_RELOAD_ACCELERATOR;
use plan::{AcceleratorCheck, Action, Conflict, ConflictView, Key, Reason, Source, Wanted};
use registry::{Registrar, Registry};

/// Invalid global shortcut configuration, mapped to a `settings_set` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutError {
    pub field: String,
    pub message: String,
}

impl ShortcutError {
    fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

fn parse_accelerator(accelerator: &str) -> Option<Shortcut> {
    accelerator.trim().parse::<Shortcut>().ok()
}

/// Compares accelerators by their parsed shortcut identity, so aliases such as
/// `Ctrl` and `Control` are treated as the same key combination.
pub fn accelerators_match(left: &str, right: &str) -> bool {
    Key::of(left) == Key::of(right)
}

/// Validates the persisted global shortcuts (device and soundboard actions)
/// against the media bindings and each other before anything is registered
/// or saved.
pub fn validate_shortcut_settings(
    shortcuts: &ShortcutSettings,
    media_bindings: &MediaBindings,
) -> Result<(), ShortcutError> {
    let entries = shortcuts.entries();
    for (index, (field, accelerator)) in entries.iter().copied().enumerate() {
        let Some(accelerator) = accelerator else {
            continue;
        };
        let duplicate = entries[..index].iter().any(|(_, earlier)| {
            earlier.is_some_and(|earlier| accelerators_match(accelerator, earlier))
        });
        if duplicate {
            return Err(ShortcutError::new(
                field,
                "raccourci déjà utilisé par une autre action",
            ));
        }
        if parse_accelerator(accelerator).is_none() {
            return Err(ShortcutError::new(
                field,
                "raccourci invalide ou non pris en charge",
            ));
        }
        if accelerators_match(accelerator, MANUAL_RELOAD_ACCELERATOR) {
            return Err(ShortcutError::new(
                field,
                "raccourci réservé au rechargement de l'overlay",
            ));
        }
        if media_bindings
            .keys()
            .any(|binding| accelerators_match(accelerator, binding))
        {
            return Err(ShortcutError::new(
                field,
                "raccourci déjà utilisé par un média du board",
            ));
        }
    }
    Ok(())
}

/// Settings fields whose accelerator differs between `previous` and `next`.
fn changed_fields(previous: &ShortcutSettings, next: &ShortcutSettings) -> Vec<&'static str> {
    previous
        .entries()
        .into_iter()
        .zip(next.entries())
        .filter(|((_, before), (_, after))| before != after)
        .map(|(_, (field, _))| field)
        .collect()
}

/// Refuses a settings shortcut that takes the combination of a soundboard
/// sound or category (the other levels are checked by
/// [`validate_shortcut_settings`]). Only the changed fields are checked: a
/// conflict created later from another PC must not block other settings.
fn soundboard_conflict(
    previous: &ShortcutSettings,
    next: &ShortcutSettings,
    soundboard: &[Wanted],
) -> Result<(), ShortcutError> {
    let changed = changed_fields(previous, next);
    for (field, accelerator) in next.entries() {
        let Some(accelerator) = accelerator.filter(|_| changed.contains(&field)) else {
            continue;
        };
        if let Some(owner) = plan::check(soundboard, accelerator, |_| false) {
            return Err(ShortcutError::new(
                field,
                format!(
                    "raccourci déjà utilisé par « {} » (soundboard)",
                    owner.label
                ),
            ));
        }
    }
    Ok(())
}

/// `settings_set` input check against the active soundboard.
pub fn check_new_shortcuts(
    app: &AppHandle<Wry>,
    previous: &ShortcutSettings,
    next: &ShortcutSettings,
) -> Result<(), ShortcutError> {
    let soundboard = soundboard_wanted(&crate::soundboard::bindings(app));
    soundboard_conflict(previous, next, &soundboard)
}

/// The soundboard sounds and categories alone (level 5).
fn soundboard_wanted(bindings: &[SoundboardBinding]) -> Vec<Wanted> {
    plan::wanted(
        &ShortcutSettings::default(),
        &MediaBindings::new(),
        bindings,
    )
    .into_iter()
    .filter(|entry| entry.source >= Source::SoundboardSound)
    .collect()
}

/// The `settings_set` error for a settings shortcut that could not be
/// registered.
fn settings_error(failure: &Conflict) -> ShortcutError {
    let field = failure.wanted.field.unwrap_or("shortcuts");
    match (failure.reason, failure.winner.as_deref()) {
        (Reason::Conflict, Some(winner)) => {
            ShortcutError::new(field, format!("raccourci déjà utilisé par « {winner} »"))
        }
        _ => ShortcutError::new(field, "le système a refusé d'enregistrer ce raccourci"),
    }
}

/// New bindings of `next` (not in `previous`) whose combination is already
/// wanted. Being new, they never match a binding of `previous`, so `others`
/// may list those too: only another level can take them.
fn taken_bindings(
    others: &[Wanted],
    previous: &MediaBindings,
    next: &MediaBindings,
) -> Vec<String> {
    next.keys()
        .filter(|accelerator| {
            !previous
                .keys()
                .any(|old| accelerators_match(old, accelerator))
        })
        .filter(|accelerator| plan::check(others, accelerator, |_| false).is_some())
        .cloned()
        .collect()
}

/// Résultat d'application des bindings du board média (même forme que le legacy).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaBindingsApplyResult {
    pub ok: bool,
    pub applied_bindings: MediaBindings,
    pub failed_accelerators: Vec<String>,
}

impl MediaBindingsApplyResult {
    fn success(applied_bindings: MediaBindings, failed_accelerators: Vec<String>) -> Self {
        Self {
            ok: failed_accelerators.is_empty(),
            applied_bindings,
            failed_accelerators,
        }
    }
}

// --- transactions of the commands, free of Tauri ---------------------------

/// What a reconcile starts from besides the registry: the saved settings and
/// media bindings, the active soundboard and the session kind.
#[derive(Clone, Copy)]
struct Session<'a> {
    shortcuts: &'a ShortcutSettings,
    media_bindings: &'a MediaBindings,
    soundboard: &'a [SoundboardBinding],
    guest_mode: bool,
}

impl<'a> Session<'a> {
    fn of(config: &'a OverlayConfig, soundboard: &'a [SoundboardBinding]) -> Self {
        Self {
            shortcuts: &config.shortcuts,
            media_bindings: &config.media_bindings,
            soundboard,
            guest_mode: config.guest_mode,
        }
    }

    /// Everything that could be registered, guest mode ignored.
    fn wanted(&self) -> Vec<Wanted> {
        plan::wanted(self.shortcuts, self.media_bindings, self.soundboard)
    }

    /// What this session registers.
    fn desired(&self) -> Vec<Wanted> {
        plan::for_session(self.wanted(), self.guest_mode)
    }
}

/// `settings_set`: the settings shortcuts go from `session.shortcuts` to
/// `next`. If a changed one cannot be registered, the previous registrations
/// come back and its field is reported.
fn replace_settings(
    registry: &mut Registry,
    os: &mut impl Registrar,
    session: Session<'_>,
    next: &ShortcutSettings,
) -> Result<(), ShortcutError> {
    if session.shortcuts == next {
        return Ok(());
    }
    let changed = changed_fields(session.shortcuts, next);
    let desired = Session {
        shortcuts: next,
        ..session
    }
    .desired();
    registry
        .apply_strict(os, desired, |entry| {
            entry.field.is_some_and(|field| changed.contains(&field))
        })
        .map_err(|failures| settings_error(&failures[0]))
}

/// `media_board_set_bindings`, legacy `applyMediaBindings` semantics: in
/// guest mode nothing is registered and the bindings are dropped; otherwise a
/// new binding taken by another shortcut (at input) or refused by the OS
/// keeps the previous ones.
fn replace_media_bindings(
    registry: &mut Registry,
    os: &mut impl Registrar,
    session: Session<'_>,
    next: &MediaBindings,
) -> MediaBindingsApplyResult {
    if session.guest_mode {
        // A guest registers no board media (`plan::for_session`) and checks
        // nothing against them: they are dropped, not refused.
        registry.apply(os, session.desired());
        tracing::info!("mode invité : aucun raccourci du board média enregistré");
        return MediaBindingsApplyResult::success(MediaBindings::default(), Vec::new());
    }

    let taken = taken_bindings(&session.wanted(), session.media_bindings, next);
    if !taken.is_empty() {
        tracing::warn!(?taken, "raccourcis du board média déjà utilisés");
        return MediaBindingsApplyResult {
            ok: false,
            applied_bindings: registry.media_bindings(),
            failed_accelerators: taken,
        };
    }

    let desired = Session {
        media_bindings: next,
        ..session
    }
    .desired();
    match registry.apply_strict(os, desired, |entry| entry.source == Source::MediaBinding) {
        Ok(()) => MediaBindingsApplyResult::success(registry.media_bindings(), Vec::new()),
        Err(failures) => {
            tracing::warn!(
                failed = failures.len(),
                "bindings restaurés après échec en mode strict"
            );
            MediaBindingsApplyResult {
                ok: false,
                applied_bindings: registry.media_bindings(),
                failed_accelerators: failures
                    .into_iter()
                    .map(|failure| failure.wanted.accelerator)
                    .collect(),
            }
        }
    }
}

/// `soundboard_check_accelerator` over everything wanted: an accelerator
/// that does not parse is an error, not a free combination.
fn checked_accelerator(
    all: &[Wanted],
    accelerator: &str,
    item_id: Option<&str>,
    category_id: Option<&str>,
) -> Result<AcceleratorCheck, String> {
    if parse_accelerator(accelerator).is_none() {
        return Err("raccourci invalide ou non pris en charge".to_string());
    }
    Ok(plan::check_accelerator(
        all,
        accelerator,
        item_id,
        category_id,
    ))
}

/// Runs one apply; the lost shortcuts come back when their list changed, so
/// the board only hears about real changes.
fn apply_and_report<R: Registrar, T>(
    registry: &mut Registry,
    os: &mut R,
    apply: impl FnOnce(&mut Registry, &mut R) -> T,
) -> (T, Option<Vec<ConflictView>>) {
    let before = views(registry);
    let result = apply(registry, os);
    let after = views(registry);
    let changed = (before != after).then_some(after);
    (result, changed)
}

fn views(registry: &Registry) -> Vec<ConflictView> {
    registry.conflicts().iter().map(Conflict::view).collect()
}

// --- Tauri glue ------------------------------------------------------------

/// The plugin's global shortcuts.
struct TauriOs<'a>(&'a AppHandle<Wry>);

impl Registrar for TauriOs<'_> {
    fn register(&mut self, accelerator: &str) -> Result<(), String> {
        self.0
            .global_shortcut()
            .register(accelerator)
            .map_err(|error| error.to_string())
    }

    fn unregister(&mut self, accelerator: &str) {
        if let Err(error) = self.0.global_shortcut().unregister(accelerator) {
            tracing::debug!(accelerator, %error, "raccourci non désenregistré");
        }
    }
}

/// The shell's registry (managed state).
#[derive(Default)]
struct Shortcuts(Mutex<Registry>);

fn with_registry<T>(
    app: &AppHandle<Wry>,
    f: impl FnOnce(&mut Registry, &mut TauriOs<'_>) -> T,
) -> T {
    if app.try_state::<Shortcuts>().is_none() {
        app.manage(Shortcuts::default());
    }
    let shortcuts = app.state::<Shortcuts>();
    let mut registry = shortcuts.0.lock().unwrap_or_else(PoisonError::into_inner);
    f(&mut registry, &mut TauriOs(app))
}

/// Runs one apply, then keeps the registered media bindings and the board's
/// list of lost shortcuts in step.
fn reconcile<T>(
    app: &AppHandle<Wry>,
    apply: impl FnOnce(&mut Registry, &mut TauriOs<'_>) -> T,
) -> T {
    let (result, lost, media) = with_registry(app, |registry, os| {
        let (result, lost) = apply_and_report(registry, os, apply);
        (result, lost, registry.media_bindings())
    });
    app.state::<AppState>().set_active_bindings(media);
    if let Some(conflicts) = lost {
        tracing::info!(
            lost = conflicts.len(),
            "raccourcis globaux perdus : liste mise à jour"
        );
        if let Err(error) = crate::events::emit_shortcut_conflicts(app, &conflicts) {
            tracing::debug!(%error, "échec d'émission overlay://shortcut-conflicts");
        }
    }
    result
}

/// Re-applies every global shortcut from the configuration and the active
/// soundboard: at startup, after a session change (`welcome`, guest mode,
/// pairing purge, guild switch) and after each soundboard sync. The work runs
/// on the main thread (right away when called from there).
pub fn reapply_for_session(app: &AppHandle<Wry>) {
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || reapply_now(&handle)) {
        tracing::warn!(%error, "raccourcis non réappliqués : thread principal indisponible");
    }
}

fn reapply_now(app: &AppHandle<Wry>) {
    let config = app.state::<AppState>().config_snapshot();
    let soundboard = crate::soundboard::bindings(app);
    let desired = Session::of(&config, &soundboard).desired();
    let (registered, lost) = reconcile(app, |registry, os| {
        registry.apply(os, desired);
        (registry.active().len(), registry.conflicts().len())
    });
    tracing::info!(
        registered,
        lost,
        guest_mode = config.guest_mode,
        "raccourcis globaux réappliqués"
    );
}

/// Registers every global shortcut at startup.
pub fn restore_bindings(app: &AppHandle<Wry>) {
    reapply_for_session(app);
}

/// Replaces the settings shortcuts transactionally (`settings_set`, main
/// thread): see [`replace_settings`].
pub fn replace_configured_shortcuts(
    app: &AppHandle<Wry>,
    previous: &ShortcutSettings,
    next: &ShortcutSettings,
) -> Result<(), ShortcutError> {
    let config = app.state::<AppState>().config_snapshot();
    let soundboard = crate::soundboard::bindings(app);
    // `previous`, not the saved settings: when `settings_set` rolls back, the
    // configuration still holds `next` while the registry holds `previous`.
    let session = Session {
        shortcuts: previous,
        ..Session::of(&config, &soundboard)
    };
    reconcile(app, |registry, os| {
        replace_settings(registry, os, session, next)
    })
}

/// Applies the board's media bindings (`media_board_set_bindings`, main
/// thread): see [`replace_media_bindings`]. Saved on success.
pub fn apply_media_bindings(app: &AppHandle<Wry>, next: MediaBindings) -> MediaBindingsApplyResult {
    let config = app.state::<AppState>().config_snapshot();
    let soundboard = crate::soundboard::bindings(app);
    let next = normalize_media_bindings(&next);
    let result = reconcile(app, |registry, os| {
        replace_media_bindings(registry, os, Session::of(&config, &soundboard), &next)
    });
    if result.ok {
        save_media_bindings(app, result.applied_bindings.clone());
    }
    result
}

fn save_media_bindings(app: &AppHandle<Wry>, bindings: MediaBindings) {
    if let Err(error) = app.state::<AppState>().update_config(|config| {
        config.media_bindings = bindings;
    }) {
        tracing::warn!(%error, "échec de sauvegarde des bindings du board média");
    }
}

/// `soundboard_check_accelerator`: the owner of `accelerator`, if any, the
/// edited sound or category left out.
pub fn check_accelerator(
    app: &AppHandle<Wry>,
    accelerator: &str,
    item_id: Option<&str>,
    category_id: Option<&str>,
) -> Result<AcceleratorCheck, String> {
    let config = app.state::<AppState>().config_snapshot();
    let soundboard = crate::soundboard::bindings(app);
    let all = Session::of(&config, &soundboard).wanted();
    checked_accelerator(&all, accelerator, item_id, category_id)
}

/// `shortcut_conflicts_get`: the shortcuts that lost at the last apply.
pub fn conflicts(app: &AppHandle<Wry>) -> Vec<ConflictView> {
    with_registry(app, |registry, _| views(registry))
}

/// Runs the action of the pressed shortcut's owner.
pub fn handle_shortcut_pressed(app: &AppHandle<Wry>, shortcut: &Shortcut) {
    let action = with_registry(app, |registry, _| {
        registry.action_for(&Key::Shortcut(shortcut.id()))
    });
    match action {
        Some(action) => run_action(app, action),
        None => tracing::debug!(
            shortcut = %shortcut.into_string(),
            "raccourci global sans action associée"
        ),
    }
}

fn run_action(app: &AppHandle<Wry>, action: Action) {
    let config = app.state::<AppState>().config_snapshot();
    if !action.runs(config.enabled, config.guest_mode) {
        tracing::debug!(
            ?action,
            "raccourci global ignoré : overlay désactivé ou mode invité"
        );
        return;
    }
    match action {
        Action::ManualReload => {
            if let Some(window) = app.get_webview_window(OVERLAY_LABEL) {
                if let Err(error) = window.eval("window.location.reload()") {
                    tracing::warn!(%error, "échec du rechargement de l'overlay");
                }
            }
        }
        Action::OpenBoard => {
            crate::windows::show_board(app);
            tracing::info!("ouverture de la board demandée par le raccourci global");
        }
        Action::MuteAll => {
            crate::tray::toggle_general_mute(app);
            crate::tray::refresh_tray(app);
        }
        Action::Stop => {
            let sent = crate::commands::stop_active_media(app);
            tracing::info!(sent, "arrêt de lecture demandé par le raccourci global");
        }
        Action::StopLocal => {
            let stopped = crate::commands::stop_local_playback(app);
            tracing::info!(stopped, "arrêt local demandé par le raccourci global");
        }
        Action::TriggerMedia { item_id } => {
            let sent = ws::send_command(
                app,
                NetCommand::Send(ClientMessage::MediaTrigger(MediaTriggerPayload {
                    item_id: item_id.clone(),
                    trigger: MediaTrigger::Shortcut,
                    // A global shortcut has no detail window: send an explicit
                    // empty caption so a legacy stored message is not replayed.
                    // `None` stays reserved for older clients that omit it.
                    message: Some(String::new()),
                })),
            );
            tracing::info!(item_id = %item_id, sent, "déclenchement de média du board demandé");
        }
        Action::Soundboard(action) => crate::soundboard::dispatch(app, action),
        Action::SaveReplay => crate::recorder::save_from_shortcut(app),
    }
}

/// Désenregistre tous les raccourcis (utilisé à la fermeture).
pub fn unregister_all(app: &AppHandle<Wry>) {
    with_registry(app, |registry, _| *registry = Registry::default());
    if let Err(error) = app.global_shortcut().unregister_all() {
        tracing::warn!(%error, "échec de désenregistrement global des raccourcis");
    }
}
