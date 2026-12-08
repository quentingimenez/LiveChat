//! Board settings contract: the `SettingsView` projection and the pure
//! validation of `settings_set` payloads.
//!
//! Applying side effects (persistence, display placement, shortcut
//! registration, autostart, overlay event) belongs to `commands.rs`.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Map, Value};
use tauri::{AppHandle, Manager, Wry};

use crate::config::{
    LayoutAnchor, LayoutZone, OverlayConfig, OverlayLayout, ShortcutSettings, MAX_SEEK_STEP_SEC,
    MIN_SEEK_STEP_SEC,
};
use crate::config::{
    MicLevelMode, SoundboardMode, SoundboardSettings, MAX_MIC_GAIN_DB, MAX_MONITOR_GAIN_DB,
    MAX_OFFSET_DB, MAX_PTT_RELEASE_MS, MIN_GAIN_DB, MIN_OFFSET_DB,
};
use crate::display::DisplayInfo;
use crate::recorder::RecorderSettings;
use crate::state::AppState;
use crate::updater::{UpdateStatus, UpdaterState};

/// One display as exposed by `settings_get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDisplay {
    pub index: usize,
    pub key: String,
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Local default profile offered to new guilds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsProfile {
    pub display_name: Option<String>,
    pub avatar: Option<String>,
}

/// Full board settings payload (`settings_get`, `settings_set` and
/// `overlay://device-settings`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsView {
    pub version: String,
    pub update: UpdateStatus,
    pub displays: Vec<SettingsDisplay>,
    pub selected_display_key: Option<String>,
    pub volume: f64,
    /// What each joined guild sets on this device.
    pub guilds: BTreeMap<String, GuildDeviceSettings>,
    pub general_mute: bool,
    /// Every media plays without sound.
    pub media_muted: bool,
    pub show_text: bool,
    /// A board card shows its preview when the pointer stays on it.
    pub hover_preview: bool,
    /// The board shows its floating "back to top" button.
    pub back_to_top: bool,
    /// The hover preview starts playing as soon as it opens.
    pub preview_autoplay: bool,
    /// The details window starts playing as soon as it opens.
    pub detail_autoplay: bool,
    /// The hover preview starts with its sound on.
    pub preview_sound: bool,
    /// The details window starts with its sound on.
    pub detail_sound: bool,
    /// Seconds skipped by the on-air bar's back button on this device.
    pub seek_back_sec: u32,
    /// Seconds skipped by the on-air bar's forward button on this device.
    pub seek_forward_sec: u32,
    pub auto_start: bool,
    /// A downloaded update installs itself without a click.
    pub auto_update: bool,
    pub shortcuts: ShortcutSettings,
    pub layout: OverlayLayout,
    /// The soundboard engine on this device.
    pub soundboard: SoundboardSettings,
    /// The display zone is being placed on the overlay screen.
    pub placing: bool,
    pub profile: SettingsProfile,
    /// The replay recorder of this device.
    pub recorder: RecorderSettings,
}

/// Device settings of one guild.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuildDeviceSettings {
    pub volume: f64,
    /// No connection, so no media (`guild_set_muted`).
    pub muted: bool,
    /// Media shown without their sound.
    pub media_muted: bool,
    /// `None`: the device setting.
    pub show_text: Option<bool>,
    /// `None`: the device layout.
    pub layout: Option<OverlayLayout>,
}

/// `settings_set` answer. On failure nothing has been applied.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsSetResponse {
    pub ok: bool,
    pub settings: SettingsView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl SettingsSetResponse {
    pub fn success(settings: SettingsView) -> Self {
        Self {
            ok: true,
            settings,
            field: None,
            message: None,
        }
    }

    pub fn failure(
        field: impl Into<String>,
        message: impl Into<String>,
        settings: SettingsView,
    ) -> Self {
        Self {
            ok: false,
            settings,
            field: Some(field.into()),
            message: Some(message.into()),
        }
    }
}

/// Answer of `settings_identify_displays`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsIdentifyDisplaysResponse {
    pub count: usize,
}

/// Answer of `settings_test_media` and `settings_placement_start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsActionResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A validation failure, mapped to the board answer shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsError {
    pub field: String,
    pub message: String,
}

impl SettingsError {
    fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

fn display_views(displays: &[DisplayInfo], primary_index: Option<usize>) -> Vec<SettingsDisplay> {
    displays
        .iter()
        .enumerate()
        .map(|(index, display)| SettingsDisplay {
            index,
            key: display.key(),
            label: crate::display::format_settings_label(display, primary_index == Some(index)),
            width: display.width,
            height: display.height,
            primary: primary_index == Some(index),
        })
        .collect()
}

/// Clé de l'écran que l'overlay occupe réellement.
///
/// La configuration peut désigner l'écran par une clé périmée (écrans qui ont
/// échangé leurs places) ou par son nom : le sélecteur doit alors afficher
/// l'écran effectivement choisi. Sinon il ne retrouvait aucune option et
/// retombait sur « Écran principal », alors que l'overlay restait sur son écran.
fn effective_display_key(
    config: &OverlayConfig,
    displays: &[DisplayInfo],
    primary_index: Option<usize>,
) -> Option<String> {
    crate::display::resolve_display(config, displays, primary_index)
        .filter(|selected| selected.source.is_specific())
        .and_then(|selected| displays.get(selected.index))
        .map(DisplayInfo::key)
        .or_else(|| config.display_key.clone())
}

/// Builds the settings projection without touching Tauri, for unit tests.
pub fn build_settings_view(
    config: &OverlayConfig,
    displays: &[DisplayInfo],
    primary_index: Option<usize>,
    auto_start: bool,
    update: UpdateStatus,
) -> SettingsView {
    SettingsView {
        version: env!("CARGO_PKG_VERSION").to_string(),
        update,
        displays: display_views(displays, primary_index),
        selected_display_key: effective_display_key(config, displays, primary_index),
        volume: config.volume,
        guilds: config
            .memberships
            .iter()
            .map(|membership| {
                (
                    membership.guild_id.clone(),
                    GuildDeviceSettings {
                        volume: membership.volume,
                        muted: membership.muted,
                        media_muted: membership.media_muted,
                        show_text: membership.show_text,
                        layout: membership.layout.clone(),
                    },
                )
            })
            .collect(),
        general_mute: !config.enabled,
        media_muted: config.media_muted,
        show_text: config.show_text,
        hover_preview: config.hover_preview,
        back_to_top: config.back_to_top,
        preview_autoplay: config.preview_autoplay,
        detail_autoplay: config.detail_autoplay,
        preview_sound: config.preview_sound,
        detail_sound: config.detail_sound,
        seek_back_sec: config.seek_back_sec,
        seek_forward_sec: config.seek_forward_sec,
        auto_start,
        auto_update: config.auto_update,
        shortcuts: config.shortcuts.clone(),
        layout: config.layout.clone(),
        soundboard: config.soundboard.clone(),
        placing: false,
        profile: SettingsProfile {
            display_name: config.profile_name.clone(),
            avatar: config.profile_avatar.clone(),
        },
        recorder: config.recorder,
    }
}

/// Current `SettingsView` for the board, including live display enumeration.
pub fn settings_view(app: &AppHandle<Wry>) -> SettingsView {
    let config = app.state::<AppState>().config_snapshot();
    let (displays, primary_index) = crate::windows::collect_displays(app);
    let auto_start = crate::device_settings::autostart_enabled(app);
    let update = app.state::<UpdaterState>().status();
    let mut view = build_settings_view(&config, &displays, primary_index, auto_start, update);
    view.placing = crate::placement::is_active();
    view
}

/// Local `overlay://play` payload used by `settings_test_media`.
///
/// It deliberately has no `jobId`: the renderer opens no playback session and
/// therefore never reports this test to a server.
pub fn test_media_payload(config: &OverlayConfig) -> Value {
    local_card_payload(config, 5, "Média de test")
}

/// Countdown shown, frozen, on the layout preview template.
pub const LAYOUT_PREVIEW_COUNTDOWN_SEC: u64 = 10;

/// Local `overlay://play` payload of the layout preview template.
///
/// Same card as the test media, with `hold`: the renderer shows the countdown
/// frozen and keeps the card until the shell sends `overlay://stop`.
pub fn layout_preview_payload(config: &OverlayConfig) -> Value {
    let mut payload = local_card_payload(
        config,
        LAYOUT_PREVIEW_COUNTDOWN_SEC,
        "Aperçu de la mise en page",
    );
    payload["hold"] = Value::Bool(true);
    payload
}

fn local_card_payload(config: &OverlayConfig, duration_sec: u64, text: &str) -> Value {
    let author_name = config
        .profile_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("LiveChat");
    serde_json::json!({
        "durationSec": duration_sec,
        "test": true,
        "media": {
            "kind": "image",
            "url": "assets/test-media.svg",
        },
        "author": {
            "enabled": true,
            "name": author_name,
            "image": config.profile_avatar,
        },
        "text": {
            "enabled": true,
            "value": text,
        },
    })
}

/// Validates a `settings_preview_layout` payload (`{ "layout": {...} }`) and
/// returns the layout it describes on top of the saved one, without saving it.
pub fn preview_layout(
    config: &OverlayConfig,
    payload: &Value,
) -> Result<OverlayLayout, SettingsError> {
    let object = request_object(payload)?;
    if !object.contains_key("layout") {
        return Err(SettingsError::new("layout", "objet JSON attendu"));
    }
    // `guildId`: the draft applies to that guild's layout.
    let guild_id = object.get("guildId").and_then(Value::as_str);
    let mut candidate = config.clone();
    candidate.layout = crate::placement::starting_layout(config, guild_id);
    apply_layout_patch(&mut candidate, object)?;
    Ok(candidate.layout)
}

fn request_object(payload: &Value) -> Result<&Map<String, Value>, SettingsError> {
    payload
        .as_object()
        .ok_or_else(|| SettingsError::new("payload", "objet JSON attendu"))
}

fn bool_value(object: &Map<String, Value>, key: &str) -> Result<Option<bool>, SettingsError> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(SettingsError::new(key, "valeur booléenne attendue")),
    }
}

