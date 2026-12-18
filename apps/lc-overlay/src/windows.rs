//! Cycle de vie et politiques des deux fenêtres du shell :
//! `overlay` (plein écran transparent, click-through, topmost) et `board`
//! (1400×880, ramenée à 4/5 d'un écran trop petit pour elle ; elle porte aussi
//! l'appairage).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use tauri::utils::config::WindowConfig;
use tauri::{
    AppHandle, LogicalSize, Manager, PhysicalPosition, PhysicalSize, Url, Webview, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, WindowEvent, Wry,
};

use crate::config::OverlayConfig;
use crate::display::{self, DisplayInfo, DisplaySelection, OverlayGeometry, SelectionSource};
use crate::net::upload::UploadRegistry;
use crate::state::AppState;
#[cfg(windows)]
use crate::win32;

pub const OVERLAY_LABEL: &str = "overlay";
pub const BOARD_LABEL: &str = "board";

/// Même cadence que le legacy Electron (`setInterval(..., 2000)`).
pub const KEEP_ON_TOP_INTERVAL: Duration = Duration::from_secs(2);

fn window(app: &AppHandle<Wry>, label: &str) -> Option<WebviewWindow<Wry>> {
    app.get_webview_window(label)
}

/// Décision pure d'affichage de l'overlay : il ne doit être visible que si
/// l'utilisateur l'a activé **et** si l'appareil est appairé (AUD-A6-006).
/// Sans appairage, aucun job ne peut arriver ; afficher la fenêtre ne ferait
/// qu'exposer un cadre topmost inutile.
pub fn overlay_should_show(config: &OverlayConfig) -> bool {
    config.enabled && config.has_pairing_config()
}

/// Applique la décision [`overlay_should_show`] à l'état courant.
fn overlay_should_show_now(app: &AppHandle<Wry>) -> bool {
    overlay_should_show(&app.state::<AppState>().config_snapshot())
}

/// What to do with the board's layer after a foreground change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardLayer {
    /// Above the topmost overlay.
    Float,
    /// Back to an ordinary window, right behind the new foreground one.
    Settle,
    /// Nothing to change.
    Keep,
}

/// The board floats above the overlay only while it is visible and in the
/// foreground: the only time the user works in it while a full-screen media
/// covers the screen. As soon as another window comes to the front, a floating
/// board becomes an ordinary window again.
pub fn board_layer(visible: bool, foreground: bool, floating: bool) -> BoardLayer {
    if visible && foreground {
        BoardLayer::Float
    } else if floating {
        BoardLayer::Settle
    } else {
        BoardLayer::Keep
    }
}

/// Nom court Windows du moniteur (affichage seul, jamais persisté).
#[cfg(windows)]
fn display_short_name(device: Option<&str>) -> Option<String> {
    device.and_then(crate::win32::display_short_name)
}

#[cfg(not(windows))]
fn display_short_name(_device: Option<&str>) -> Option<String> {
    None
}

/// Identité matérielle du moniteur (EDID), la seule stable entre les démarrages.
#[cfg(windows)]
fn display_hardware_id(device: Option<&str>) -> Option<String> {
    device.and_then(crate::win32::display_hardware_id)
}

#[cfg(not(windows))]
fn display_hardware_id(_device: Option<&str>) -> Option<String> {
    None
}

/// Liste les moniteurs visibles avec leur index Tauri et l'index du primaire.
pub fn collect_displays(app: &AppHandle<Wry>) -> (Vec<DisplayInfo>, Option<usize>) {
    let monitors = match app.available_monitors() {
        Ok(monitors) => monitors,
        Err(error) => {
            tracing::warn!(%error, "impossible d'énumérer les écrans");
            return (Vec::new(), None);
        }
    };
    let primary = app.primary_monitor().ok().flatten();
    let primary_geometry = primary.as_ref().map(|monitor| {
        (
            monitor.position().x,
            monitor.position().y,
            monitor.size().width,
            monitor.size().height,
        )
    });
    let displays = monitors
        .iter()
        .enumerate()
        .map(|(index, monitor)| {
            DisplayInfo::new(
                index,
                monitor.name().cloned(),
                monitor.position().x,
                monitor.position().y,
                monitor.size().width,
                monitor.size().height,
                monitor.scale_factor(),
            )
            .with_short_name(display_short_name(monitor.name().map(String::as_str)))
            .with_hardware_id(display_hardware_id(monitor.name().map(String::as_str)))
        })
        .collect::<Vec<_>>();
    let primary_index = primary_geometry.and_then(|geometry| {
        monitors.iter().position(|monitor| {
            (
                monitor.position().x,
                monitor.position().y,
                monitor.size().width,
                monitor.size().height,
            ) == geometry
        })
    });
    (displays, primary_index)
}

/// Mémoire de sélection à écrire dans la configuration (uniquement si changé).
///
/// Seule une sélection sûre est enregistrée ([`SelectionSource::is_confident`]) :
/// un repli (index, primaire, premier) positionne l'overlay mais ne doit jamais
/// remplacer l'écran configuré. L'écran peut simplement ne pas être encore
/// énuméré au démarrage (écran virtuel qui s'attache, moniteur en veille) ;
/// persister le repli écrasait définitivement le choix de l'utilisateur.
fn persist_display_selection(
    app: &AppHandle<Wry>,
    target: &DisplayInfo,
    source: SelectionSource,
    config: &OverlayConfig,
) {
    let target_key = target.key();
    if !source.is_confident() {
        tracing::warn!(
            configured_key = ?config.display_key,
            %target_key,
            ?source,
            "écran configuré introuvable : positionnement de secours, sélection non enregistrée"
        );
        return;
    }
    let selection = DisplaySelection::from_display(target);
    // Un EDID illisible ne doit ni effacer l'identité déjà connue du même
    // écran, ni faire hériter un autre écran de l'identité précédente.
    let hardware_id = match selection.display_hardware_id.clone() {
        Some(hardware_id) => Some(hardware_id),
        None if config.display_key == selection.display_key => config.display_hardware_id.clone(),
        None => None,
    };
    let already_saved = config.display_index == selection.display_index
        && config.display_key == selection.display_key
        && config.display_label == selection.display_label
        && config.display_hardware_id == hardware_id;
    if already_saved {
        return;
    }
    let state = app.state::<AppState>();
    if let Err(error) = state.update_config(|config| {
        config.display_index = selection.display_index;
        config.display_key = selection.display_key.clone();
        config.display_label = selection.display_label.clone();
        config.display_hardware_id = hardware_id.clone();
    }) {
        tracing::warn!(%error, "échec de persistance de l'écran sélectionné");
    }
}

/// Applique une géométrie physique à la fenêtre overlay.
fn apply_overlay_geometry(window: &WebviewWindow<Wry>, geometry: OverlayGeometry) {
    if let Err(error) = window.set_size(PhysicalSize::new(geometry.width, geometry.height)) {
        tracing::warn!(%error, "échec set_size overlay");
    }
    if let Err(error) = window.set_position(PhysicalPosition::new(geometry.x, geometry.y)) {
        tracing::warn!(%error, "échec set_position overlay");
    }
}

