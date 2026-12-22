//! Device settings removed from the tray menu.
//!
//! These operations (autostart, text display, display selection, volume) are
//! no longer exposed in the compact tray menu. They remain available from Rust,
//! with unchanged behaviour, for the board Settings page.

use tauri::{AppHandle, Manager, Runtime, Wry};

use crate::display::{self, DisplayInfo};
use crate::events;
use crate::state::AppState;
use crate::windows;

pub fn display_label(selected: Option<&DisplayInfo>, displays: &[DisplayInfo]) -> String {
    match selected {
        Some(display) => format!(
            "Écran sélectionné : {}",
            display::format_display_menu_label(display)
        ),
        None if displays.is_empty() => "Écran sélectionné : aucun écran détecté".to_string(),
        None => "Écran sélectionné : écran principal".to_string(),
    }
}

pub fn volume_label(volume: f64) -> String {
    format!("Volume audio ({:.0} %)", (volume * 100.0).round())
}

pub fn autostart_enabled<R: Runtime>(app: &AppHandle<R>) -> bool {
    use tauri_plugin_autostart::ManagerExt as AutostartExt;
    app.autolaunch().is_enabled().unwrap_or(false)
}

pub fn set_autostart<R: Runtime>(app: &AppHandle<R>, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt as AutostartExt;
    let manager = app.autolaunch();
    let result = if enabled {
        manager.enable()
    } else {
        manager.disable()
    };
    result.map_err(|error| error.to_string())?;
    tracing::info!(enabled, "démarrage automatique modifié");
    Ok(())
}

/// Start with Windows, as Windows knows it.
pub trait StartWithWindows {
    fn enabled(&self) -> bool;
    fn set(&self, enabled: bool) -> Result<(), String>;
}

impl<R: Runtime> StartWithWindows for AppHandle<R> {
    fn enabled(&self) -> bool {
        autostart_enabled(self)
    }

    fn set(&self, enabled: bool) -> Result<(), String> {
        set_autostart(self, enabled)
    }
}

/// Puts the start with Windows in the `wanted` state, and returns the previous
/// one when it changed.
///
/// The comparison is with Windows, not with `config.json`: the installer and
/// the Task Manager turn it on and off without LiveChat knowing.
pub fn apply_autostart(
    windows: &impl StartWithWindows,
    wanted: Option<bool>,
) -> Result<Option<bool>, String> {
    let Some(wanted) = wanted else {
        return Ok(None);
    };
    let previous = windows.enabled();
    if previous == wanted {
        return Ok(None);
    }
    windows.set(wanted)?;
    Ok(Some(previous))
}

pub fn toggle_autostart(app: &AppHandle<Wry>) {
    let enabled = !autostart_enabled(app);
    if let Err(error) = set_autostart(app, enabled) {
        tracing::warn!(%error, "échec de modification du démarrage automatique");
    }
}

pub(crate) fn publish_settings(app: &AppHandle<Wry>) {
    let state = app.state::<AppState>();
    if let Err(error) = events::emit_settings(app, &state.view()) {
        tracing::debug!(%error, "échec d'émission overlay://settings");
    }
    if let Err(error) = events::emit_device_settings(app) {
        tracing::debug!(%error, "échec d'émission overlay://device-settings");
    }
}

pub fn toggle_show_text(app: &AppHandle<Wry>) {
    let state = app.state::<AppState>();
    let updated = state.update_config(|config| config.show_text = !config.show_text);
    match updated {
        Ok(config) => {
            tracing::info!(show_text = config.show_text, "affichage du texte modifié");
            publish_settings(app);
        }
        Err(error) => tracing::warn!(%error, "échec de sauvegarde de `showText`"),
    }
}

pub fn select_display(app: &AppHandle<Wry>, index: usize) {
    let (displays, _primary) = windows::collect_displays(app);
    let Some(target_display) = displays.get(index).cloned() else {
        tracing::warn!(index, "écran inconnu sélectionné depuis le tray");
        return;
    };
    let state = app.state::<AppState>();
    let selection = display::DisplaySelection::from_display(&target_display);
    let result = state.update_config(|config| {
        config.display_index = selection.display_index;
        config.display_key = selection.display_key.clone();
        config.display_label = selection.display_label.clone();
        config.display_hardware_id = selection.display_hardware_id.clone();
    });
    match result {
        Ok(_) => {
            tracing::info!(display_key = %target_display.key(), "écran sélectionné depuis le tray");
            let _positioned = windows::position_overlay_on_selected_display(app);
            publish_settings(app);
        }
        Err(error) => tracing::warn!(%error, "échec de sauvegarde de l'écran sélectionné"),
    }
}