fn text_or_null(
    object: &Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<Option<Option<String>>, SettingsError> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(value)) => Ok(Some(Some(value.clone()))),
        Some(_) => Err(SettingsError::new(field, "chaîne ou null attendu")),
    }
}

fn number_value(
    object: &Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<Option<f64>, SettingsError> {
    match object.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite())
            .map(Some)
            .ok_or_else(|| SettingsError::new(field, "nombre attendu")),
    }
}

fn seek_step_value(object: &Map<String, Value>, key: &str) -> Result<Option<u32>, SettingsError> {
    let Some(value) = object.get(key) else {
        return Ok(None);
    };
    let number = value
        .as_f64()
        .filter(|number| number.is_finite() && number.fract() == 0.0)
        .filter(|number| {
            *number >= f64::from(MIN_SEEK_STEP_SEC) && *number <= f64::from(MAX_SEEK_STEP_SEC)
        })
        .ok_or_else(|| {
            SettingsError::new(
                key,
                format!("entier entre {MIN_SEEK_STEP_SEC} et {MAX_SEEK_STEP_SEC} attendu"),
            )
        })?;
    Ok(Some(number as u32))
}

fn apply_volume_patch(
    config: &mut OverlayConfig,
    object: &Map<String, Value>,
) -> Result<(), SettingsError> {
    if let Some(volume) = number_value(object, "volume", "volume")? {
        config.volume = crate::config::normalize_volume(volume);
    }
    Ok(())
}

/// `guilds: { "<guildId>": { volume?, mediaMuted?, showText?, layout? } }`.
/// `showText: null` / `layout: null` go back to the device setting; a
/// `layout` object is merged into the guild's own layout, which starts from
/// the device layout. Unknown guilds are ignored.
fn apply_guilds_patch(
    config: &mut OverlayConfig,
    object: &Map<String, Value>,
) -> Result<(), SettingsError> {
    let Some(raw_guilds) = object.get("guilds") else {
        return Ok(());
    };
    let Some(guilds) = raw_guilds.as_object() else {
        return Err(SettingsError::new("guilds", "objet JSON attendu"));
    };
    let device_layout = config.layout.clone();
    for (guild_id, raw_patch) in guilds {
        let prefix = format!("guilds.{guild_id}");
        let Some(patch) = raw_patch.as_object() else {
            return Err(SettingsError::new(prefix, "objet JSON attendu"));
        };
        let Some(membership) = config
            .memberships
            .iter_mut()
            .find(|membership| membership.guild_id == *guild_id)
        else {
            continue;
        };
        if let Some(volume) = number_value(patch, "volume", &format!("{prefix}.volume"))? {
            membership.volume = crate::config::normalize_volume(volume);
        }
        if let Some(media_muted) = bool_value(patch, "mediaMuted")? {
            membership.media_muted = media_muted;
        }
        match patch.get("showText") {
            None => {}
            Some(Value::Null) => membership.show_text = None,
            Some(Value::Bool(show_text)) => membership.show_text = Some(*show_text),
            Some(_) => {
                return Err(SettingsError::new(
                    format!("{prefix}.showText"),
                    "booléen ou null attendu",
                ))
            }
        }
        match patch.get("layout") {
            None => {}
            Some(Value::Null) => membership.layout = None,
            Some(Value::Object(layout)) => {
                let mut merged = membership
                    .layout
                    .clone()
                    .unwrap_or_else(|| device_layout.clone());
                patch_layout(&mut merged, layout, &format!("{prefix}.layout"))?;
                membership.layout = Some(merged);
            }
            Some(_) => {
                return Err(SettingsError::new(
                    format!("{prefix}.layout"),
                    "objet JSON ou null attendu",
                ))
            }
        }
    }
    Ok(())
}

fn apply_shortcuts_patch(
    config: &mut OverlayConfig,
    object: &Map<String, Value>,
) -> Result<(), SettingsError> {
    let Some(raw_shortcuts) = object.get("shortcuts") else {
        return Ok(());
    };
    match raw_shortcuts {
        Value::Null => config.shortcuts = ShortcutSettings::default(),
        Value::Object(shortcuts) => {
            if let Some(stop) = text_or_null(shortcuts, "stop", "shortcuts.stop")? {
                config.shortcuts.stop = stop;
            }
            if let Some(stop_local) = text_or_null(shortcuts, "stopLocal", "shortcuts.stopLocal")? {
                config.shortcuts.stop_local = stop_local;
            }
            if let Some(mute_all) = text_or_null(shortcuts, "muteAll", "shortcuts.muteAll")? {
                config.shortcuts.mute_all = mute_all;
            }
            if let Some(open_board) = text_or_null(shortcuts, "openBoard", "shortcuts.openBoard")? {
                config.shortcuts.open_board = open_board;
            }
            let local = &mut config.shortcuts;
            for (key, field, slot) in [
                (
                    "soundboardStop",
                    "shortcuts.soundboardStop",
                    &mut local.soundboard_stop,
                ),
                (
                    "soundboardPause",
                    "shortcuts.soundboardPause",
                    &mut local.soundboard_pause,
                ),
                (
                    "soundboardReplay",
                    "shortcuts.soundboardReplay",
                    &mut local.soundboard_replay,
                ),
                (
                    "soundboardRandom",
                    "shortcuts.soundboardRandom",
                    &mut local.soundboard_random,
                ),
                (
                    "soundboardNext",
                    "shortcuts.soundboardNext",
                    &mut local.soundboard_next,
                ),
                (
                    "soundboardPrevious",
                    "shortcuts.soundboardPrevious",
                    &mut local.soundboard_previous,
                ),
                (
                    "soundboardSaveReplay",
                    "shortcuts.soundboardSaveReplay",
                    &mut local.soundboard_save_replay,
                ),
            ] {
                if let Some(value) = text_or_null(shortcuts, key, field)? {
                    *slot = value;
                }
            }
        }
        _ => {
            return Err(SettingsError::new(
                "shortcuts",
                "objet JSON ou null attendu",
            ))
        }
    }
    crate::shortcuts::validate_shortcut_settings(&config.shortcuts, &config.media_bindings)
        .map_err(|error| SettingsError::new(error.field, error.message))
}

