//! `RecorderSettings`: the `recorder` section of the settings and of
//! `config.json`, the replay recorder of this device.

use lc_recorder::{DEFAULT_SECONDS, MAX_SECONDS, MIN_SECONDS};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The replay recorder of this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RecorderSettings {
    /// The last seconds are kept in memory. Off until the user turns it on:
    /// nothing is captured before.
    pub enabled: bool,
    /// Seconds kept, from [`MIN_SECONDS`] to [`MAX_SECONDS`].
    pub seconds: u32,
}

impl Default for RecorderSettings {
    fn default() -> Self {
        RecorderSettings {
            enabled: false,
            seconds: DEFAULT_SECONDS,
        }
    }
}

/// A `settings_set` field refused, with the board's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchError {
    pub field: String,
    pub message: String,
}

impl PatchError {
    fn new(field: &str, message: impl Into<String>) -> PatchError {
        PatchError {
            field: field.to_owned(),
            message: message.into(),
        }
    }
}

impl RecorderSettings {
    /// Keeps the length within the bounds.
    pub fn normalize(&mut self) {
        self.seconds = lc_recorder::clamp_seconds(self.seconds);
    }

    /// The `recorder` value of `config.json`. Tolerant: an invalid field keeps
    /// its default and is reported in `warnings`.
    pub fn from_config(raw: Option<&Value>, warnings: &mut Vec<String>) -> RecorderSettings {
        let mut settings = RecorderSettings::default();
        let Some(raw) = raw.filter(|raw| !raw.is_null()) else {
            return settings;
        };
        let Some(object) = raw.as_object() else {
            warnings.push(format!(
                "champ recorder ignoré (attendu: objet, reçu: {raw})"
            ));
            return settings;
        };
        match object.get("enabled") {
            None => {}
            Some(Value::Bool(enabled)) => settings.enabled = *enabled,
            Some(other) => warnings.push(format!(
                "champ recorder.enabled ignoré (attendu: booléen, reçu: {other})"
            )),
        }
        if let Some(value) = object.get("seconds") {
            match seconds_of(value) {
                Some(seconds) => settings.seconds = seconds,
                None => warnings.push(format!(
                    "champ recorder.seconds ignoré (attendu: entier entre {MIN_SECONDS} et \
                     {MAX_SECONDS}, reçu: {value}); défaut {DEFAULT_SECONDS} utilisé"
                )),
            }
        }
        settings
    }

    /// Applies the `recorder` value of a `settings_set` payload: `null` goes
    /// back to the defaults, an object changes the fields it holds. On error
    /// nothing changes.
    pub fn apply_patch(&mut self, raw: &Value) -> Result<(), PatchError> {
        let object = match raw {
            Value::Null => {
                *self = RecorderSettings::default();
                return Ok(());
            }
            Value::Object(object) => object,
            _ => return Err(PatchError::new("recorder", "objet JSON ou null attendu")),
        };
        let mut next = *self;
        match object.get("enabled") {
            None => {}
            Some(Value::Bool(enabled)) => next.enabled = *enabled,
            Some(_) => {
                return Err(PatchError::new(
                    "recorder.enabled",
                    "valeur booléenne attendue",
                ))
            }
        }
        if let Some(value) = object.get("seconds") {
            next.seconds = seconds_of(value).ok_or_else(|| {
                PatchError::new(
                    "recorder.seconds",
                    format!("entier entre {MIN_SECONDS} et {MAX_SECONDS} attendu"),
                )
            })?;
        }
        *self = next;
        Ok(())
    }
}