pub fn adjust_volume(app: &AppHandle<Wry>, delta: f64) {
    let state = app.state::<AppState>();
    let result =
        state.update_config(|config| config.volume = (config.volume + delta).clamp(0.0, 1.0));
    match result {
        Ok(config) => {
            tracing::info!(volume = config.volume, "volume modifié depuis le tray");
            publish_settings(app);
        }
        Err(error) => tracing::warn!(%error, "échec de sauvegarde du volume"),
    }
}

pub fn reset_volume(app: &AppHandle<Wry>) {
    let state = app.state::<AppState>();
    match state.update_config(|config| config.volume = 1.0) {
        Ok(config) => {
            tracing::info!(volume = config.volume, "volume réinitialisé");
            publish_settings(app);
        }
        Err(error) => tracing::warn!(%error, "échec de sauvegarde du volume"),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::{apply_autostart, StartWithWindows};

    /// A Windows whose `Run` entry is a field, and which records what LiveChat
    /// asked for.
    struct FakeWindows {
        enabled: bool,
        refuses: bool,
        asked: RefCell<Vec<bool>>,
    }

    impl FakeWindows {
        fn new(enabled: bool) -> Self {
            Self {
                enabled,
                refuses: false,
                asked: RefCell::new(Vec::new()),
            }
        }
    }

    impl StartWithWindows for FakeWindows {
        fn enabled(&self) -> bool {
            self.enabled
        }

        fn set(&self, enabled: bool) -> Result<(), String> {
            self.asked.borrow_mut().push(enabled);
            if self.refuses {
                Err("accès refusé".to_string())
            } else {
                Ok(())
            }
        }
    }

    /// The real plugin, on an app without a window. Linux only: on a Windows
    /// machine, a test cut short would leave itself in the user's startup.
    #[cfg(target_os = "linux")]
    #[test]
    fn autostart_of_the_app_is_the_entry_of_the_system() {
        let name = format!("livechat-autostart-test-{}", std::process::id());
        let app = tauri::test::mock_builder()
            .plugin(
                tauri_plugin_autostart::Builder::new()
                    .app_name(name)
                    .build(),
            )
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("the app is built");
        let system = tauri_plugin_autostart::ManagerExt::autolaunch(&app);

        assert_eq!(apply_autostart(app.handle(), Some(true)), Ok(Some(false)));
        assert!(system.is_enabled().expect("the entry is readable"));
        assert_eq!(apply_autostart(app.handle(), Some(true)), Ok(None));
        assert_eq!(apply_autostart(app.handle(), Some(false)), Ok(Some(true)));
        assert!(!system.is_enabled().expect("the entry is readable"));
    }

    /// The installer turned it on: `config.json` still says off, and the
    /// switch of the settings must turn it off all the same.
    #[test]
    fn autostart_enabled_outside_the_app_can_be_turned_off() {
        let windows = FakeWindows::new(true);
        assert_eq!(apply_autostart(&windows, Some(false)), Ok(Some(true)));
        assert_eq!(*windows.asked.borrow(), [false]);
    }

    #[test]
    fn autostart_disabled_outside_the_app_can_be_turned_on() {
        let windows = FakeWindows::new(false);
        assert_eq!(apply_autostart(&windows, Some(true)), Ok(Some(false)));
        assert_eq!(*windows.asked.borrow(), [true]);
    }

    #[test]
    fn autostart_already_in_the_wanted_state_is_left_alone() {
        for state in [true, false] {
            let windows = FakeWindows::new(state);
            assert_eq!(apply_autostart(&windows, Some(state)), Ok(None));
            assert!(windows.asked.borrow().is_empty());
        }
    }

    /// Any other setting is saved without touching the `Run` entry.
    #[test]
    fn autostart_is_left_alone_when_the_board_does_not_ask() {
        for state in [true, false] {
            let windows = FakeWindows::new(state);
            assert_eq!(apply_autostart(&windows, None), Ok(None));
            assert!(windows.asked.borrow().is_empty());
        }
    }

    #[test]
    fn autostart_refused_by_windows_is_reported() {
        let windows = FakeWindows {
            refuses: true,
            ..FakeWindows::new(false)
        };
        assert_eq!(
            apply_autostart(&windows, Some(true)),
            Err("accès refusé".to_string())
        );
    }
}