fn apply_layout_patch(
    config: &mut OverlayConfig,
    object: &Map<String, Value>,
) -> Result<(), SettingsError> {
    let Some(raw_layout) = object.get("layout") else {
        return Ok(());
    };
    if raw_layout.is_null() {
        config.layout = OverlayLayout::default();
        return Ok(());
    }
    let Some(layout) = raw_layout.as_object() else {
        return Err(SettingsError::new("layout", "objet JSON attendu"));
    };
    patch_layout(&mut config.layout, layout, "layout")
}

/// Merges a partial layout (`align`, `zone`; `null` resets either) into
/// `target`. `field` prefixes the error fields.
fn patch_layout(
    target: &mut OverlayLayout,
    layout: &Map<String, Value>,
    field: &str,
) -> Result<(), SettingsError> {
    if let Some(raw_align) = layout.get("align") {
        if raw_align.is_null() {
            target.align = LayoutAnchor::Center;
        } else {
            match serde_json::from_value::<LayoutAnchor>(raw_align.clone()) {
                Ok(align) => target.align = align,
                Err(_) => {
                    return Err(SettingsError::new(
                        format!("{field}.align"),
                        "alignement inconnu",
                    ))
                }
            }
        }
    }
    match layout.get("zone") {
        None => {}
        Some(Value::Null) => target.zone = LayoutZone::default(),
        Some(Value::Object(zone)) => {
            let zone_target = &mut target.zone;
            for (key, slot) in [
                ("x", &mut zone_target.x),
                ("y", &mut zone_target.y),
                ("width", &mut zone_target.width),
                ("height", &mut zone_target.height),
            ] {
                if let Some(value) = number_value(zone, key, &format!("{field}.zone.{key}"))? {
                    *slot = value;
                }
            }
        }
        Some(_) => {
            return Err(SettingsError::new(
                format!("{field}.zone"),
                "objet JSON ou null attendu",
            ))
        }
    }
    target.normalize();
    Ok(())
}

fn apply_display_patch(
    config: &mut OverlayConfig,
    object: &Map<String, Value>,
    displays: &[DisplayInfo],
) -> Result<(), SettingsError> {
    let Some(raw_key) = object.get("selectedDisplayKey") else {
        return Ok(());
    };
    match raw_key {
        Value::Null => {
            config.display_id = None;
            config.display_index = None;
            config.display_key = None;
            config.display_label = None;
            config.display_hardware_id = None;
        }
        Value::String(key) => {
            let key = key.trim();
            // A legacy key (`x,y,w,h,index`) can still arrive from a board page
            // rendered before the update: it names the same screen, and the
            // selection stored below migrates it to the stable key.
            let Some(display) = displays
                .iter()
                .find(|display| display.key() == key || display.legacy_key() == key)
            else {
                return Err(SettingsError::new("selectedDisplayKey", "écran inconnu"));
            };
            let selection = crate::display::DisplaySelection::from_display(display);
            config.display_index = selection.display_index;
            config.display_key = selection.display_key;
            config.display_label = selection.display_label;
            config.display_hardware_id = selection.display_hardware_id;
        }
        _ => {
            return Err(SettingsError::new(
                "selectedDisplayKey",
                "chaîne ou null attendu",
            ))
        }
    }
    Ok(())
}

fn apply_profile_patch(
    config: &mut OverlayConfig,
    object: &Map<String, Value>,
) -> Result<(), SettingsError> {
    let Some(raw_profile) = object.get("profile") else {
        return Ok(());
    };
    if raw_profile.is_null() {
        config.profile_name = None;
        config.profile_avatar = None;
        return Ok(());
    }
    let Some(profile) = raw_profile.as_object() else {
        return Err(SettingsError::new("profile", "objet JSON attendu"));
    };
    if let Some(display_name) = text_or_null(profile, "displayName", "profile.displayName")? {
        config.profile_name = display_name;
    }
    if let Some(avatar) = text_or_null(profile, "avatar", "profile.avatar")? {
        config.profile_avatar = avatar;
    }
    Ok(())
}

/// A whole number in `0..=max` (a JSON number, integral).
fn bounded_integer(
    object: &Map<String, Value>,
    key: &str,
    field: &str,
    max: u32,
) -> Result<Option<u32>, SettingsError> {
    let Some(value) = object.get(key) else {
        return Ok(None);
    };
    value
        .as_f64()
        .filter(|number| number.is_finite() && number.fract() == 0.0)
        .filter(|number| *number >= 0.0 && *number <= f64::from(max))
        .map(|number| Some(number as u32))
        .ok_or_else(|| SettingsError::new(field, format!("entier entre 0 et {max} attendu")))
}

/// A whole number of dB in `min..=max`; `null` is a mute when `nullable`.
/// The outer `Option` is "the field was given".
fn db_value(
    object: &Map<String, Value>,
    key: &str,
    field: &str,
    min: i32,
    max: i32,
    nullable: bool,
) -> Result<Option<Option<i32>>, SettingsError> {
    let Some(value) = object.get(key) else {
        return Ok(None);
    };
    if value.is_null() && nullable {
        return Ok(Some(None));
    }
    value
        .as_f64()
        .filter(|number| number.is_finite() && number.fract() == 0.0)
        .filter(|number| *number >= f64::from(min) && *number <= f64::from(max))
        .map(|number| Some(Some(number as i32)))
        .ok_or_else(|| SettingsError::new(field, format!("entier entre {min} et {max} attendu")))
}