/// Géométrie physique actuelle de la fenêtre overlay, quand Windows la rapporte.
fn overlay_geometry(window: &WebviewWindow<Wry>) -> Option<OverlayGeometry> {
    let (Ok(position), Ok(size)) = (window.outer_position(), window.inner_size()) else {
        return None;
    };
    Some(OverlayGeometry::new(
        position.x,
        position.y,
        size.width,
        size.height,
    ))
}

/// Positionne l'overlay sur l'écran résolu, quitte à ce que ce soit un repli.
///
/// Au démarrage et sur un choix explicite, l'écran résolu est adopté tel quel :
/// la fenêtre vient d'être créée (rectangle par défaut), ou l'utilisateur vient
/// de désigner un écran. C'est le tick de `sync_overlay_geometry` qui, lui,
/// refuse de suivre un repli tant que la fenêtre est encore posée sur un écran.
fn position_overlay(app: &AppHandle<Wry>, persist: bool) -> Option<DisplayInfo> {
    let Some(window) = window(app, OVERLAY_LABEL) else {
        tracing::warn!("fenêtre overlay absente");
        return None;
    };
    let (displays, primary_index) = collect_displays(app);
    if displays.is_empty() {
        tracing::warn!("aucun écran disponible");
        return None;
    }
    let config = app.state::<AppState>().config_snapshot();
    let selected = display::resolve_display(&config, &displays, primary_index)?;
    let target = displays.get(selected.index)?.clone();
    let geometry = OverlayGeometry::from_display(&target);
    apply_overlay_geometry(&window, geometry);
    tracing::info!(
        display_index = target.index,
        display_key = %target.key(),
        ?selected.source,
        x = geometry.x,
        y = geometry.y,
        width = geometry.width,
        height = geometry.height,
        "overlay positionné sur l'écran sélectionné"
    );
    if persist {
        persist_display_selection(app, &target, selected.source, &config);
    }
    Some(target)
}

/// Positionne et dimensionne l'overlay sur l'écran sélectionné (choix explicite).
pub fn position_overlay_on_selected_display(app: &AppHandle<Wry>) -> Option<DisplayInfo> {
    position_overlay(app, true)
}

/// Re-places the overlay after `settings_set` already persisted the selection.
pub fn position_overlay_without_persisting(app: &AppHandle<Wry>) -> Option<DisplayInfo> {
    position_overlay(app, false)
}

/// Re-fits the overlay to its screen when the screen changed under it.
///
/// Windows leaves a running window at its old geometry when the resolution
/// changes or the displays are rearranged. The media is centred in the window,
/// so it then lands shifted, or completely outside the screen. The topmost
/// guard calls this every tick: a change is followed within the interval,
/// whether the overlay is visible or not (a reactivation must start on the
/// right screen too).
fn sync_overlay_geometry(app: &AppHandle<Wry>) -> bool {
    let Some(window) = window(app, OVERLAY_LABEL) else {
        return false;
    };
    let (displays, primary_index) = collect_displays(app);
    if displays.is_empty() {
        return false;
    }
    let config = app.state::<AppState>().config_snapshot();
    let Some(selected) = display::resolve_display(&config, &displays, primary_index) else {
        return false;
    };
    let Some(target) = displays.get(selected.index) else {
        return false;
    };
    let Some(current) = overlay_geometry(&window) else {
        return false;
    };
    let Some(target_geometry) = display::next_overlay_geometry(
        current,
        target,
        selected.source,
        &displays,
        display::has_recorded_selection(&config),
    ) else {
        // Rien à déplacer. Deux cas : la fenêtre est déjà à sa place, ou un
        // repli vient d'être refusé pour ne pas l'arracher à son écran. Le
        // second mérite une trace : c'est lui qui explique un écran qui ne
        // revient pas tout de suite, sans qu'aucun déplacement n'ait eu lieu.
        if !selected.source.is_confident() && display::is_on_a_display(current, &displays) {
            tracing::debug!(
                display_index = target.index,
                ?selected.source,
                "écran configuré absent de l'énumération : overlay maintenu là où il est"
            );
        }
        // Une sélection sûre reste mémorisée même sans déplacement : une clé
        // périmée (écrans qui ont échangé leurs places) ou une sélection de
        // l'ère Electron se répare au tick, sans attendre que la géométrie
        // change — sinon le prochain démarrage repart de rien.
        if selected.source.is_confident() {
            persist_display_selection(app, target, selected.source, &config);
        }
        return false;
    };
    tracing::debug!(
        display_index = target.index,
        ?selected.source,
        "écran modifié pendant l'exécution : overlay repositionné"
    );
    apply_overlay_geometry(&window, target_geometry);
    // A `displayKey` carries the size: keeping the old one would send the next
    // launch back to the previous geometry. `persist_display_selection` only
    // rewrites a confident selection, never a fallback.
    persist_display_selection(app, target, selected.source, &config);
    true
}

/// Applies click-through, non-focusable, topmost and Win32 overlay policies,
/// or the placement ones while the display zone is being placed.
fn apply_window_policies(window: &WebviewWindow<Wry>) {
    if crate::placement::is_active() {
        apply_placement_policies(window);
        return;
    }
    let tauri_results = [
        (
            "set_ignore_cursor_events",
            window.set_ignore_cursor_events(true),
        ),
        ("set_focusable", window.set_focusable(false)),
        ("set_always_on_top", window.set_always_on_top(true)),
        ("set_skip_taskbar", window.set_skip_taskbar(true)),
    ];
    for (call, result) in tauri_results {
        if let Err(error) = result {
            tracing::warn!(call, %error, "échec d'application d'une politique de fenêtre");
        }
    }

    #[cfg(windows)]
    match window.hwnd() {
        Ok(hwnd) => {
            let before = win32::ex_style(hwnd);
            let after = win32::ensure_overlay_ex_style(hwnd);
            tracing::info!(
                before = %win32::describe_ex_style(before),
                after = %win32::describe_ex_style(after),
                "styles étendus overlay appliqués"
            );
        }
        Err(error) => tracing::warn!(%error, "hwnd overlay indisponible"),
    }
}

/// Placement: the overlay takes the mouse and the keyboard on its screen,
/// still topmost and out of the taskbar.
fn apply_placement_policies(window: &WebviewWindow<Wry>) {
    let tauri_results = [
        (
            "set_ignore_cursor_events",
            window.set_ignore_cursor_events(false),
        ),
        ("set_focusable", window.set_focusable(true)),
        ("set_always_on_top", window.set_always_on_top(true)),
        ("set_skip_taskbar", window.set_skip_taskbar(true)),
    ];
    for (call, result) in tauri_results {
        if let Err(error) = result {
            tracing::warn!(call, %error, "échec d'une politique de placement");
        }
    }
    #[cfg(windows)]
    match window.hwnd() {
        Ok(hwnd) => win32::clear_click_through(hwnd),
        Err(error) => tracing::warn!(%error, "hwnd overlay indisponible (placement)"),
    }
}

/// Shows the overlay as a clickable, focused window for the zone placement.
pub fn enter_placement(app: &AppHandle<Wry>) {
    let Some(window) = window(app, OVERLAY_LABEL) else {
        tracing::warn!("fenêtre overlay absente au placement");
        return;
    };
    apply_window_policies(&window);
    reveal(app, OVERLAY_LABEL, true);
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        if let Err(error) = win32::reassert_topmost(hwnd) {
            tracing::warn!(%error, "échec topmost au placement");
        }
    }
}

