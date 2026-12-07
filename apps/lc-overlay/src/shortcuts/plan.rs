//! Pure plan of the global shortcuts: which wanted accelerator is registered
//! and which one loses, by priority.
//!
//! Every global shortcut of the shell is a [`Wanted`] entry. Two entries with
//! the same key combination (compared by parsed identity, so `Ctrl` and
//! `Control` are one combination) cannot both be registered: the stronger
//! [`Source`] wins, and on a tie the first entry of its source wins. The loser
//! is reported as a [`Conflict`].

use serde::Serialize;
use tauri_plugin_global_shortcut::Shortcut;

use crate::config::{MediaBindings, ShortcutSettings};
use crate::soundboard::{SoundboardAction, SoundboardBinding};

/// Fallback shortcut that reloads the overlay.
pub const MANUAL_RELOAD_ACCELERATOR: &str = "CommandOrControl+Shift+Alt+R";

/// Label of the manual reload in a conflict.
pub const MANUAL_RELOAD_LABEL: &str = "Recharger l'overlay";

/// Label of a media binding in a conflict: the shell only knows its item id.
pub const MEDIA_BINDING_LABEL: &str = "Média du board";

/// Where a wanted shortcut comes from. The order of the variants is the
/// priority, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The fallback reload of the overlay.
    ManualReload,
    /// The device shortcuts of [`ShortcutSettings`] (stop, mute, board).
    Shortcut,
    /// The soundboard actions of [`ShortcutSettings`] (stop, pause…).
    SoundboardLocal,
    /// A board media bound to a key (`mediaBindings`).
    MediaBinding,
    /// A sound of the soundboard, from the server.
    SoundboardSound,
    /// The random shortcut of a soundboard category, from the server.
    SoundboardCategory,
}

impl Source {
    /// Registered in guest mode: the soundboard and the board media are not.
    pub fn allowed_for_guests(self) -> bool {
        matches!(self, Self::ManualReload | Self::Shortcut)
    }
}

/// What pressing a registered shortcut does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    ManualReload,
    Stop,
    StopLocal,
    MuteAll,
    OpenBoard,
    TriggerMedia { item_id: String },
    Soundboard(SoundboardAction),
    SaveReplay,
}

impl Action {
    /// Whether pressing the shortcut runs it: the manual reload needs the
    /// overlay enabled, a board media also a member session.
    pub fn runs(&self, enabled: bool, guest_mode: bool) -> bool {
        match self {
            Self::ManualReload => enabled,
            Self::TriggerMedia { .. } => enabled && !guest_mode,
            _ => true,
        }
    }
}

/// One shortcut the shell wants registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub accelerator: String,
    pub source: Source,
    /// The settings field (`shortcuts.stop`…) of a device or soundboard
    /// action.
    pub field: Option<&'static str>,
    /// The board item of a media binding or of a soundboard sound.
    pub item_id: Option<String>,
    /// The soundboard category of a random shortcut.
    pub category_id: Option<String>,
    /// Human name, reported as the winner of a conflict.
    pub label: String,
    pub action: Action,
}

/// Identity of a key combination. Accelerators that do not parse are compared
/// as trimmed, lower-case text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    Shortcut(u32),
    Text(String),
}

impl Key {
    pub fn of(accelerator: &str) -> Self {
        match parse(accelerator) {
            Some(shortcut) => Self::Shortcut(shortcut.id()),
            None => Self::Text(accelerator.trim().to_ascii_lowercase()),
        }
    }
}

/// Why a wanted shortcut is not registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// A stronger (or earlier) entry has the same key combination.
    Conflict,
    /// The operating system refused it (taken by another application, or
    /// not a key combination it accepts).
    OsRefused,
}

/// A wanted shortcut that is not registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub wanted: Wanted,
    pub reason: Reason,
    /// Label of the entry that took the key combination.
    pub winner: Option<String>,
}