/// The `soundboard` section: each field given is checked, `null` resets
/// the section.
fn apply_soundboard_patch(
    config: &mut OverlayConfig,
    object: &Map<String, Value>,
) -> Result<(), SettingsError> {
    let patch = match object.get("soundboard") {
        None => return Ok(()),
        Some(Value::Null) => {
            config.soundboard = SoundboardSettings::default();
            return Ok(());
        }
        Some(Value::Object(patch)) => patch,
        Some(_) => {
            return Err(SettingsError::new(
                "soundboard",
                "objet JSON ou null attendu",
            ))
        }
    };
    let flag = |key: &str| {
        bool_value(patch, key)
            .map_err(|error| SettingsError::new(format!("soundboard.{key}"), error.message))
    };
    let settings = &mut config.soundboard;
    if let Some(output_id) = text_or_null(patch, "outputId", "soundboard.outputId")? {
        settings.output_id = output_id;
    }
    if let Some(monitor) = flag("monitor")? {
        settings.monitor = monitor;
    }
    if let Some(mode) = patch.get("micMode") {
        settings.mic_mode = serde_json::from_value::<MicLevelMode>(mode.clone()).map_err(|_| {
            SettingsError::new("soundboard.micMode", "« voice » ou « fixed » attendu")
        })?;
    }
    if let Some(offset) = db_value(
        patch,
        "micOffsetDb",
        "soundboard.micOffsetDb",
        MIN_OFFSET_DB,
        MAX_OFFSET_DB,
        false,
    )? {
        settings.mic_offset_db = offset.unwrap_or_default();
    }
    if let Some(gain) = db_value(
        patch,
        "micGainDb",
        "soundboard.micGainDb",
        MIN_GAIN_DB,
        MAX_MIC_GAIN_DB,
        true,
    )? {
        settings.mic_gain_db = gain;
    }
    if let Some(gain) = db_value(
        patch,
        "monitorGainDb",
        "soundboard.monitorGainDb",
        MIN_GAIN_DB,
        MAX_MONITOR_GAIN_DB,
        true,
    )? {
        settings.monitor_gain_db = gain;
    }
    if patch.contains_key("voiceLufs") {
        return Err(SettingsError::new(
            "soundboard.voiceLufs",
            "mesuré par l'overlay, non modifiable",
        ));
    }
    if let Some(mode) = patch.get("mode") {
        settings.mode = serde_json::from_value::<SoundboardMode>(mode.clone())
            .map_err(|_| SettingsError::new("soundboard.mode", "« cut » ou « overlap » attendu"))?;
    }
    if let Some(mute_voice) = flag("muteVoice")? {
        settings.mute_voice = mute_voice;
    }
    if let Some(push_to_talk) = flag("pushToTalk")? {
        settings.push_to_talk = push_to_talk;
    }
    if let Some(key) = text_or_null(patch, "pushToTalkKey", "soundboard.pushToTalkKey")? {
        if let Some(code) = key.as_deref() {
            if lc_win_audio::keys::scan_code(code.trim()).is_none() {
                return Err(SettingsError::new(
                    "soundboard.pushToTalkKey",
                    "touche que le push-to-talk ne sait pas presser",
                ));
            }
        }
        settings.push_to_talk_key = key;
    }
    if let Some(delay) = bounded_integer(
        patch,
        "pushToTalkReleaseMs",
        "soundboard.pushToTalkReleaseMs",
        MAX_PTT_RELEASE_MS,
    )? {
        settings.push_to_talk_release_ms = delay;
    }
    Ok(())
}