/// Back to the click-through overlay, hidden again when it is turned off.
pub fn exit_placement(app: &AppHandle<Wry>) {
    let Some(window) = window(app, OVERLAY_LABEL) else {
        return;
    };
    apply_window_policies(&window);
    if !overlay_should_show_now(app) {
        hide_overlay(app);
    }
}

/// Applique les politiques de l'overlay (click-through, topmost, styles Win32)
/// puis l'affiche sans lui donner le focus.
pub fn apply_overlay_flags(app: &AppHandle<Wry>) {
    let Some(window) = window(app, OVERLAY_LABEL) else {
        tracing::warn!("fenêtre overlay absente");
        return;
    };
    apply_window_policies(&window);

    if !overlay_should_show_now(app) {
        // AUD-A6-006 : `enabled=false` (ou appareil non appairé) ⇒ la fenêtre
        // reste masquée, aucune lecture, aucun topmost.
        if let Err(error) = window.hide() {
            tracing::warn!(%error, "échec hide overlay (overlay désactivé)");
        }
        tracing::debug!("overlay désactivé ou non appairé : fenêtre masquée");
        return;
    }

    if let Err(error) = window.show() {
        tracing::warn!(%error, "échec show overlay");
    }

    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        if let Err(error) = win32::reassert_topmost(hwnd) {
            tracing::warn!(%error, "échec réaffirmation topmost initiale");
        }
    }
}

/// Shows the overlay for the local settings preview, including when the device
/// is not paired or the overlay is muted. This is only used by
/// `settings_test_media`; no server event is involved.
pub fn show_overlay_preview(app: &AppHandle<Wry>) {
    let Some(window) = window(app, OVERLAY_LABEL) else {
        tracing::warn!("fenêtre overlay absente pendant l'aperçu");
        return;
    };
    apply_window_policies(&window);
    reveal(app, OVERLAY_LABEL, false);
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        if let Err(error) = win32::reassert_topmost(hwnd) {
            tracing::warn!(%error, "échec réaffirmation topmost de l'aperçu");
        }
    }
}

/// Maintient l'overlay au-dessus : réaffirme styles + `HWND_TOPMOST` toutes les 2 s.
pub fn spawn_topmost_guard(app: AppHandle<Wry>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(KEEP_ON_TOP_INTERVAL);
        let Some(window) = app.get_webview_window(OVERLAY_LABEL) else {
            break;
        };
        // A resolution change or a rearranged desktop leaves the window at its
        // old geometry: re-fit it before the topmost work, so the next play
        // already lands on the right screen.
        sync_overlay_geometry(&app);
        let placing = crate::placement::is_active();
        if !overlay_should_show_now(&app) && !placing {
            // Overlay désactivé : aucune réaffirmation topmost ni lecture.
            continue;
        }
        if let Err(error) = window.set_always_on_top(true) {
            tracing::debug!(%error, "set_always_on_top tick en échec");
        }
        #[cfg(windows)]
        match window.hwnd() {
            Ok(hwnd) => {
                // While the zone is placed, the overlay must stay clickable.
                if !placing {
                    let _styles = win32::ensure_overlay_ex_style(hwnd);
                }
                if let Err(error) = win32::reassert_topmost(hwnd) {
                    tracing::debug!(%error, "SetWindowPos topmost tick en échec");
                }
            }
            Err(error) => tracing::debug!(%error, "hwnd overlay perdu (tick)"),
        }

        // The overlay was just raised to the top of the topmost band: a board in
        // the foreground must go back above it, without touching the overlay.
        #[cfg(windows)]
        schedule_board_layer_sync(&app);
        #[cfg(not(windows))]
        if let Some(board) = app.get_webview_window(BOARD_LABEL) {
            let visible = board.is_visible().unwrap_or(false);
            let focused = board.is_focused().unwrap_or(false);
            if board_layer(visible, focused, false) == BoardLayer::Float {
                if let Err(error) = board.set_always_on_top(true) {
                    tracing::debug!(%error, "set_always_on_top board tick en échec");
                }
            }
        }
    });
}

/// Hides the window on close instead of destroying it. `on_hide` runs once the
/// window is hidden: the board closing is a good moment to look for updates.
fn hide_on_close(app: &AppHandle<Wry>, label: &str, on_hide: Option<fn(&AppHandle<Wry>)>) {
    let Some(window) = window(app, label) else {
        return;
    };
    let target = window.clone();
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            if let Err(error) = target.hide() {
                tracing::warn!(%error, "échec hide sur CloseRequested");
            }
            if target.label() == BOARD_LABEL {
                set_page_visible(&target, false);
            }
            if let Some(on_hide) = on_hide {
                on_hide(&handle);
            }
        }
    });
}

/// Floats the board above the overlay while it is the foreground window and
/// puts it back among ordinary windows as soon as another one is activated.
///
/// Follows the desktop's foreground window instead of Tauri's `Focused`
/// events: on Windows those come from WebView2's `GotFocus`/`LostFocus`, and
/// `LostFocus` is not raised when the user activates another application, so
/// the board stayed in front of the window just clicked.
#[cfg(windows)]
fn track_board_layer(app: &AppHandle<Wry>) {
    let handle = app.clone();
    if !win32::watch_foreground(move |_foreground| schedule_board_layer_sync(&handle)) {
        tracing::warn!(
            "suivi du premier plan indisponible : le board ne passera pas devant l'overlay"
        );
    }
}

/// Le board passe au-dessus de l'overlay pendant qu'il a le focus, puis
/// redevient une fenêtre normale dès qu'il le perd.
#[cfg(not(windows))]
fn track_board_layer(app: &AppHandle<Wry>) {
    let Some(window) = window(app, BOARD_LABEL) else {
        tracing::warn!("fenêtre board absente");
        return;
    };
    let target = window.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::Focused(focused) = event {
            if let Err(error) = target.set_always_on_top(*focused) {
                tracing::debug!(%error, "échec set_always_on_top board");
            }
        }
    });
}

/// Runs [`sync_board_layer`] from the event loop.
///
/// The foreground hook may fire inside a nested message loop (WebView2
/// creation, a native dialog) where calling back into Tauri is not safe, so
/// the work is always posted from another thread; the topmost guard uses the
/// same path, which keeps both in order on the main thread.
#[cfg(windows)]
fn schedule_board_layer_sync(app: &AppHandle<Wry>) {
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let target = handle.clone();
        if let Err(error) = handle.run_on_main_thread(move || sync_board_layer(&target)) {
            tracing::debug!(%error, "synchronisation du plan du board impossible");
        }
    });
}