/// `shortcut_conflicts_get` item (and `overlay://shortcut-conflicts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictView {
    pub accelerator: String,
    pub source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category_id: Option<String>,
    pub reason: Reason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner: Option<String>,
}

impl Conflict {
    pub fn view(&self) -> ConflictView {
        ConflictView {
            accelerator: self.wanted.accelerator.clone(),
            source: self.wanted.source,
            item_id: self.wanted.item_id.clone(),
            category_id: self.wanted.category_id.clone(),
            reason: self.reason,
            winner: self.winner.clone(),
        }
    }
}

/// Result of [`plan`]: the winners, one per key combination, and the losers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub register: Vec<Wanted>,
    pub conflicts: Vec<Conflict>,
}

/// Picks one winner per key combination: the strongest source, then the
/// first entry of that source. Both lists come out in priority order.
pub fn plan(desired: &[Wanted]) -> Plan {
    let mut ordered: Vec<&Wanted> = desired.iter().collect();
    // Stable: entries of one source keep their order.
    ordered.sort_by_key(|entry| entry.source);
    let mut owners: Vec<(Key, &Wanted)> = Vec::new();
    let mut result = Plan::default();
    for entry in ordered {
        let key = Key::of(&entry.accelerator);
        match owners.iter().find(|(owned, _)| *owned == key) {
            Some((_, owner)) => result.conflicts.push(Conflict {
                wanted: entry.clone(),
                reason: Reason::Conflict,
                winner: Some(owner.label.clone()),
            }),
            None => {
                owners.push((key, entry));
                result.register.push(entry.clone());
            }
        }
    }
    result
}

/// The entry that already uses `accelerator`, strongest first, ignoring the
/// entries `skip` selects (the one being edited).
pub fn check<'a>(
    wanted: &'a [Wanted],
    accelerator: &str,
    skip: impl Fn(&Wanted) -> bool,
) -> Option<&'a Wanted> {
    let key = Key::of(accelerator);
    wanted
        .iter()
        .filter(|entry| !skip(entry) && Key::of(&entry.accelerator) == key)
        .min_by_key(|entry| entry.source)
}

/// Who already uses a combination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceleratorOwner {
    pub source: Source,
    pub label: String,
}

/// `soundboard_check_accelerator` answer: `{ ok: true }` or
/// `{ ok: false, conflict: { source, label } }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceleratorCheck {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<AcceleratorOwner>,
}

/// Input check of a soundboard sound (`item_id`) or category
/// (`category_id`) shortcut: any other user of the combination refuses it.
/// Only the edited sound or category itself is left out; a media binding of
/// the same board item is another shortcut.
pub fn check_accelerator(
    wanted: &[Wanted],
    accelerator: &str,
    item_id: Option<&str>,
    category_id: Option<&str>,
) -> AcceleratorCheck {
    let editing = |entry: &Wanted| match entry.source {
        Source::SoundboardSound => item_id.is_some() && entry.item_id.as_deref() == item_id,
        Source::SoundboardCategory => {
            category_id.is_some() && entry.category_id.as_deref() == category_id
        }
        _ => false,
    };
    match check(wanted, accelerator, editing) {
        Some(owner) => AcceleratorCheck {
            ok: false,
            conflict: Some(AcceleratorOwner {
                source: owner.source,
                label: owner.label.clone(),
            }),
        },
        None => AcceleratorCheck {
            ok: true,
            conflict: None,
        },
    }
}