/// Applies a partial `settings_set` payload to a copy of `base`.
///
/// Every field is validated before returning: a failure means the caller must
/// not apply anything. Volumes are clamped, the zone is kept on screen, unknown
/// alignments and invalid shortcut accelerators are rejected.
pub fn apply_settings_patch(
    base: &OverlayConfig,
    payload: &Value,
    displays: &[DisplayInfo],
) -> Result<OverlayConfig, SettingsError> {
    let object = request_object(payload)?;
    let mut config = base.clone();

    apply_volume_patch(&mut config, object)?;

    apply_guilds_patch(&mut config, object)?;

    if let Some(enabled) = bool_value(object, "generalMute")? {
        config.enabled = !enabled;
    }
    if let Some(media_muted) = bool_value(object, "mediaMuted")? {
        config.media_muted = media_muted;
    }
    if let Some(show_text) = bool_value(object, "showText")? {
        config.show_text = show_text;
    }
    if let Some(hover_preview) = bool_value(object, "hoverPreview")? {
        config.hover_preview = hover_preview;
    }
    if let Some(back_to_top) = bool_value(object, "backToTop")? {
        config.back_to_top = back_to_top;
    }
    if let Some(preview_autoplay) = bool_value(object, "previewAutoplay")? {
        config.preview_autoplay = preview_autoplay;
    }
    if let Some(detail_autoplay) = bool_value(object, "detailAutoplay")? {
        config.detail_autoplay = detail_autoplay;
    }
    if let Some(preview_sound) = bool_value(object, "previewSound")? {
        config.preview_sound = preview_sound;
    }
    if let Some(detail_sound) = bool_value(object, "detailSound")? {
        config.detail_sound = detail_sound;
    }
    if let Some(seek_back) = seek_step_value(object, "seekBackSec")? {
        config.seek_back_sec = seek_back;
    }
    if let Some(seek_forward) = seek_step_value(object, "seekForwardSec")? {
        config.seek_forward_sec = seek_forward;
    }
    if let Some(auto_start) = bool_value(object, "autoStart")? {
        config.auto_start = auto_start;
    }
    if let Some(auto_update) = bool_value(object, "autoUpdate")? {
        config.auto_update = auto_update;
    }

    apply_shortcuts_patch(&mut config, object)?;
    apply_layout_patch(&mut config, object)?;
    apply_display_patch(&mut config, object, displays)?;
    apply_profile_patch(&mut config, object)?;
    apply_soundboard_patch(&mut config, object)?;
    if let Some(raw_recorder) = object.get("recorder") {
        config
            .recorder
            .apply_patch(raw_recorder)
            .map_err(|error| SettingsError::new(error.field, error.message))?;
    }

    config.normalize();
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Membership;
    use serde_json::json;

    fn idle_update() -> UpdateStatus {
        UpdaterState::default().status()
    }

    pub(crate) fn sample_displays() -> Vec<DisplayInfo> {
        vec![
            DisplayInfo::new(0, Some("DISPLAY1".to_string()), 0, 0, 2560, 1440, 1.0),
            DisplayInfo::new(1, Some("DISPLAY2".to_string()), -1920, 0, 1920, 1080, 1.0),
        ]
    }

    fn paired_config() -> OverlayConfig {
        let mut config = OverlayConfig::default();
        config.join(Membership {
            server_url: "https://example.test".to_string(),
            guild_id: "111".to_string(),
            client_token: "token".to_string(),
            ..Membership::default()
        });
        config
    }

    #[test]
    fn settings_set_volume_is_clamped_and_guild_volumes_are_merged() {
        let config = paired_config();
        let patched = apply_settings_patch(
            &config,
            &json!({ "volume": 4.0, "guilds": { "111": { "volume": -2.0 }, "unknown": { "volume": 0.5 } } }),
            &sample_displays(),
        )
        .expect("valid payload");
        assert_eq!(patched.volume, 1.0);
        assert_eq!(
            patched
                .membership("111")
                .map(|membership| membership.volume),
            Some(0.0)
        );
        assert_eq!(patched.memberships.len(), 1);
        // The renderer receives the guild volumes at each settings change: it
        // recomputes the volume of the media already playing from them.
        assert_eq!(
            patched.view().guild_volumes,
            std::collections::BTreeMap::from([("111".to_string(), 0.0)])
        );
    }

    #[test]
    fn settings_set_mutes_media_sound_and_sets_a_guild_display() {
        let mut config = paired_config();
        config.layout.align = LayoutAnchor::BottomRight;
        let patched = apply_settings_patch(
            &config,
            &json!({
                "mediaMuted": true,
                "guilds": { "111": {
                    "mediaMuted": true,
                    "showText": false,
                    "layout": { "zone": { "x": 0.5, "width": 0.5 } }
                } }
            }),
            &sample_displays(),
        )
        .expect("valid payload");
        assert!(patched.media_muted);
        let guild = patched.membership("111").expect("guild");
        assert!(guild.media_muted);
        assert_eq!(guild.show_text, Some(false));
        let layout = guild.layout.as_ref().expect("guild layout");
        assert_eq!(layout.zone.x, 0.5);
        assert_eq!(layout.zone.width, 0.5);
        assert_eq!(
            layout.align,
            LayoutAnchor::BottomRight,
            "starts from the device layout"
        );
        assert_eq!(patched.layout, config.layout, "device layout untouched");
        let view = patched.view();
        assert!(view.media_muted);
        assert_eq!(view.media_muted_guilds, vec!["111".to_string()]);

        let reset = apply_settings_patch(
            &patched,
            &json!({ "guilds": { "111": { "showText": null, "layout": null } } }),
            &sample_displays(),
        )
        .expect("valid payload");
        let guild = reset.membership("111").expect("guild");
        assert_eq!(guild.show_text, None);
        assert_eq!(guild.layout, None);

        let error = apply_settings_patch(
            &config,
            &json!({ "guilds": { "111": { "layout": { "align": "middle" } } } }),
            &sample_displays(),
        )
        .expect_err("unknown align");
        assert_eq!(error.field, "guilds.111.layout.align");
    }

    #[test]
    fn settings_set_round_trips_hover_preview_from_an_old_config() {
        let (config, warnings) = OverlayConfig::from_json_value(&json!({ "volume": 0.6 }));
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        assert!(config.hover_preview, "the hover preview is on by default");

        let view = build_settings_view(&config, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        assert_eq!(value["hoverPreview"], json!(true));

        let patched = apply_settings_patch(
            &config,
            &json!({ "hoverPreview": false }),
            &sample_displays(),
        )
        .expect("valid payload");
        assert!(!patched.hover_preview);
        let view = build_settings_view(&patched, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        assert_eq!(value["hoverPreview"], json!(false));

        // The old key is dropped: it no longer drives the setting.
        let legacy = apply_settings_patch(
            &config,
            &json!({ "hoverDetails": false }),
            &sample_displays(),
        )
        .expect("unknown keys are ignored");
        assert!(legacy.hover_preview);

        let error = apply_settings_patch(
            &config,
            &json!({ "hoverPreview": "off" }),
            &sample_displays(),
        )
        .expect_err("boolean only");
        assert_eq!(error.field, "hoverPreview");
    }

    #[test]
    fn settings_set_round_trips_automatic_updates_from_an_old_config() {
        let (config, warnings) = OverlayConfig::from_json_value(&json!({ "volume": 0.6 }));
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        assert!(
            config.auto_update,
            "an old config installs updates automatically"
        );

        let view = build_settings_view(&config, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        assert_eq!(value["autoUpdate"], json!(true));

        let patched =
            apply_settings_patch(&config, &json!({ "autoUpdate": false }), &sample_displays())
                .expect("valid payload");
        assert!(!patched.auto_update);
        let view = build_settings_view(&patched, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        assert_eq!(value["autoUpdate"], json!(false));

        let error =
            apply_settings_patch(&config, &json!({ "autoUpdate": "off" }), &sample_displays())
                .expect_err("boolean only");
        assert_eq!(error.field, "autoUpdate");
    }

    #[test]
    fn settings_set_round_trips_back_to_top_from_an_old_config() {
        let (config, warnings) = OverlayConfig::from_json_value(&json!({ "volume": 0.6 }));
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        assert!(config.back_to_top, "the floating button is on by default");

        let view = build_settings_view(&config, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        assert_eq!(value["backToTop"], json!(true));

        let patched =
            apply_settings_patch(&config, &json!({ "backToTop": false }), &sample_displays())
                .expect("valid payload");
        assert!(!patched.back_to_top);
        let view = build_settings_view(&patched, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        assert_eq!(value["backToTop"], json!(false));

        let error =
            apply_settings_patch(&config, &json!({ "backToTop": "off" }), &sample_displays())
                .expect_err("boolean only");
        assert_eq!(error.field, "backToTop");
    }

    #[test]
    fn settings_set_round_trips_media_playback_from_an_old_config() {
        let (config, warnings) = OverlayConfig::from_json_value(&json!({ "volume": 0.6 }));
        assert!(warnings.is_empty(), "warnings: {warnings:?}");

        let view = build_settings_view(&config, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        assert_eq!(
            value["previewAutoplay"],
            json!(true),
            "the previews play by default"
        );
        assert_eq!(
            value["detailAutoplay"],
            json!(true),
            "the window plays by default"
        );
        assert_eq!(
            value["previewSound"],
            json!(false),
            "the previews stay silent by default"
        );
        assert_eq!(
            value["detailSound"],
            json!(false),
            "the window stays silent by default"
        );

        let patched = apply_settings_patch(
            &config,
            &json!({
                "previewAutoplay": false,
                "detailAutoplay": false,
                "previewSound": true,
                "detailSound": true,
            }),
            &sample_displays(),
        )
        .expect("valid payload");
        assert!(!patched.preview_autoplay);
        assert!(!patched.detail_autoplay);
        assert!(patched.preview_sound);
        assert!(patched.detail_sound);
        let view = build_settings_view(&patched, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        assert_eq!(
            value["previewAutoplay"],
            json!(false),
            "previewAutoplay follows the patch"
        );
        assert_eq!(
            value["detailAutoplay"],
            json!(false),
            "detailAutoplay follows the patch"
        );
        assert_eq!(
            value["previewSound"],
            json!(true),
            "previewSound follows the patch"
        );
        assert_eq!(
            value["detailSound"],
            json!(true),
            "detailSound follows the patch"
        );

        // A partial patch only moves the field it names.
        let partial = apply_settings_patch(
            &patched,
            &json!({ "previewSound": false }),
            &sample_displays(),
        )
        .expect("valid payload");
        assert!(!partial.preview_sound);
        assert!(partial.detail_sound);
        assert!(!partial.preview_autoplay);

        let error = apply_settings_patch(
            &config,
            &json!({ "detailSound": "off" }),
            &sample_displays(),
        )
        .expect_err("boolean only");
        assert_eq!(error.field, "detailSound");
    }

    #[test]
    fn settings_set_carries_the_device_seek_steps() {
        let config = paired_config();
        let patched = apply_settings_patch(
            &config,
            &json!({ "seekBackSec": 8, "seekForwardSec": 20 }),
            &sample_displays(),
        )
        .expect("valid steps");
        assert_eq!(patched.seek_back_sec, 8);
        assert_eq!(patched.seek_forward_sec, 20);
        let value = serde_json::to_value(build_settings_view(
            &patched,
            &sample_displays(),
            Some(0),
            true,
            idle_update(),
        ))
        .expect("serializable view");
        assert_eq!(value["seekBackSec"], json!(8));
        assert_eq!(value["seekForwardSec"], json!(20));

        for invalid in [
            json!({ "seekBackSec": 0 }),
            json!({ "seekForwardSec": 301 }),
        ] {
            let error = apply_settings_patch(&config, &invalid, &sample_displays())
                .expect_err("out of bounds");
            assert!(error.field.starts_with("seek"));
        }
        let error =
            apply_settings_patch(&config, &json!({ "seekBackSec": 5.5 }), &sample_displays())
                .expect_err("integer only");
        assert_eq!(error.field, "seekBackSec");
    }

    #[test]
    fn settings_set_rejects_unknown_align_without_mutating_the_base() {
        let config = paired_config();
        let before = config.clone();
        let error = apply_settings_patch(
            &config,
            &json!({ "volume": 0.4, "layout": { "align": "middle" } }),
            &sample_displays(),
        )
        .expect_err("unknown align");
        assert_eq!(error.field, "layout.align");
        assert_eq!(config, before);

        let error = apply_settings_patch(
            &config,
            &json!({ "layout": { "zone": { "x": "left" } } }),
            &sample_displays(),
        )
        .expect_err("zone numbers only");
        assert_eq!(error.field, "layout.zone.x");
    }

    #[test]
    fn settings_set_zone_is_partial_and_kept_on_screen() {
        let mut config = paired_config();
        config.layout.zone = LayoutZone {
            x: 0.1,
            y: 0.1,
            width: 0.5,
            height: 0.5,
        };
        let patched = apply_settings_patch(
            &config,
            &json!({ "layout": { "align": "right", "zone": { "x": 0.8 } } }),
            &sample_displays(),
        )
        .expect("valid layout");
        assert_eq!(patched.layout.align, LayoutAnchor::Right);
        assert_eq!(
            patched.layout.zone,
            LayoutZone {
                x: 0.5,
                y: 0.1,
                width: 0.5,
                height: 0.5,
            }
        );

        let reset = apply_settings_patch(&config, &json!({ "layout": { "zone": null } }), &[])
            .expect("reset zone");
        assert_eq!(reset.layout.zone, LayoutZone::default());
    }

    #[test]
    fn settings_set_rejects_duplicate_global_shortcut() {
        let error = apply_settings_patch(
            &paired_config(),
            &json!({ "shortcuts": { "stop": "Ctrl+Shift+S", "muteAll": "Ctrl+Shift+S" } }),
            &sample_displays(),
        )
        .expect_err("duplicate shortcut");
        assert_eq!(error.field, "shortcuts.muteAll");
    }

    #[test]
    fn settings_set_stores_and_clears_the_local_stop_shortcut() {
        let patched = apply_settings_patch(
            &paired_config(),
            &json!({ "shortcuts": { "stopLocal": "  Ctrl+Shift+L " } }),
            &sample_displays(),
        )
        .expect("local stop shortcut");
        assert_eq!(
            patched.shortcuts.stop_local.as_deref(),
            Some("Ctrl+Shift+L")
        );
        let view = build_settings_view(&patched, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        assert_eq!(value["shortcuts"]["stopLocal"], json!("Ctrl+Shift+L"));

        let cleared = apply_settings_patch(
            &patched,
            &json!({ "shortcuts": { "stopLocal": null } }),
            &sample_displays(),
        )
        .expect("cleared shortcut");
        assert!(cleared.shortcuts.stop_local.is_none());
    }

    #[test]
    fn settings_set_stores_and_clears_every_soundboard_shortcut() {
        let fields = [
            ("soundboardStop", "Ctrl+Alt+1"),
            ("soundboardPause", "Ctrl+Alt+2"),
            ("soundboardReplay", "Ctrl+Alt+3"),
            ("soundboardRandom", "Ctrl+Alt+4"),
            ("soundboardNext", "Ctrl+Alt+5"),
            ("soundboardPrevious", "Ctrl+Alt+6"),
            ("soundboardSaveReplay", "Ctrl+Alt+7"),
        ];
        let mut config = paired_config();
        for (field, accelerator) in fields {
            config = apply_settings_patch(
                &config,
                &json!({ "shortcuts": { field: format!("  {accelerator} ") } }),
                &sample_displays(),
            )
            .unwrap_or_else(|error| panic!("{field}: {error:?}"));
        }
        let view = build_settings_view(&config, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        for (field, accelerator) in fields {
            assert_eq!(value["shortcuts"][field], json!(accelerator), "{field}");
        }
        let entries = config.shortcuts.entries();
        for (field, accelerator) in fields {
            let key = format!("shortcuts.{field}");
            assert!(
                entries.contains(&(key.as_str(), Some(accelerator))),
                "{key} is stored"
            );
        }

        for (field, _) in fields {
            config = apply_settings_patch(
                &config,
                &json!({ "shortcuts": { field: null } }),
                &sample_displays(),
            )
            .unwrap_or_else(|error| panic!("{field}: {error:?}"));
        }
        assert_eq!(config.shortcuts, ShortcutSettings::default());
    }

    #[test]
    fn settings_set_refuses_a_soundboard_shortcut_already_taken() {
        let mut config = paired_config();
        config.shortcuts.stop = Some("Ctrl+Shift+S".to_string());
        config.shortcuts.soundboard_next = Some("Ctrl+Alt+N".to_string());
        config
            .media_bindings
            .insert("Ctrl+Alt+M".to_string(), "media-1".to_string());
        for (field, taken) in [
            ("soundboardStop", "Control+Shift+S"),
            ("soundboardPrevious", "Ctrl+Alt+N"),
            ("soundboardRandom", "Ctrl+Alt+M"),
            (
                "soundboardPause",
                crate::shortcuts::MANUAL_RELOAD_ACCELERATOR,
            ),
            ("soundboardReplay", "not a key"),
            ("soundboardSaveReplay", "Ctrl+Alt+N"),
        ] {
            let error = apply_settings_patch(
                &config,
                &json!({ "shortcuts": { field: taken } }),
                &sample_displays(),
            )
            .expect_err(field);
            assert_eq!(error.field, format!("shortcuts.{field}"), "{taken}");
        }
    }

    #[test]
    fn settings_set_stores_and_clears_the_open_board_shortcut() {
        let patched = apply_settings_patch(
            &paired_config(),
            &json!({ "shortcuts": { "openBoard": " Ctrl+Shift+B " } }),
            &sample_displays(),
        )
        .expect("open board shortcut");
        assert_eq!(
            patched.shortcuts.open_board.as_deref(),
            Some("Ctrl+Shift+B")
        );
        let view = build_settings_view(&patched, &sample_displays(), Some(0), true, idle_update());
        let value = serde_json::to_value(view).expect("serializable view");
        assert_eq!(value["shortcuts"]["openBoard"], json!("Ctrl+Shift+B"));

        let cleared = apply_settings_patch(
            &patched,
            &json!({ "shortcuts": { "openBoard": null } }),
            &sample_displays(),
        )
        .expect("cleared shortcut");
        assert!(cleared.shortcuts.open_board.is_none());
    }

    #[test]
    fn settings_set_rejects_an_open_board_shortcut_used_by_another_action() {
        let mut config = paired_config();
        config.shortcuts.stop = Some("Ctrl+Shift+S".to_string());
        let error = apply_settings_patch(
            &config,
            &json!({ "shortcuts": { "openBoard": "Control+Shift+S" } }),
            &sample_displays(),
        )
        .expect_err("duplicate shortcut");
        assert_eq!(error.field, "shortcuts.openBoard");
    }

    #[test]
    fn settings_set_rejects_a_local_stop_shortcut_used_by_another_action() {
        let mut config = paired_config();
        config.shortcuts.stop = Some("Ctrl+Shift+S".to_string());
        config.shortcuts.mute_all = Some("Ctrl+Alt+M".to_string());
        // `Control` is an alias of `Ctrl`: the same key combination.
        for taken in ["Control+Shift+S", "Ctrl+Alt+M"] {
            let error = apply_settings_patch(
                &config,
                &json!({ "shortcuts": { "stopLocal": taken } }),
                &sample_displays(),
            )
            .expect_err("duplicate shortcut");
            assert!(
                error.field == "shortcuts.stopLocal" || error.field == "shortcuts.muteAll",
                "unexpected field {}",
                error.field
            );
        }
        let error = apply_settings_patch(
            &config,
            &json!({ "shortcuts": { "stopLocal": "not a key" } }),
            &sample_displays(),
        )
        .expect_err("invalid shortcut");
        assert_eq!(error.field, "shortcuts.stopLocal");
        let error = apply_settings_patch(
            &config,
            &json!({ "shortcuts": { "stopLocal": crate::shortcuts::MANUAL_RELOAD_ACCELERATOR } }),
            &sample_displays(),
        )
        .expect_err("reserved shortcut");
        assert_eq!(error.field, "shortcuts.stopLocal");
    }

    #[test]
    fn settings_set_rejects_a_shortcut_bound_to_a_media() {
        let mut config = paired_config();
        config.media_bindings.insert(
            "CommandOrControl+Shift+S".to_string(),
            "media-1".to_string(),
        );
        let error = apply_settings_patch(
            &config,
            &json!({ "shortcuts": { "stop": "Ctrl+Shift+S" } }),
            &sample_displays(),
        )
        .expect_err("media binding collision");
        assert_eq!(error.field, "shortcuts.stop");
    }

    #[test]
    fn settings_set_accepts_an_escape_shortcut() {
        let patched = apply_settings_patch(
            &paired_config(),
            &json!({ "shortcuts": { "stop": "Shift+Escape", "muteAll": "CommandOrControl+Alt+Escape" } }),
            &sample_displays(),
        )
        .expect("escape shortcuts");
        assert_eq!(patched.shortcuts.stop.as_deref(), Some("Shift+Escape"));
        assert_eq!(
            patched.shortcuts.mute_all.as_deref(),
            Some("CommandOrControl+Alt+Escape")
        );
    }

    #[test]
    fn settings_set_response_matches_the_board_shape() {
        let view = build_settings_view(
            &paired_config(),
            &sample_displays(),
            Some(0),
            false,
            idle_update(),
        );
        let failure =
            serde_json::to_value(SettingsSetResponse::failure("volume", "test", view.clone()))
                .expect("failure json");
        assert_eq!(failure["ok"], json!(false));
        assert_eq!(failure["field"], json!("volume"));
        assert_eq!(failure["message"], json!("test"));
        assert_eq!(failure["settings"]["volume"], json!(1.0));

        let success =
            serde_json::to_value(SettingsSetResponse::success(view)).expect("success json");
        assert_eq!(success["ok"], json!(true));
        assert!(success.get("field").is_none());
        assert!(success.get("message").is_none());
    }

    #[test]
    fn shortcut_cleared_with_null() {
        let mut config = paired_config();
        config.shortcuts.stop = Some("Ctrl+Shift+S".to_string());
        let patched = apply_settings_patch(
            &config,
            &json!({ "shortcuts": { "stop": null } }),
            &sample_displays(),
        )
        .expect("clear shortcut");
        assert!(patched.shortcuts.stop.is_none());
    }

    #[test]
    fn display_keys_are_validated_and_applied() {
        let displays = sample_displays();
        let key = displays[1].key();
        let patched = apply_settings_patch(
            &paired_config(),
            &json!({ "selectedDisplayKey": key }),
            &displays,
        )
        .expect("valid display");
        assert_eq!(patched.display_index, Some(1));
        assert_eq!(patched.display_key.as_deref(), Some(key.as_str()));

        let error = apply_settings_patch(
            &paired_config(),
            &json!({ "selectedDisplayKey": "missing" }),
            &displays,
        )
        .expect_err("unknown display");
        assert_eq!(error.field, "selectedDisplayKey");
    }

    #[test]
    fn display_key_without_the_enumeration_index_is_applied() {
        // La clé publiée par l'interface n'inclut plus l'index d'énumération :
        // elle doit correspondre à l'écran même quand l'ordre a changé.
        let displays = sample_displays();
        let stable_key = "-1920,0,1920,1080";
        let patched = apply_settings_patch(
            &paired_config(),
            &json!({ "selectedDisplayKey": stable_key }),
            &displays,
        )
        .expect("stable display key");
        assert_eq!(patched.display_index, Some(1));
        assert_eq!(patched.display_key.as_deref(), Some(stable_key));
    }

    #[test]
    fn a_legacy_display_key_is_still_applied() {
        // Clé « x,y,w,h,index » d'une page de réglages antérieure : elle
        // désigne le même écran et la frappe suivante la migre.
        let displays = sample_displays();
        let legacy_key = "-1920,0,1920,1080,1";
        let patched = apply_settings_patch(
            &paired_config(),
            &json!({ "selectedDisplayKey": legacy_key }),
            &displays,
        )
        .expect("legacy display key");
        assert_eq!(patched.display_index, Some(1));
        assert_eq!(patched.display_key.as_deref(), Some("-1920,0,1920,1080"));
    }

    #[test]
    fn the_selection_stores_the_hardware_identity_of_the_screen() {
        let displays = sample_displays()
            .into_iter()
            .enumerate()
            .map(|(index, display)| {
                let hardware_id = if index == 0 {
                    "GIG:41B2:PRINCIPAL"
                } else {
                    "SAM:707A:BUREAU"
                };
                display.with_hardware_id(Some(hardware_id.to_string()))
            })
            .collect::<Vec<_>>();
        let key = displays[1].key();
        let patched = apply_settings_patch(
            &paired_config(),
            &json!({ "selectedDisplayKey": key }),
            &displays,
        )
        .expect("valid display");
        assert_eq!(
            patched.display_hardware_id.as_deref(),
            Some("SAM:707A:BUREAU")
        );
        // Revenir à « Écran principal » efface aussi l'identité matérielle : la
        // garder ferait repartir l'overlay sur l'ancien écran au démarrage.
        let cleared =
            apply_settings_patch(&patched, &json!({ "selectedDisplayKey": null }), &displays)
                .expect("clear display");
        assert_eq!(cleared.display_hardware_id, None);
        assert_eq!(cleared.display_key, None);
    }

    #[test]
    fn the_settings_view_shows_the_screen_that_holds_the_overlay() {
        // Clé périmée (les écrans ont échangé leurs places) retrouvée par le
        // nom du moniteur : le sélecteur doit afficher cet écran, pas
        // retomber sur « Écran principal ».
        let displays = sample_displays();
        let mut config = paired_config();
        config.display_key = Some("-9999,0,2560,1440".to_string());
        config.display_index = Some(1);
        config.display_label = Some("DISPLAY2".to_string());
        let view = build_settings_view(&config, &displays, Some(0), true, idle_update());
        assert_eq!(
            view.selected_display_key.as_deref(),
            Some("-1920,0,1920,1080")
        );
    }

    #[test]
    fn test_media_payload_is_local_and_has_no_job_id() {
        let mut config = paired_config();
        config.profile_name = Some("Quentin".to_string());
        let payload = test_media_payload(&config);
        assert!(payload.get("jobId").is_none());
        assert_eq!(payload["test"], json!(true));
        assert_eq!(payload["durationSec"], json!(5));
        assert_eq!(payload["author"]["name"], json!("Quentin"));
        assert_eq!(payload["text"]["value"], json!("Média de test"));
        assert_eq!(payload["media"]["kind"], json!("image"));
        assert_eq!(payload["media"]["url"], json!("assets/test-media.svg"));

        config.profile_name = Some("   ".to_string());
        assert_eq!(
            test_media_payload(&config)["author"]["name"],
            json!("LiveChat")
        );
    }

    #[test]
    fn layout_preview_payload_holds_the_test_card() {
        let payload = layout_preview_payload(&paired_config());
        assert!(payload.get("jobId").is_none());
        assert_eq!(payload["test"], json!(true));
        assert_eq!(payload["hold"], json!(true));
        assert_eq!(payload["durationSec"], json!(LAYOUT_PREVIEW_COUNTDOWN_SEC));
        assert_eq!(payload["media"]["url"], json!("assets/test-media.svg"));
        assert_eq!(payload["text"]["value"], json!("Aperçu de la mise en page"));
    }

    #[test]
    fn preview_layout_applies_the_draft_without_touching_the_config() {
        let mut config = paired_config();
        config.layout.zone.width = 0.4;
        let layout = preview_layout(&config, &json!({ "layout": { "align": "bottom-right" } }))
            .expect("valid draft");
        assert_eq!(layout.align, LayoutAnchor::BottomRight);
        assert_eq!(
            layout.zone.width, 0.4,
            "fields left out keep the saved value"
        );
        assert_eq!(config.layout.align, LayoutAnchor::Center);

        let error = preview_layout(&config, &json!({ "layout": { "align": "middle" } }))
            .expect_err("unknown align");
        assert_eq!(error.field, "layout.align");
        let error = preview_layout(&config, &json!({})).expect_err("layout required");
        assert_eq!(error.field, "layout");
    }

    #[test]
    fn settings_view_matches_the_board_contract() {
        let mut config = paired_config();
        config.layout.zone.width = 0.7;
        config.shortcuts.stop = Some("Ctrl+Shift+S".to_string());
        config.profile_name = Some("Quentin".to_string());
        let displays = sample_displays();
        let view = build_settings_view(&config, &displays, Some(0), true, idle_update());
        assert_eq!(view.version, env!("CARGO_PKG_VERSION"));
        assert!(!view.general_mute);
        assert_eq!(view.guilds.get("111").map(|guild| guild.volume), Some(1.0));
        assert!(!view.media_muted);
        assert_eq!(view.displays[0].label, "Écran 1 — 2560 × 1440 (principal)");
        assert!(view.displays[0].primary);
        assert_eq!(view.displays[1].label, "Écran 2 — 1920 × 1080");
        assert_eq!(view.layout.zone.width, 0.7);
        assert!(view.auto_start);
        assert!(view.auto_update);
        assert!(!view.placing);

        let value = serde_json::to_value(view).expect("serialize");
        assert_eq!(value["placing"], json!(false));
        assert_eq!(value["layout"]["zone"]["width"], json!(0.7));
        assert_eq!(value["shortcuts"]["stop"], json!("Ctrl+Shift+S"));
        assert_eq!(value["profile"]["displayName"], json!("Quentin"));
        assert_eq!(value["autoUpdate"], json!(true));
        assert_eq!(value["update"]["state"], json!("idle"));
    }

    #[test]
    fn settings_view_shows_the_monitor_short_name() {
        let displays = sample_displays()
            .into_iter()
            .enumerate()
            .map(|(index, display)| {
                let short_name = if index == 0 { "G27q-20" } else { "LC27G5xT" };
                display.with_short_name(Some(short_name.to_string()))
            })
            .collect::<Vec<_>>();
        let view = build_settings_view(&paired_config(), &displays, Some(0), true, idle_update());
        assert_eq!(
            view.displays[0].label,
            "Écran 1 — G27q-20 (2560 × 1440, principal)"
        );
        assert_eq!(view.displays[1].label, "Écran 2 — LC27G5xT (1920 × 1080)");
    }

    #[test]
    fn the_soundboard_section_is_patched_field_by_field_and_shown() {
        let base = paired_config();
        let patched = apply_settings_patch(
            &base,
            &json!({ "soundboard": {
                "outputId": "{0.0.0.00000000}.{headphones}",
                "micMode": "fixed",
                "micOffsetDb": -7,
                "micGainDb": -12.0,
                "monitorGainDb": null,
                "mode": "overlap",
                "pushToTalk": true,
                "pushToTalkKey": "F13",
                "pushToTalkReleaseMs": 500.0
            } }),
            &sample_displays(),
        )
        .unwrap();
        let settings = &patched.soundboard;
        assert_eq!(
            settings.output_id.as_deref(),
            Some("{0.0.0.00000000}.{headphones}")
        );
        assert_eq!(settings.mic_mode, MicLevelMode::Fixed);
        assert_eq!(settings.mic_offset_db, -7);
        assert_eq!(settings.mic_gain_db, Some(-12));
        assert_eq!(settings.monitor_gain_db, None);
        assert_eq!(settings.mode, SoundboardMode::Overlap);
        assert!(settings.push_to_talk);
        assert_eq!(settings.push_to_talk_key.as_deref(), Some("F13"));
        assert_eq!(settings.push_to_talk_release_ms, 500);
        // Fields left out keep their value.
        assert_eq!(settings.voice_lufs, base.soundboard.voice_lufs);
        assert_eq!(settings.monitor, base.soundboard.monitor);
        let view = build_settings_view(&patched, &sample_displays(), Some(0), false, idle_update());
        assert_eq!(&view.soundboard, settings);
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["soundboard"]["pushToTalkKey"], "F13");

        // `null` clears the output and the key, then the whole section.
        let cleared = apply_settings_patch(
            &patched,
            &json!({ "soundboard": { "outputId": null, "pushToTalkKey": null } }),
            &sample_displays(),
        )
        .unwrap();
        assert_eq!(cleared.soundboard.output_id, None);
        assert_eq!(cleared.soundboard.push_to_talk_key, None);
        let reset =
            apply_settings_patch(&patched, &json!({ "soundboard": null }), &sample_displays())
                .unwrap();
        assert_eq!(reset.soundboard, SoundboardSettings::default());
    }

    #[test]
    fn an_invalid_soundboard_field_refuses_the_whole_patch() {
        let base = paired_config();
        let cases = [
            (json!({ "micGainDb": 13 }), "soundboard.micGainDb"),
            (json!({ "micGainDb": -41 }), "soundboard.micGainDb"),
            (json!({ "micGainDb": 2.5 }), "soundboard.micGainDb"),
            (json!({ "micGainDb": "loud" }), "soundboard.micGainDb"),
            (json!({ "monitorGainDb": 7 }), "soundboard.monitorGainDb"),
            (json!({ "micOffsetDb": 13 }), "soundboard.micOffsetDb"),
            (json!({ "micOffsetDb": -21 }), "soundboard.micOffsetDb"),
            (json!({ "micOffsetDb": null }), "soundboard.micOffsetDb"),
            (json!({ "micMode": "loud" }), "soundboard.micMode"),
            // Only the voice thread writes the measured loudness.
            (json!({ "voiceLufs": -23.0 }), "soundboard.voiceLufs"),
            (json!({ "mode": "shuffle" }), "soundboard.mode"),
            (json!({ "monitor": "yes" }), "soundboard.monitor"),
            (json!({ "muteVoice": 1 }), "soundboard.muteVoice"),
            (
                json!({ "pushToTalkKey": "MediaPlayPause" }),
                "soundboard.pushToTalkKey",
            ),
            (json!({ "pushToTalkKey": 47 }), "soundboard.pushToTalkKey"),
            (
                json!({ "pushToTalkReleaseMs": 2001 }),
                "soundboard.pushToTalkReleaseMs",
            ),
            (json!({ "outputId": false }), "soundboard.outputId"),
        ];
        for (section, field) in cases {
            let error = apply_settings_patch(
                &base,
                &json!({ "soundboard": section, "showText": false }),
                &sample_displays(),
            )
            .unwrap_err();
            assert_eq!(error.field, field, "{section}");
        }
        let error = apply_settings_patch(&base, &json!({ "soundboard": [] }), &sample_displays())
            .unwrap_err();
        assert_eq!(error.field, "soundboard");
    }

    #[test]
    fn every_soundboard_db_bound_is_inclusive() {
        let base = paired_config();
        // (key, lowest accepted, highest accepted)
        let bounds = [
            ("micOffsetDb", -20, 12),
            ("micGainDb", -40, 12),
            ("monitorGainDb", -40, 6),
        ];
        for (key, min, max) in bounds {
            for accepted in [min, max] {
                let patched = apply_settings_patch(
                    &base,
                    &json!({ "soundboard": { key: accepted } }),
                    &sample_displays(),
                )
                .unwrap_or_else(|error| panic!("{key} = {accepted} refused: {error:?}"));
                let stored = match key {
                    "micOffsetDb" => Some(patched.soundboard.mic_offset_db),
                    "micGainDb" => patched.soundboard.mic_gain_db,
                    _ => patched.soundboard.monitor_gain_db,
                };
                assert_eq!(stored, Some(accepted), "{key} = {accepted}");
            }
            for refused in [min - 1, max + 1] {
                let error = apply_settings_patch(
                    &base,
                    &json!({ "soundboard": { key: refused } }),
                    &sample_displays(),
                )
                .expect_err(&format!("{key} = {refused} accepted"));
                assert_eq!(error.field, format!("soundboard.{key}"));
            }
        }
    }
}