/// Applies [`board_layer`] for the current foreground window.
#[cfg(windows)]
fn sync_board_layer(app: &AppHandle<Wry>) {
    let Some(board) = app.get_webview_window(BOARD_LABEL) else {
        return;
    };
    let Ok(hwnd) = board.hwnd() else {
        return;
    };
    let visible = board.is_visible().unwrap_or(false);
    let foreground = win32::foreground_window() == Some(hwnd);
    match board_layer(visible, foreground, win32::is_topmost(hwnd)) {
        BoardLayer::Float => {
            // Keeps tao's own flag in step, then lifts the board above the
            // overlay, which the guard keeps at the top of the topmost band.
            if let Err(error) = board.set_always_on_top(true) {
                tracing::debug!(%error, "set_always_on_top board en échec");
            }
            if let Err(error) = win32::reassert_topmost(hwnd) {
                tracing::debug!(%error, "SetWindowPos topmost board en échec");
            }
            // Screen identification cards stay above the board (centred both)
            // for the few seconds they are shown.
            for (label, card) in app.webview_windows() {
                if !label.starts_with(IDENTIFY_LABEL_PREFIX) {
                    continue;
                }
                if let Ok(card_hwnd) = card.hwnd() {
                    if let Err(error) = win32::reassert_topmost(card_hwnd) {
                        tracing::debug!(label, %error, "carte d'identification sous le board");
                    }
                }
            }
        }
        BoardLayer::Settle => {
            // On the main thread Tauri applies this inline: its HWND_NOTOPMOST
            // lifts the board above every ordinary window, the one just
            // activated included, so it is moved right behind that one next.
            if let Err(error) = board.set_always_on_top(false) {
                tracing::debug!(%error, "retrait du topmost du board en échec");
            }
            if !win32::place_behind_foreground(hwnd) {
                tracing::debug!("board laissé devant : fenêtre au premier plan non éligible");
            }
        }
        BoardLayer::Keep => {}
    }
}

/// Les fenêtres du shell ne se détruisent pas à la fermeture : elles se cachent.
pub fn install_window_events(app: &AppHandle<Wry>) {
    install_board_window_events(app);
    // On Windows the board's layer follows a desktop-wide foreground hook,
    // installed once for every board window to come.
    #[cfg(windows)]
    track_board_layer(app);
    hide_on_close(app, OVERLAY_LABEL, None);
}

/// Events of the board window itself, installed again on a rebuilt board:
/// closing it hides it, and outside Windows its focus decides its layer.
fn install_board_window_events(app: &AppHandle<Wry>) {
    hide_on_close(app, BOARD_LABEL, Some(crate::updater::check_in_background));
    #[cfg(not(windows))]
    track_board_layer(app);
}

fn reveal(app: &AppHandle<Wry>, label: &str, focus: bool) {
    let Some(window) = window(app, label) else {
        tracing::warn!(label, "fenêtre absente au moment de l'affichage");
        return;
    };
    if window.is_minimized().unwrap_or(false) {
        if let Err(error) = window.unminimize() {
            tracing::warn!(label, %error, "échec unminimize");
        }
    }
    if let Err(error) = window.show() {
        tracing::warn!(label, %error, "échec show");
    }
    if focus {
        if let Err(error) = window.set_focus() {
            tracing::warn!(label, %error, "échec set_focus");
        }
    }
}

pub fn show_overlay(app: &AppHandle<Wry>) {
    if !overlay_should_show_now(app) {
        tracing::info!("affichage overlay ignoré : overlay désactivé ou appareil non appairé");
        hide_overlay(app);
        return;
    }
    reveal(app, OVERLAY_LABEL, false);
    apply_overlay_flags(app);
}

/// Masque l'overlay (utilisé au boot désactivé et lors du toggle tray).
pub fn hide_overlay(app: &AppHandle<Wry>) {
    if let Some(window) = window(app, OVERLAY_LABEL) {
        if let Err(error) = window.hide() {
            tracing::warn!(%error, "échec hide overlay");
        }
    }
}

/// Shows the board and checks for updates right away.
///
/// A board given back while it was closed (`board_release`) had its window
/// destroyed: it is built again first, where it stood. The show is announced
/// at once and done on the main thread, where the release destroys the window
/// too: a release cannot slip in before it and leave no board to show.
pub fn show_board(app: &AppHandle<Wry>) {
    app.state::<BoardPage>().begin_show();
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || show_board_now(&handle)) {
        tracing::warn!(%error, "affichage du board hors du thread principal");
        show_board_now(app);
    }
    crate::updater::check_in_background(app);
}

/// How the board gets on screen (see [`board_show_plan`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoardShow {
    /// The window is there with its page: show it.
    Show,
    /// The window is there but its page was given back: load it again.
    Reload,
    /// No window: build it again from the configuration.
    Rebuild,
}

/// How to show the board (pure, for tests). A released board has no window
/// any more: a hidden webview keeps the last frame it drew, with its tiles, in
/// WebView2's GPU process, so the release destroys the window instead of
/// hiding an empty page in it.
fn board_show_plan(window_exists: bool, released: bool) -> BoardShow {
    match (window_exists, released) {
        (true, false) => BoardShow::Show,
        (true, true) => BoardShow::Reload,
        (false, _) => BoardShow::Rebuild,
    }
}

fn show_board_now(app: &AppHandle<Wry>) {
    let released = app.state::<BoardPage>().finish_show();
    let existing = window(app, BOARD_LABEL);
    let board = match board_show_plan(existing.is_some(), released.is_some()) {
        BoardShow::Show => existing,
        BoardShow::Reload => {
            if let (Some(board), Some(released)) = (existing.as_ref(), released.as_ref()) {
                if let Err(error) = board.navigate(released.url.clone()) {
                    tracing::warn!(%error, "rechargement de la page du board impossible");
                }
            }
            existing
        }
        BoardShow::Rebuild => rebuild_board(app, released.as_ref()),
    };
    if let Some(board) = board {
        set_page_visible(&board, true);
    }
    reveal(app, BOARD_LABEL, true);
}

/// Builds the board window again from the configuration, hidden, back where it
/// stood when it was released, on the page it showed.
fn rebuild_board(
    app: &AppHandle<Wry>,
    released: Option<&ReleasedBoard>,
) -> Option<WebviewWindow<Wry>> {
    let Some(config) = board_window_config(&app.config().app.windows).cloned() else {
        tracing::warn!("fenêtre board absente de la configuration");
        return None;
    };
    let board =
        match WebviewWindowBuilder::from_config(app, &config).and_then(|builder| builder.build()) {
            Ok(board) => board,
            Err(error) => {
                tracing::warn!(%error, "reconstruction de la fenêtre du board impossible");
                return None;
            }
        };
    install_board_window_events(app);
    // Like the board of a new start, fitted to its screen; a saved place then
    // takes over, and a maximized one comes back down to the fitted size.
    fit_board_to_screen(app, &board);
    if let Some(released) = released {
        if let Some(geometry) = released.geometry {
            restore_board_geometry(&board, geometry);
        }
        if let Some(url) = page_to_load_again(board.url().ok().as_ref(), &released.url) {
            if let Err(error) = board.navigate(url.clone()) {
                tracing::warn!(%error, "rechargement de la page du board impossible");
            }
        }
    }
    tracing::info!("fenêtre du board reconstruite");
    Some(board)
}