/// Source, action and label of a settings field of [`ShortcutSettings`].
pub fn setting_target(field: &str) -> Option<(Source, Action, &'static str)> {
    let device = |action, label| Some((Source::Shortcut, action, label));
    let soundboard =
        |action, label| Some((Source::SoundboardLocal, Action::Soundboard(action), label));
    match field {
        "shortcuts.stop" => device(Action::Stop, "Arrêter le média pour tous"),
        "shortcuts.stopLocal" => device(Action::StopLocal, "Arrêter le média chez moi"),
        "shortcuts.muteAll" => device(Action::MuteAll, "Couper tous les médias ici"),
        "shortcuts.openBoard" => device(Action::OpenBoard, "Ouvrir la board"),
        "shortcuts.soundboardStop" => {
            soundboard(SoundboardAction::Stop, "Soundboard : arrêter les sons")
        }
        "shortcuts.soundboardPause" => soundboard(
            SoundboardAction::PauseToggle,
            "Soundboard : pause ou reprise",
        ),
        "shortcuts.soundboardReplay" => soundboard(
            SoundboardAction::Replay,
            "Soundboard : rejouer le dernier son",
        ),
        "shortcuts.soundboardRandom" => soundboard(
            SoundboardAction::Random { category_id: None },
            "Soundboard : son aléatoire",
        ),
        "shortcuts.soundboardNext" => {
            soundboard(SoundboardAction::Next, "Soundboard : son suivant")
        }
        "shortcuts.soundboardPrevious" => {
            soundboard(SoundboardAction::Previous, "Soundboard : son précédent")
        }
        "shortcuts.soundboardSaveReplay" => Some((
            Source::SoundboardLocal,
            Action::SaveReplay,
            "Enregistreur : sauver le replay",
        )),
        _ => None,
    }
}

/// Everything that could be registered, in priority order, guest mode
/// ignored (input checks compare against all of it).
pub fn wanted(
    shortcuts: &ShortcutSettings,
    media_bindings: &MediaBindings,
    soundboard: &[SoundboardBinding],
) -> Vec<Wanted> {
    let mut all = vec![Wanted {
        accelerator: MANUAL_RELOAD_ACCELERATOR.to_string(),
        source: Source::ManualReload,
        field: None,
        item_id: None,
        category_id: None,
        label: MANUAL_RELOAD_LABEL.to_string(),
        action: Action::ManualReload,
    }];
    for (field, accelerator) in shortcuts.entries() {
        let (Some(accelerator), Some((source, action, label))) =
            (accelerator, setting_target(field))
        else {
            continue;
        };
        all.push(Wanted {
            accelerator: accelerator.to_string(),
            source,
            field: Some(field),
            item_id: None,
            category_id: None,
            label: label.to_string(),
            action,
        });
    }
    for (accelerator, item_id) in media_bindings {
        all.push(Wanted {
            accelerator: accelerator.clone(),
            source: Source::MediaBinding,
            field: None,
            item_id: Some(item_id.clone()),
            category_id: None,
            label: MEDIA_BINDING_LABEL.to_string(),
            action: Action::TriggerMedia {
                item_id: item_id.clone(),
            },
        });
    }
    for binding in soundboard {
        let (source, item_id, category_id) = match &binding.action {
            SoundboardAction::Play { item_id } => {
                (Source::SoundboardSound, Some(item_id.clone()), None)
            }
            SoundboardAction::Random { category_id } => {
                (Source::SoundboardCategory, None, category_id.clone())
            }
            _ => (Source::SoundboardCategory, None, None),
        };
        all.push(Wanted {
            accelerator: binding.accelerator.clone(),
            source,
            field: None,
            item_id,
            category_id,
            label: binding.label.clone(),
            action: Action::Soundboard(binding.action.clone()),
        });
    }
    all.sort_by_key(|entry| entry.source);
    all
}

/// What is registered for this session: in guest mode only the manual
/// reload and the device shortcuts.
pub fn for_session(wanted: Vec<Wanted>, guest_mode: bool) -> Vec<Wanted> {
    wanted
        .into_iter()
        .filter(|entry| !guest_mode || entry.source.allowed_for_guests())
        .collect()
}

fn parse(accelerator: &str) -> Option<Shortcut> {
    accelerator.trim().parse::<Shortcut>().ok()
}