/// A whole number of seconds within the bounds (`30.0` counts as 30).
fn seconds_of(value: &Value) -> Option<u32> {
    let number = value
        .as_f64()
        .filter(|number| number.is_finite() && number.fract() == 0.0)?;
    (f64::from(MIN_SECONDS)..=f64::from(MAX_SECONDS))
        .contains(&number)
        .then_some(number as u32)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::OverlayConfig;

    fn parsed(raw: Value) -> (RecorderSettings, Vec<String>) {
        let mut warnings = Vec::new();
        let settings = RecorderSettings::from_config(Some(&raw), &mut warnings);
        (settings, warnings)
    }

    #[test]
    fn the_recorder_starts_off_with_thirty_seconds() {
        let settings = RecorderSettings::default();
        assert!(!settings.enabled);
        assert_eq!(settings.seconds, 30);
        assert_eq!(
            serde_json::to_value(settings).unwrap(),
            json!({ "enabled": false, "seconds": 30 })
        );
    }

    #[test]
    fn a_config_without_recorder_keeps_the_defaults_silently() {
        let mut warnings = Vec::new();
        assert_eq!(
            RecorderSettings::from_config(None, &mut warnings),
            RecorderSettings::default()
        );
        assert_eq!(parsed(Value::Null), (RecorderSettings::default(), vec![]));
        assert!(warnings.is_empty());
    }

    #[test]
    fn a_valid_config_is_read_back() {
        let (settings, warnings) = parsed(json!({ "enabled": true, "seconds": 90 }));
        assert_eq!(
            settings,
            RecorderSettings {
                enabled: true,
                seconds: 90
            }
        );
        assert!(warnings.is_empty());
        // A whole float is a whole number of seconds.
        assert_eq!(parsed(json!({ "seconds": 45.0 })).0.seconds, 45);
    }

    #[test]
    fn each_invalid_config_field_keeps_its_default_and_is_reported() {
        let (settings, warnings) = parsed(json!({ "enabled": "yes", "seconds": 90 }));
        assert_eq!(
            settings,
            RecorderSettings {
                enabled: false,
                seconds: 90
            }
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("recorder.enabled"), "{warnings:?}");

        let (settings, warnings) = parsed(json!({ "enabled": true, "seconds": "long" }));
        assert_eq!(
            settings,
            RecorderSettings {
                enabled: true,
                seconds: 30
            }
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("recorder.seconds"), "{warnings:?}");

        let (settings, warnings) = parsed(json!([1, 2]));
        assert_eq!(settings, RecorderSettings::default());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("recorder"), "{warnings:?}");
    }

    #[test]
    fn the_config_length_must_be_within_the_bounds() {
        for seconds in [5, 6, 119, 120] {
            let (settings, warnings) = parsed(json!({ "seconds": seconds }));
            assert_eq!(settings.seconds, seconds);
            assert!(warnings.is_empty(), "{seconds}: {warnings:?}");
        }
        for value in [json!(4), json!(121), json!(0), json!(-30), json!(30.5)] {
            let (settings, warnings) = parsed(json!({ "seconds": value }));
            assert_eq!(settings.seconds, 30, "{value}");
            assert_eq!(warnings.len(), 1, "{value}");
        }
    }

    #[test]
    fn normalize_brings_the_length_back_within_the_bounds() {
        for (seconds, kept) in [(0, 5), (4, 5), (5, 5), (60, 60), (120, 120), (121, 120)] {
            let mut settings = RecorderSettings {
                enabled: true,
                seconds,
            };
            settings.normalize();
            assert_eq!(settings.seconds, kept, "{seconds}");
            assert!(settings.enabled);
        }
    }

    #[test]
    fn a_patch_changes_only_the_fields_it_holds() {
        let mut settings = RecorderSettings::default();
        settings.apply_patch(&json!({ "enabled": true })).unwrap();
        assert_eq!(
            settings,
            RecorderSettings {
                enabled: true,
                seconds: 30
            }
        );
        settings.apply_patch(&json!({ "seconds": 120 })).unwrap();
        assert_eq!(
            settings,
            RecorderSettings {
                enabled: true,
                seconds: 120
            }
        );
        settings.apply_patch(&json!({})).unwrap();
        assert_eq!(settings.seconds, 120);
        settings.apply_patch(&Value::Null).unwrap();
        assert_eq!(settings, RecorderSettings::default());
    }

    #[test]
    fn a_refused_patch_changes_nothing() {
        let start = RecorderSettings {
            enabled: true,
            seconds: 60,
        };
        for (patch, field) in [
            (json!({ "enabled": 1 }), "recorder.enabled"),
            (json!({ "seconds": 4 }), "recorder.seconds"),
            (json!({ "seconds": 121 }), "recorder.seconds"),
            (json!({ "seconds": 12.5 }), "recorder.seconds"),
            (json!({ "seconds": null }), "recorder.seconds"),
            (
                json!({ "enabled": false, "seconds": "x" }),
                "recorder.seconds",
            ),
            (json!(true), "recorder"),
        ] {
            let mut settings = start;
            let error = settings.apply_patch(&patch).unwrap_err();
            assert_eq!(error.field, field, "{patch}");
            assert!(!error.message.is_empty());
            assert_eq!(settings, start, "{patch}");
        }
        let mut settings = start;
        settings.apply_patch(&json!({ "seconds": 5 })).unwrap();
        assert_eq!(settings.seconds, 5);
    }

    #[test]
    fn the_config_file_keeps_the_recorder_section() {
        let (config, warnings) = OverlayConfig::from_json_value(&json!({
            "recorder": { "enabled": true, "seconds": 75 },
        }));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            config.recorder,
            RecorderSettings {
                enabled: true,
                seconds: 75
            }
        );
        // Known key: never copied among the fields of another version.
        assert!(!config.extra.contains_key("recorder"));
        let written = serde_json::to_value(&config).unwrap();
        assert_eq!(
            written["recorder"],
            json!({ "enabled": true, "seconds": 75 })
        );
        assert_eq!(
            OverlayConfig::from_json_value(&written).0.recorder,
            config.recorder
        );
    }

    #[test]
    fn the_board_settings_show_and_change_the_recorder() {
        let config = OverlayConfig::default();
        let patched = crate::settings::apply_settings_patch(
            &config,
            &json!({ "recorder": { "enabled": true, "seconds": 15 } }),
            &[],
        )
        .unwrap();
        assert_eq!(
            patched.recorder,
            RecorderSettings {
                enabled: true,
                seconds: 15
            }
        );
        let view = crate::settings::build_settings_view(
            &patched,
            &[],
            None,
            false,
            crate::updater::UpdaterState::default().status(),
        );
        assert_eq!(view.recorder, patched.recorder);
        let error = crate::settings::apply_settings_patch(
            &config,
            &json!({ "volume": 0.5, "recorder": { "seconds": 500 } }),
            &[],
        )
        .unwrap_err();
        assert_eq!(error.field, "recorder.seconds");
    }
}