/// The largest share of its screen's work area a board opens on. The
/// configured 1400 × 880 was drawn on a 1440p screen, where it leaves the
/// desktop around it; on a 1440 × 900 desktop (2880 × 1800 at 200 %) it
/// covered nearly all of it. The board page works its default card width out
/// from the same share (`BOARD_SCREEN_SHARE` in web/app/core/board-card-size.js).
const BOARD_SCREEN_SHARE: f64 = 0.8;

/// The size a board opens at on a screen whose work area is `work_area`, all
/// in logical pixels (pure, for tests): on each side its configured `design`
/// size, or four fifths of the screen in whole pixels where that is smaller,
/// never below its `minimum`.
fn fitted_board_size(
    design: LogicalSize<f64>,
    minimum: LogicalSize<f64>,
    work_area: LogicalSize<f64>,
) -> LogicalSize<f64> {
    let side = |design: f64, minimum: f64, screen: f64| {
        design
            .min((screen * BOARD_SCREEN_SHARE).floor())
            .max(minimum)
    };
    LogicalSize::new(
        side(design.width, minimum.width, work_area.width),
        side(design.height, minimum.height, work_area.height),
    )
}

/// Gives a board just built from the configuration the size that fits the
/// screen it is on ([`fitted_board_size`]), centred there as the
/// configuration centres it. An unknown screen keeps the configured size.
fn fit_board_to_screen(app: &AppHandle<Wry>, board: &WebviewWindow<Wry>) {
    let Some(config) = board_window_config(&app.config().app.windows) else {
        return;
    };
    let monitor = match board.current_monitor() {
        Ok(Some(monitor)) => monitor,
        Ok(None) => {
            tracing::debug!("écran du board inconnu : taille configurée gardée");
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "écran du board illisible : taille configurée gardée");
            return;
        }
    };
    let work_area = monitor
        .work_area()
        .size
        .to_logical::<f64>(monitor.scale_factor());
    let size = fitted_board_size(
        LogicalSize::new(config.width, config.height),
        LogicalSize::new(
            config.min_width.unwrap_or(config.width),
            config.min_height.unwrap_or(config.height),
        ),
        work_area,
    );
    if let Err(error) = board.set_size(size) {
        tracing::warn!(%error, "taille du board à l'ouverture");
        return;
    }
    if let Err(error) = board.center() {
        tracing::warn!(%error, "centrage du board à l'ouverture");
    }
    tracing::info!(
        width = size.width,
        height = size.height,
        screen_width = work_area.width,
        screen_height = work_area.height,
        "board ajusté à son écran"
    );
}

/// The configuration the board window is built from (pure, for tests).
fn board_window_config(windows: &[WindowConfig]) -> Option<&WindowConfig> {
    windows.iter().find(|window| window.label == BOARD_LABEL)
}

/// The address a rebuilt board must go back to (pure, for tests): none when it
/// already shows it, as the configured page; any other address it was on
/// comes back.
fn page_to_load_again<'a>(shown: Option<&Url>, released: &'a Url) -> Option<&'a Url> {
    (shown != Some(released)).then_some(released)
}

/// Tells WebView2 whether the page of a window is on screen. Hiding the window
/// alone leaves the page `visible`: the board page never knew it was closed,
/// so it kept its timers running and never gave itself back (`board_release`).
/// Hidden, it gets `document.hidden` and WebView2 lowers its priority.
fn set_page_visible(window: &WebviewWindow<Wry>, visible: bool) {
    let page: &Webview<Wry> = window.as_ref();
    let result = if visible { page.show() } else { page.hide() };
    if let Err(error) = result {
        tracing::warn!(label = window.label(), visible, %error, "visibilité de la page impossible à changer");
    }
}

/// Where the board window stood when it was released, to build it there again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoardGeometry {
    pub position: PhysicalPosition<i32>,
    pub size: PhysicalSize<u32>,
    pub maximized: bool,
}

/// The board window's place, `None` when the window cannot tell.
fn board_geometry(board: &WebviewWindow<Wry>) -> Option<BoardGeometry> {
    Some(BoardGeometry {
        position: board.outer_position().ok()?,
        size: board.inner_size().ok()?,
        maximized: board.is_maximized().unwrap_or(false),
    })
}

/// The position and size to give a rebuilt board (pure, for tests): none for a
/// maximized one, which is maximized again instead and keeps the configured
/// size to come back to.
fn geometry_to_restore(
    geometry: BoardGeometry,
) -> Option<(PhysicalPosition<i32>, PhysicalSize<u32>)> {
    (!geometry.maximized).then_some((geometry.position, geometry.size))
}

fn restore_board_geometry(board: &WebviewWindow<Wry>, geometry: BoardGeometry) {
    match geometry_to_restore(geometry) {
        Some((position, size)) => {
            if let Err(error) = board.set_size(size) {
                tracing::warn!(%error, "taille du board reconstruit");
            }
            if let Err(error) = board.set_position(position) {
                tracing::warn!(%error, "position du board reconstruit");
            }
        }
        None => {
            if let Err(error) = board.maximize() {
                tracing::warn!(%error, "agrandissement du board reconstruit");
            }
        }
    }
}

/// A board given back (`board_release`): the page it showed and where its
/// window stood, to build it again when it is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedBoard {
    pub url: Url,
    pub geometry: Option<BoardGeometry>,
}

/// The board while it is closed: whether it was given back (`board_release`)
/// and what to build again when it is shown.
#[derive(Debug, Default)]
pub struct BoardPage {
    state: Mutex<BoardPageState>,
}

#[derive(Debug, Default)]
struct BoardPageState {
    /// The board released, to build again.
    released: Option<ReleasedBoard>,
    /// `show_board` calls announced and not done yet.
    shows_pending: usize,
}

impl BoardPage {
    fn lock(&self) -> MutexGuard<'_, BoardPageState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// A `show_board` call is on its way: no release until it is done.
    fn begin_show(&self) {
        self.lock().shows_pending += 1;
    }

    /// The `show_board` call is done; the board to build again, once.
    fn finish_show(&self) -> Option<ReleasedBoard> {
        let mut state = self.lock();
        state.shows_pending = state.shows_pending.saturating_sub(1);
        state.released.take()
    }

    /// Records the board given back, when a release is allowed (see
    /// [`may_release_board_page`]); `false` otherwise.
    fn release(&self, visible: bool, uploading: bool, board: ReleasedBoard) -> bool {
        let mut state = self.lock();
        let allowed = may_release_board_page(
            visible,
            uploading,
            state.released.is_some(),
            state.shows_pending,
        );
        if allowed {
            state.released = Some(board);
        }
        allowed
    }

    /// Whether the board was given back and not shown since.
    fn is_released(&self) -> bool {
        self.lock().released.is_some()
    }

    /// The window could not be destroyed: the board is still there.
    fn cancel_release(&self) {
        self.lock().released = None;
    }
}

/// Whether the board page may be given back now (pure, for tests). Never while
/// the window is shown, even minimized: it comes back from the taskbar without
/// going through `show_board`. Never while an upload runs: its page sends the
/// file. Never twice. Never while a `show_board` call is on its way.
fn may_release_board_page(
    visible: bool,
    uploading: bool,
    released: bool,
    shows_pending: usize,
) -> bool {
    !visible && !uploading && !released && shows_pending == 0
}

/// When the overlay is asked to draw after the board window is destroyed.
/// WebView2 tears the board down in the background, and its GPU process gives
/// the board's memory back only once that is done and it has something to
/// draw: an idle overlay draws nothing (`overlay://repaint`).
const REPAINT_AFTER_BOARD_DESTROYED: [Duration; 2] =
    [Duration::from_secs(2), Duration::from_secs(10)];

/// Gives back a closed board (`board_release`): its window is destroyed, with
/// its page, its renderer process and the frame WebView2 kept for it, until
/// the board is shown again. `true` when the board was released.
///
/// The page that asks is the board's own, from a command that runs on the main
/// thread, where `run_on_main_thread` would destroy its webview at once, in the
/// middle of that command. Posted from another thread, the destruction waits
/// for the event loop, once the command has answered.
pub fn release_board_page(app: &AppHandle<Wry>) -> bool {
    let Some(board) = window(app, BOARD_LABEL) else {
        return false;
    };
    let Ok(url) = board.url() else {
        return false;
    };
    let page = app.state::<BoardPage>();
    let visible = board.is_visible().unwrap_or(true);
    let uploading = app.state::<UploadRegistry>().has_active();
    let released = ReleasedBoard {
        url,
        geometry: board_geometry(&board),
    };
    if !page.release(visible, uploading, released) {
        return false;
    }
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let target = handle.clone();
        if let Err(error) = handle.run_on_main_thread(move || destroy_released_board(&target)) {
            tracing::warn!(%error, "destruction du board libéré impossible à planifier");
            // The board is still there, with its page: nothing to build again.
            handle.state::<BoardPage>().cancel_release();
        }
    });
    // No show is on its way: a view stored for the page that goes away was
    // shown by it already, and must not come back when the board is reopened.
    app.state::<AppState>().take_pending_board_view();
    tracing::info!("board fermé libéré : sa fenêtre va être détruite");
    true
}

/// Destroys the window of a released board, unless a show took it back first.
fn destroy_released_board(app: &AppHandle<Wry>) {
    if !app.state::<BoardPage>().is_released() {
        return;
    }
    let Some(board) = window(app, BOARD_LABEL) else {
        return;
    };
    if let Err(error) = board.destroy() {
        tracing::warn!(%error, "destruction de la fenêtre du board impossible");
        app.state::<BoardPage>().cancel_release();
        return;
    }
    tracing::info!("fenêtre du board détruite, board fermé");
    let handle = app.clone();
    std::thread::spawn(move || {
        let mut waited = Duration::ZERO;
        for at in REPAINT_AFTER_BOARD_DESTROYED {
            std::thread::sleep(at.saturating_sub(waited));
            waited = at;
            if let Err(error) = crate::events::emit_repaint(&handle) {
                tracing::debug!(%error, "demande de dessin à l'overlay impossible");
            }
        }
    });
}

/// Whether a board in that window state would get in the way of an automatic
/// install: shown and not minimized (pure, for tests).
fn board_in_the_way(visible: bool, minimized: bool) -> bool {
    visible && !minimized
}

/// `true` when the board would get in the way of an automatic install: it is
/// shown and not minimized. Closing the board only hides it; a minimized board
/// is not on screen either, so neither one blocks the install.
pub fn board_blocks_install(app: &AppHandle<Wry>) -> bool {
    board_on_screen(app)
}

/// The board is on screen: it exists, is shown and is not minimized. Its
/// page keeps the level meter (and the microphone) running only then.
pub fn board_on_screen(app: &AppHandle<Wry>) -> bool {
    window(app, BOARD_LABEL).is_some_and(|window| {
        board_in_the_way(
            window.is_visible().unwrap_or(false),
            window.is_minimized().unwrap_or(false),
        )
    })
}

/// Deuxième lancement : ouverture explicite de la board.
///
/// `--pairing` reste accepté pour la compatibilité des raccourcis existants :
/// il ouvre aussi la board, qui porte désormais l'appairage.
pub fn handle_second_instance(app: &AppHandle<Wry>, args: &[String]) {
    if args.iter().any(|arg| arg == "--pairing") {
        tracing::info!("--pairing reçu : ouverture de la board (fenêtre d'appairage supprimée)");
    }
    show_board(app);
}

/// How long the display identification cards stay visible.
pub const IDENTIFY_DISPLAY_DURATION: Duration = Duration::from_secs(3);
const IDENTIFY_LABEL_PREFIX: &str = "identify-";

/// Generation counter so a previous 3-second timer can never close a newer
/// identification batch.
static IDENTIFY_GENERATION: AtomicU64 = AtomicU64::new(0);

fn close_identify_windows(app: &AppHandle<Wry>) {
    for (label, window) in app.webview_windows() {
        if label.starts_with(IDENTIFY_LABEL_PREFIX) {
            if let Err(error) = window.destroy() {
                tracing::debug!(label, %error, "fermeture de la fenêtre d'identification impossible");
            }
        }
    }
}

/// Shows one identifying overlay per display and closes them after 3 seconds.
/// Returns the number of displays that received a card.
pub fn identify_displays(app: &AppHandle<Wry>) -> usize {
    close_identify_windows(app);
    let generation = IDENTIFY_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let (displays, primary_index) = collect_displays(app);
    let mut created = 0;
    for display in &displays {
        let label = format!("{IDENTIFY_LABEL_PREFIX}{}", display.index);
        let primary = primary_index == Some(display.index);
        let initialization_script = format!(
            "window.__livechatIdentify = {};",
            serde_json::json!({
                "index": display.index,
                "label": display::format_settings_label(display, primary),
                "role": if primary { "Écran principal" } else { "Écran secondaire" },
            })
        );
        let builder =
            WebviewWindowBuilder::new(app, &label, WebviewUrl::App("identify.html".into()))
                .title("LiveChat — Identification des écrans")
                .decorations(false)
                .transparent(true)
                .always_on_top(true)
                .skip_taskbar(true)
                .shadow(false)
                .resizable(false)
                .focused(false)
                .focusable(false)
                .visible(false)
                .initialization_script(initialization_script);
        let built = builder
            .position(display.x as f64, display.y as f64)
            .inner_size(display.width as f64, display.height as f64)
            .build();
        match built {
            Ok(window) => {
                if let Err(error) =
                    window.set_size(PhysicalSize::new(display.width, display.height))
                {
                    tracing::warn!(label, %error, "taille de la fenêtre d'identification");
                }
                if let Err(error) = window.set_position(PhysicalPosition::new(display.x, display.y))
                {
                    tracing::warn!(label, %error, "position de la fenêtre d'identification");
                }
                if let Err(error) = window.set_ignore_cursor_events(true) {
                    tracing::warn!(label, %error, "click-through de l'identification");
                }
                if let Err(error) = window.set_focusable(false) {
                    tracing::warn!(label, %error, "focus de l'identification");
                }
                // `show()` would activate the card and take the focus from the
                // board the user clicked in: show it without activation, last,
                // with no tao setter afterwards.
                #[cfg(windows)]
                match window.hwnd() {
                    Ok(hwnd) => win32::show_without_activation(hwnd),
                    Err(error) => tracing::warn!(label, %error, "hwnd de l'identification"),
                }
                #[cfg(not(windows))]
                if let Err(error) = window.show() {
                    tracing::warn!(label, %error, "affichage de l'identification");
                }
                created += 1;
            }
            Err(error) => {
                tracing::warn!(label, %error, "création de la fenêtre d'identification impossible");
            }
        }
    }

    if created > 0 {
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(IDENTIFY_DISPLAY_DURATION);
            let timer_handle = handle.clone();
            if let Err(error) = handle.run_on_main_thread(move || {
                if IDENTIFY_GENERATION.load(Ordering::SeqCst) != generation {
                    return;
                }
                close_identify_windows(&timer_handle);
            }) {
                tracing::warn!(%error, "fermeture planifiée des fenêtres d'identification impossible");
            }
        });
    }
    created
}

/// Point d'entrée de l'affichage initial, appelé depuis `setup`.
pub fn bootstrap_windows(app: &AppHandle<Wry>) {
    install_window_events(app);
    // Démarrage : la fenêtre vient d'être créée, elle adopte l'écran résolu —
    // y compris par le nom `\\.\DISPLAYn`, seule preuve restante du choix quand
    // la géométrie a changé. Un repli ne réécrit jamais la sélection.
    let _display = position_overlay(app, true);
    apply_overlay_flags(app);
    // The board was built hidden at its configured size: it fits its screen
    // before it is ever shown.
    if let Some(board) = window(app, BOARD_LABEL) {
        fit_board_to_screen(app, &board);
    }
    // First launch without a guild: open the board so pairing can happen (it
    // replaces the former `pairing` window).
    if app
        .state::<AppState>()
        .config_snapshot()
        .memberships
        .is_empty()
    {
        show_board(app);
    } else if let Some(board) = window(app, BOARD_LABEL) {
        // Created hidden: its page is hidden too until the board is shown.
        set_page_visible(&board, false);
    }
    spawn_topmost_guard(app.clone());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OverlayConfig;

    /// `(width, height, minWidth, minHeight)` of the board window in a
    /// Tauri configuration file.
    fn board_window_size(raw: &str) -> (u64, u64, u64, u64) {
        let config: serde_json::Value = serde_json::from_str(raw).expect("valid tauri config");
        let board = config["app"]["windows"]
            .as_array()
            .expect("windows")
            .iter()
            .find(|window| window["label"] == BOARD_LABEL)
            .expect("board window")
            .clone();
        let number = |key: &str| board[key].as_u64().expect("window dimension");
        (
            number("width"),
            number("height"),
            number("minWidth"),
            number("minHeight"),
        )
    }

    #[test]
    fn board_window_opens_comfortably_large_in_every_channel() {
        let stable = board_window_size(include_str!("../tauri.conf.json"));
        let beta = board_window_size(include_str!("../tauri.beta.conf.json"));
        assert_eq!(stable, (1400, 880, 960, 640));
        assert_eq!(beta, stable);
    }

    fn logical(width: f64, height: f64) -> LogicalSize<f64> {
        LogicalSize::new(width, height)
    }

    const DESIGN: (f64, f64) = (1400.0, 880.0);
    const MINIMUM: (f64, f64) = (960.0, 640.0);

    fn opening(work_area: LogicalSize<f64>) -> LogicalSize<f64> {
        fitted_board_size(
            logical(DESIGN.0, DESIGN.1),
            logical(MINIMUM.0, MINIMUM.1),
            work_area,
        )
    }

    #[test]
    fn a_board_opens_on_four_fifths_of_a_small_screen() {
        // The screen that showed the defect: 2880 × 1800 at 200 %, a 1440 × 900
        // desktop. The 1400 × 880 board covered 97 % × 98 % of it.
        assert_eq!(opening(logical(1440.0, 900.0)), logical(1152.0, 720.0));
        // 1920 × 1080 at 150 %, with the taskbar: 1280 × 688.
        assert_eq!(opening(logical(1280.0, 688.0)), logical(1024.0, 640.0));
    }

    #[test]
    fn a_board_keeps_its_size_on_a_large_screen() {
        // 2560 × 1440 at 100 % with the taskbar: the board it was designed on.
        assert_eq!(opening(logical(2560.0, 1392.0)), logical(1400.0, 880.0));
        // The first screen whose four fifths hold the whole board.
        assert_eq!(opening(logical(1750.0, 1100.0)), logical(1400.0, 880.0));
        // 1920 × 1080 at 100 %: the width stays, the height comes to 4/5.
        assert_eq!(opening(logical(1920.0, 1032.0)), logical(1400.0, 825.0));
    }

    #[test]
    fn a_board_never_opens_below_its_minimum() {
        assert_eq!(opening(logical(1024.0, 728.0)), logical(960.0, 640.0));
        assert_eq!(opening(logical(800.0, 600.0)), logical(960.0, 640.0));
    }

    #[test]
    fn a_board_opens_on_whole_logical_pixels() {
        // 4/5 of 1366 × 728 is 1092.8 × 582.4: the board takes the whole
        // pixels below, never a size the window would round on its own.
        assert_eq!(opening(logical(1366.0, 900.0)), logical(1092.0, 720.0));
        assert_eq!(opening(logical(1441.0, 901.0)), logical(1152.0, 720.0));
    }

    proptest::proptest! {
        /// On any screen, the board is never larger than its design, never
        /// smaller than its minimum, and between the two it takes no more than
        /// four fifths of the screen.
        #[test]
        fn a_board_fits_its_screen_between_its_minimum_and_its_design(
            width in 0.0f64..8000.0,
            height in 0.0f64..5000.0,
        ) {
            let size = opening(logical(width, height));
            for (side, screen, design, minimum) in [
                (size.width, width, DESIGN.0, MINIMUM.0),
                (size.height, height, DESIGN.1, MINIMUM.1),
            ] {
                proptest::prop_assert!(side <= design);
                proptest::prop_assert!(side >= minimum);
                proptest::prop_assert_eq!(side, side.floor());
                if side > minimum {
                    proptest::prop_assert!(side <= screen * BOARD_SCREEN_SHARE);
                }
                if side < design {
                    proptest::prop_assert!(side + 1.0 > screen * BOARD_SCREEN_SHARE);
                }
            }
        }
    }

    fn paired_config() -> OverlayConfig {
        let mut config = OverlayConfig::default();
        config.server_url = Some("https://example.test".to_string());
        config.client_token = Some("token".to_string());
        config.guild_id = Some("guild".to_string());
        config
    }

    #[test]
    fn overlay_is_hidden_when_disabled_or_not_paired() {
        let mut config = paired_config();
        assert!(overlay_should_show(&config));

        config.enabled = false;
        assert!(!overlay_should_show(&config), "enabled=false => masqué");

        let mut unpaired = paired_config();
        unpaired.client_token = None;
        assert!(!overlay_should_show(&unpaired), "sans token => masqué");
    }

    #[test]
    fn board_floats_only_when_visible_and_in_the_foreground() {
        assert_eq!(board_layer(true, true, false), BoardLayer::Float);
        assert_eq!(board_layer(true, true, true), BoardLayer::Float);
        assert_eq!(board_layer(false, true, false), BoardLayer::Keep);
        assert_eq!(board_layer(true, false, false), BoardLayer::Keep);
    }

    #[test]
    fn a_floating_board_settles_once_another_window_is_in_front() {
        // The case that left the board above the window the user had clicked.
        assert_eq!(board_layer(true, false, true), BoardLayer::Settle);
        // Hidden or minimised while still topmost: drop the flag as well.
        assert_eq!(board_layer(false, false, true), BoardLayer::Settle);
    }

    fn board_url() -> Url {
        Url::parse("http://tauri.localhost/board.html").expect("valid url")
    }

    fn released(url: Url) -> ReleasedBoard {
        ReleasedBoard {
            url,
            geometry: None,
        }
    }

    fn geometry(maximized: bool) -> BoardGeometry {
        BoardGeometry {
            position: PhysicalPosition::new(-1200, 40),
            size: PhysicalSize::new(2100, 1500),
            maximized,
        }
    }

    #[test]
    fn a_released_board_is_rebuilt_not_kept_hidden() {
        // A hidden webview keeps the last frame it drew, with its tiles, in the
        // GPU process: only a destroyed board gives them back. Once released,
        // the board window is gone and showing it builds a new one.
        assert_eq!(board_show_plan(false, true), BoardShow::Rebuild);
        assert_eq!(board_show_plan(true, false), BoardShow::Show);
        assert_eq!(
            board_show_plan(true, true),
            BoardShow::Reload,
            "a board whose destruction failed still has a window: its page comes back"
        );
        assert_eq!(
            board_show_plan(false, false),
            BoardShow::Rebuild,
            "a board missing for any reason is built again"
        );
    }

    fn configured_windows(raw: &str) -> Vec<tauri::utils::config::WindowConfig> {
        let config: serde_json::Value = serde_json::from_str(raw).expect("valid tauri config");
        serde_json::from_value(config["app"]["windows"].clone()).expect("window configs")
    }

    #[test]
    fn a_released_board_is_built_again_hidden_in_every_channel() {
        for raw in [
            include_str!("../tauri.conf.json"),
            include_str!("../tauri.beta.conf.json"),
        ] {
            let windows = configured_windows(raw);
            let board = board_window_config(&windows).expect("the board can be built again");
            assert_eq!(board.label, BOARD_LABEL);
            // Shown once back in place: built visible, it would flash where
            // the configuration puts it.
            assert!(!board.visible, "the board is built hidden");
        }
        let without_board: Vec<_> = configured_windows(include_str!("../tauri.conf.json"))
            .into_iter()
            .filter(|window| window.label != BOARD_LABEL)
            .collect();
        assert!(board_window_config(&without_board).is_none());
    }

    #[test]
    fn a_rebuilt_board_goes_back_to_the_page_it_showed() {
        let board = board_url();
        let settings = Url::parse("http://tauri.localhost/board.html#settings").expect("valid url");
        assert_eq!(
            page_to_load_again(Some(&board), &board),
            None,
            "already on it: loading it twice would only slow the show"
        );
        assert_eq!(page_to_load_again(Some(&board), &settings), Some(&settings));
        assert_eq!(page_to_load_again(None, &settings), Some(&settings));
    }

    #[test]
    fn a_board_shown_before_its_destruction_is_kept() {
        // The destruction runs later on the main thread: a show that took the
        // board back first, or a release that was cancelled, leaves it alone.
        let page = BoardPage::default();
        assert!(!page.is_released());
        assert!(page.release(false, false, released(board_url())));
        assert!(page.is_released(), "the window is to be destroyed");
        page.begin_show();
        assert!(page.finish_show().is_some());
        assert!(!page.is_released(), "shown again: nothing to destroy");
        assert!(page.release(false, false, released(board_url())));
        page.cancel_release();
        assert!(!page.is_released(), "cancelled: nothing to destroy");
    }

    #[test]
    fn a_rebuilt_board_comes_back_where_it_stood() {
        let page = BoardPage::default();
        let stood = ReleasedBoard {
            url: board_url(),
            geometry: Some(geometry(false)),
        };
        assert!(page.release(false, false, stood.clone()));
        page.begin_show();
        assert_eq!(page.finish_show(), Some(stood));
        assert_eq!(
            geometry_to_restore(geometry(false)),
            Some((
                PhysicalPosition::new(-1200, 40),
                PhysicalSize::new(2100, 1500)
            ))
        );
        assert_eq!(
            geometry_to_restore(geometry(true)),
            None,
            "a maximized board is maximized again, not given its maximized frame"
        );
    }

    #[test]
    fn only_a_closed_idle_board_gives_its_page_back() {
        assert!(may_release_board_page(false, false, false, 0));
        // Shown, or minimized (still visible): the taskbar brings it back
        // without `show_board`, so it must keep its page.
        assert!(!may_release_board_page(true, false, false, 0));
        assert!(
            !may_release_board_page(false, true, false, 0),
            "an upload is sent from the page"
        );
        assert!(
            !may_release_board_page(false, false, true, 0),
            "released already"
        );
        assert!(
            !may_release_board_page(false, false, false, 1),
            "a show is on its way"
        );
    }

    #[test]
    fn a_released_page_is_loaded_again_once_when_the_board_is_shown() {
        let page = BoardPage::default();
        assert!(page.release(false, false, released(board_url())));
        // Released already: a second release keeps the first address.
        let elsewhere = Url::parse("http://tauri.localhost/other.html").expect("valid url");
        assert!(!page.release(false, false, released(elsewhere)));
        page.begin_show();
        assert_eq!(page.finish_show(), Some(released(board_url())));
        page.begin_show();
        assert_eq!(page.finish_show(), None, "loaded again once");
        // Shown and closed again: the page can be given back again.
        assert!(page.release(false, false, released(board_url())));
    }

    #[test]
    fn a_show_on_its_way_holds_the_page() {
        let page = BoardPage::default();
        page.begin_show();
        page.begin_show();
        assert!(!page.release(false, false, released(board_url())));
        assert_eq!(page.finish_show(), None);
        assert!(
            !page.release(false, false, released(board_url())),
            "one show still on its way"
        );
        assert_eq!(page.finish_show(), None);
        assert!(page.release(false, false, released(board_url())));
    }

    #[test]
    fn a_refused_or_cancelled_release_leaves_nothing_to_reload() {
        let page = BoardPage::default();
        assert!(!page.release(true, false, released(board_url())));
        assert!(!page.release(false, true, released(board_url())));
        page.begin_show();
        page.begin_show();
        assert_eq!(page.finish_show(), None);
        assert_eq!(page.finish_show(), None);
        assert!(page.release(false, false, released(board_url())));
        page.cancel_release();
        page.begin_show();
        assert_eq!(page.finish_show(), None, "the board page never went away");
    }

    #[test]
    fn a_show_done_without_announce_does_not_wrap_around() {
        let page = BoardPage::default();
        assert_eq!(page.finish_show(), None);
        assert!(page.release(false, false, released(board_url())));
    }

    #[test]
    fn a_hidden_or_minimized_board_does_not_block_an_install() {
        assert!(board_in_the_way(true, false));
        assert!(!board_in_the_way(false, false), "board fermée = cachée");
        assert!(!board_in_the_way(true, true), "board minimisée");
        assert!(!board_in_the_way(false, true));
    }
}
