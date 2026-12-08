//! What these tests protect: one owner per key combination, chosen by the
//! priority of the plan (manual reload, device shortcuts, soundboard actions,
//! board media, soundboard sounds and categories); every wanted shortcut is
//! either registered or reported; the operating system never sees the same
//! combination registered twice; a strict apply that fails leaves the
//! registrations exactly as they were.

use std::collections::BTreeSet;

use proptest::prelude::*;
use serde_json::json;
use tauri_plugin_global_shortcut::Shortcut;

use super::plan::{
    check, for_session, plan, setting_target, wanted, Action, Conflict, Key, Reason, Source,
    Wanted, MANUAL_RELOAD_ACCELERATOR, MANUAL_RELOAD_LABEL, MEDIA_BINDING_LABEL,
};
use super::registry::{Registrar, Registry};
use super::{
    accelerators_match, apply_and_report, checked_accelerator, replace_media_bindings,
    replace_settings, Session,
};
use crate::config::{MediaBindings, ShortcutSettings};
use crate::soundboard::{SoundboardAction, SoundboardBinding};

const SOURCES: [Source; 6] = [
    Source::ManualReload,
    Source::Shortcut,
    Source::SoundboardLocal,
    Source::MediaBinding,
    Source::SoundboardSound,
    Source::SoundboardCategory,
];

fn entry(source: Source, accelerator: &str, label: &str) -> Wanted {
    Wanted {
        accelerator: accelerator.to_string(),
        source,
        field: None,
        item_id: None,
        category_id: None,
        label: label.to_string(),
        action: Action::TriggerMedia {
            item_id: label.to_string(),
        },
    }
}

/// Identity the operating system gives a combination (the plugin's parser),
/// independent of the code under test.
fn os_id(accelerator: &str) -> Option<u32> {
    accelerator
        .trim()
        .parse::<Shortcut>()
        .ok()
        .map(|shortcut| shortcut.id())
}

/// Global shortcuts of a fake operating system: combinations held by other
/// applications are refused, and misuse is recorded instead of hidden.
#[derive(Debug, Default)]
struct FakeOs {
    registered: BTreeSet<u32>,
    taken: BTreeSet<u32>,
    calls: usize,
    doubles: Vec<String>,
    strays: Vec<String>,
}

impl FakeOs {
    fn taking(accelerators: &[&str]) -> Self {
        Self {
            taken: accelerators.iter().filter_map(|a| os_id(a)).collect(),
            ..Self::default()
        }
    }

    fn holds(&self, accelerator: &str) -> bool {
        os_id(accelerator).is_some_and(|id| self.registered.contains(&id))
    }
}

impl Registrar for FakeOs {
    fn register(&mut self, accelerator: &str) -> Result<(), String> {
        self.calls += 1;
        let Some(id) = os_id(accelerator) else {
            return Err(format!("{accelerator}: not a key combination"));
        };
        if self.registered.contains(&id) {
            self.doubles.push(accelerator.to_string());
            return Err(format!("{accelerator}: already registered"));
        }
        if self.taken.contains(&id) {
            return Err(format!("{accelerator}: taken by another application"));
        }
        self.registered.insert(id);
        Ok(())
    }

    fn unregister(&mut self, accelerator: &str) {
        self.calls += 1;
        let removed = os_id(accelerator).is_some_and(|id| self.registered.remove(&id));
        if !removed {
            self.strays.push(accelerator.to_string());
        }
    }
}

fn labels(entries: &[Wanted]) -> Vec<&str> {
    entries.iter().map(|entry| entry.label.as_str()).collect()
}

fn lost(conflicts: &[Conflict]) -> Vec<(&str, Reason, Option<&str>)> {
    conflicts
        .iter()
        .map(|c| (c.wanted.label.as_str(), c.reason, c.winner.as_deref()))
        .collect()
}

// --- plan -----------------------------------------------------------------

#[test]
fn every_level_outranks_the_next_one() {
    for pair in SOURCES.windows(2) {
        let (strong, weak) = (pair[0], pair[1]);
        // The weaker entry comes first: priority, not order, decides.
        let desired = [
            entry(weak, "Ctrl+1", "weak"),
            entry(strong, "Ctrl+1", "strong"),
        ];
        let result = plan(&desired);
        assert_eq!(
            labels(&result.register),
            ["strong"],
            "{strong:?} > {weak:?}"
        );
        assert_eq!(
            lost(&result.conflicts),
            [("weak", Reason::Conflict, Some("strong"))],
            "{strong:?} > {weak:?}"
        );
    }
}

#[test]
fn the_manual_reload_beats_every_level_on_its_combination() {
    let soundboard = [
        SoundboardBinding {
            accelerator: "Control+Alt+Shift+R".to_string(),
            action: SoundboardAction::Play {
                item_id: "item-1".to_string(),
            },
            label: "Airhorn".to_string(),
        },
        SoundboardBinding {
            accelerator: "Ctrl+Shift+Alt+R".to_string(),
            action: SoundboardAction::Random {
                category_id: Some("cat-1".to_string()),
            },
            label: "Memes".to_string(),
        },
    ];
    let shortcuts = ShortcutSettings {
        open_board: Some("Ctrl+Shift+Alt+R".to_string()),
        soundboard_stop: Some("Control+Shift+Alt+R".to_string()),
        ..ShortcutSettings::default()
    };
    let media = MediaBindings::from([("Shift+Ctrl+Alt+R".to_string(), "media-1".to_string())]);
    let result = plan(&wanted(&shortcuts, &media, &soundboard));
    assert_eq!(labels(&result.register), [MANUAL_RELOAD_LABEL]);
    let sources: Vec<_> = result.conflicts.iter().map(|c| c.wanted.source).collect();
    assert_eq!(sources, SOURCES[1..]);
    for conflict in &result.conflicts {
        assert_eq!(conflict.reason, Reason::Conflict);
        assert_eq!(conflict.winner.as_deref(), Some(MANUAL_RELOAD_LABEL));
    }
}

#[test]
fn the_first_entry_of_a_level_wins_a_tie() {
    let desired = [
        entry(Source::SoundboardSound, "Ctrl+1", "first"),
        entry(Source::SoundboardSound, "Control+1", "second"),
        entry(Source::SoundboardSound, "CommandOrControl+1", "third"),
    ];
    let result = plan(&desired);
    assert_eq!(labels(&result.register), ["first"]);
    assert_eq!(
        lost(&result.conflicts),
        [
            ("second", Reason::Conflict, Some("first")),
            ("third", Reason::Conflict, Some("first")),
        ]
    );
}

#[test]
fn distinct_combinations_are_all_registered_in_priority_order() {
    let desired = [
        entry(Source::SoundboardSound, "Ctrl+3", "sound"),
        entry(Source::Shortcut, "Ctrl+1", "shortcut"),
        entry(Source::MediaBinding, "Ctrl+Shift+1", "media"),
    ];
    let result = plan(&desired);
    assert_eq!(labels(&result.register), ["shortcut", "media", "sound"]);
    assert!(result.conflicts.is_empty());
}

#[test]
fn an_unparsable_accelerator_is_compared_as_text() {
    assert_eq!(Key::of("not a key"), Key::of("  NOT A KEY "));
    assert_ne!(Key::of("not a key"), Key::of("Ctrl+1"));
    assert_eq!(Key::of("Ctrl+1"), Key::of(" Control+1 "));
    assert_ne!(Key::of("Ctrl+1"), Key::of("Ctrl+2"));
    assert_eq!(
        Key::of("Ctrl+1"),
        Key::Shortcut(os_id("Ctrl+1").expect("valid")),
        "a pressed shortcut is looked up by its plugin id"
    );
    let desired = [
        entry(Source::Shortcut, "not a key", "a"),
        entry(Source::Shortcut, "Not A Key", "b"),
    ];
    assert_eq!(labels(&plan(&desired).register), ["a"]);
}

// --- what is wanted -------------------------------------------------------

#[test]
fn each_settings_field_has_its_level_action_and_label() {
    let expected = [
        ("shortcuts.stop", Source::Shortcut, Action::Stop),
        ("shortcuts.stopLocal", Source::Shortcut, Action::StopLocal),
        ("shortcuts.muteAll", Source::Shortcut, Action::MuteAll),
        ("shortcuts.openBoard", Source::Shortcut, Action::OpenBoard),
        (
            "shortcuts.soundboardStop",
            Source::SoundboardLocal,
            Action::Soundboard(SoundboardAction::Stop),
        ),
        (
            "shortcuts.soundboardPause",
            Source::SoundboardLocal,
            Action::Soundboard(SoundboardAction::PauseToggle),
        ),
        (
            "shortcuts.soundboardReplay",
            Source::SoundboardLocal,
            Action::Soundboard(SoundboardAction::Replay),
        ),
        (
            "shortcuts.soundboardRandom",
            Source::SoundboardLocal,
            Action::Soundboard(SoundboardAction::Random { category_id: None }),
        ),
        (
            "shortcuts.soundboardNext",
            Source::SoundboardLocal,
            Action::Soundboard(SoundboardAction::Next),
        ),
        (
            "shortcuts.soundboardPrevious",
            Source::SoundboardLocal,
            Action::Soundboard(SoundboardAction::Previous),
        ),
        (
            "shortcuts.soundboardSaveReplay",
            Source::SoundboardLocal,
            Action::SaveReplay,
        ),
    ];
    let fields: Vec<_> = ShortcutSettings::default()
        .entries()
        .iter()
        .map(|(field, _)| *field)
        .collect();
    let listed: Vec<_> = expected.iter().map(|(field, _, _)| *field).collect();
    assert_eq!(fields, listed, "every settings field is covered here");
    let mut labels = BTreeSet::new();
    for (field, source, action) in expected {
        let (got_source, got_action, label) =
            setting_target(field).unwrap_or_else(|| panic!("{field} has no target"));
        assert_eq!((got_source, got_action), (source, action), "{field}");
        assert!(!label.trim().is_empty(), "{field} has a label");
        assert!(labels.insert(label), "{field}: label {label} is unique");
    }
    assert!(setting_target("shortcuts.unknown").is_none());
}

#[test]
fn every_set_settings_field_is_wanted_with_its_own_combination() {
    let set = |accelerator: &str| Some(accelerator.to_string());
    let shortcuts = ShortcutSettings {
        stop: set("Ctrl+Alt+1"),
        stop_local: set("Ctrl+Alt+2"),
        mute_all: set("Ctrl+Alt+3"),
        open_board: set("Ctrl+Alt+4"),
        soundboard_stop: set("Ctrl+Alt+5"),
        soundboard_pause: set("Ctrl+Alt+6"),
        soundboard_replay: set("Ctrl+Alt+7"),
        soundboard_random: set("Ctrl+Alt+8"),
        soundboard_next: set("Ctrl+Alt+9"),
        soundboard_previous: set("Ctrl+Alt+0"),
        soundboard_save_replay: set("Ctrl+Shift+0"),
    };
    let got: Vec<_> = wanted(&shortcuts, &MediaBindings::default(), &[])
        .into_iter()
        .filter(|entry| entry.source != Source::ManualReload)
        .map(|entry| {
            let field = entry.field.expect("a settings entry names its field");
            (field, entry.accelerator)
        })
        .collect();
    let expected = [
        ("shortcuts.stop", "Ctrl+Alt+1"),
        ("shortcuts.stopLocal", "Ctrl+Alt+2"),
        ("shortcuts.muteAll", "Ctrl+Alt+3"),
        ("shortcuts.openBoard", "Ctrl+Alt+4"),
        ("shortcuts.soundboardStop", "Ctrl+Alt+5"),
        ("shortcuts.soundboardPause", "Ctrl+Alt+6"),
        ("shortcuts.soundboardReplay", "Ctrl+Alt+7"),
        ("shortcuts.soundboardRandom", "Ctrl+Alt+8"),
        ("shortcuts.soundboardNext", "Ctrl+Alt+9"),
        ("shortcuts.soundboardPrevious", "Ctrl+Alt+0"),
        ("shortcuts.soundboardSaveReplay", "Ctrl+Shift+0"),
    ];
    let expected: Vec<_> = expected
        .iter()
        .map(|(field, accelerator)| (*field, accelerator.to_string()))
        .collect();
    assert_eq!(got, expected);
}

#[test]
fn wanted_lists_every_level_with_its_details() {
    let shortcuts = ShortcutSettings {
        open_board: Some("Ctrl+Shift+B".to_string()),
        soundboard_next: Some("Ctrl+Alt+N".to_string()),
        ..ShortcutSettings::default()
    };
    let media = MediaBindings::from([("Ctrl+M".to_string(), "media-1".to_string())]);
    let soundboard = [
        SoundboardBinding {
            accelerator: "Ctrl+Alt+R".to_string(),
            action: SoundboardAction::Random {
                category_id: Some("cat-1".to_string()),
            },
            label: "Memes".to_string(),
        },
        SoundboardBinding {
            accelerator: "Ctrl+Alt+A".to_string(),
            action: SoundboardAction::Play {
                item_id: "item-1".to_string(),
            },
            label: "Airhorn".to_string(),
        },
    ];
    let all = wanted(&shortcuts, &media, &soundboard);
    let reload = setting_free(MANUAL_RELOAD_ACCELERATOR, Source::ManualReload);
    let expected = vec![
        Wanted {
            label: MANUAL_RELOAD_LABEL.to_string(),
            action: Action::ManualReload,
            ..reload
        },
        Wanted {
            field: Some("shortcuts.openBoard"),
            label: setting_target("shortcuts.openBoard")
                .expect("target")
                .2
                .to_string(),
            action: Action::OpenBoard,
            ..setting_free("Ctrl+Shift+B", Source::Shortcut)
        },
        Wanted {
            field: Some("shortcuts.soundboardNext"),
            label: setting_target("shortcuts.soundboardNext")
                .expect("target")
                .2
                .to_string(),
            action: Action::Soundboard(SoundboardAction::Next),
            ..setting_free("Ctrl+Alt+N", Source::SoundboardLocal)
        },
        Wanted {
            item_id: Some("media-1".to_string()),
            label: MEDIA_BINDING_LABEL.to_string(),
            action: Action::TriggerMedia {
                item_id: "media-1".to_string(),
            },
            ..setting_free("Ctrl+M", Source::MediaBinding)
        },
        Wanted {
            item_id: Some("item-1".to_string()),
            label: "Airhorn".to_string(),
            action: Action::Soundboard(SoundboardAction::Play {
                item_id: "item-1".to_string(),
            }),
            ..setting_free("Ctrl+Alt+A", Source::SoundboardSound)
        },
        Wanted {
            category_id: Some("cat-1".to_string()),
            label: "Memes".to_string(),
            action: Action::Soundboard(SoundboardAction::Random {
                category_id: Some("cat-1".to_string()),
            }),
            ..setting_free("Ctrl+Alt+R", Source::SoundboardCategory)
        },
    ];
    assert_eq!(all, expected);
}

fn setting_free(accelerator: &str, source: Source) -> Wanted {
    Wanted {
        accelerator: accelerator.to_string(),
        source,
        field: None,
        item_id: None,
        category_id: None,
        label: String::new(),
        action: Action::Stop,
    }
}

#[test]
fn guests_get_the_reload_and_the_device_shortcuts_only() {
    let desired: Vec<_> = SOURCES
        .iter()
        .enumerate()
        .map(|(index, source)| entry(*source, &format!("Ctrl+{index}"), &format!("{source:?}")))
        .collect();
    let guest: Vec<_> = for_session(desired.clone(), true)
        .iter()
        .map(|entry| entry.source)
        .collect();
    assert_eq!(guest, [Source::ManualReload, Source::Shortcut]);
    for source in SOURCES {
        assert_eq!(
            source.allowed_for_guests(),
            guest.contains(&source),
            "{source:?}"
        );
    }
    assert_eq!(
        for_session(desired.clone(), false),
        desired,
        "members get all"
    );
}

// --- input check ----------------------------------------------------------

#[test]
fn check_names_the_strongest_user_of_a_combination() {
    let mut all = vec![
        entry(
            Source::ManualReload,
            MANUAL_RELOAD_ACCELERATOR,
            MANUAL_RELOAD_LABEL,
        ),
        entry(Source::SoundboardSound, "Ctrl+1", "Airhorn"),
        entry(Source::Shortcut, "Control+1", "Ouvrir la board"),
    ];
    all[1].item_id = Some("item-1".to_string());
    // Sorted by priority, as `wanted` returns them.
    all.sort_by_key(|entry| entry.source);
    let found = check(&all, "CommandOrControl+1", |_| false).expect("taken");
    assert_eq!(
        (found.source, found.label.as_str()),
        (Source::Shortcut, "Ouvrir la board")
    );
    let found = check(&all, "Ctrl+Alt+Shift+R", |_| false).expect("reserved");
    assert_eq!(found.source, Source::ManualReload);
    assert!(
        check(&all, "Ctrl+2", |_| false).is_none(),
        "free combination"
    );

    // The sound being edited does not conflict with itself.
    let sounds = [all[2].clone()];
    assert_eq!(sounds[0].label, "Airhorn");
    let editing = |entry: &Wanted| entry.item_id.as_deref() == Some("item-1");
    assert!(check(&sounds, "Ctrl+1", editing).is_none());
    assert!(check(&sounds, "Ctrl+1", |_| false).is_some());
}

fn sound(accelerator: &str, item: &str) -> Wanted {
    let mut sound = entry(
        Source::SoundboardSound,
        accelerator,
        &format!("sound {item}"),
    );
    sound.item_id = Some(item.to_string());
    sound
}

fn category(accelerator: &str, id: &str) -> Wanted {
    let mut category = entry(
        Source::SoundboardCategory,
        accelerator,
        &format!("category {id}"),
    );
    category.category_id = Some(id.to_string());
    category
}

#[test]
fn checking_a_soundboard_accelerator_answers_the_contract() {
    let mut media = entry(Source::MediaBinding, "Ctrl+2", MEDIA_BINDING_LABEL);
    media.item_id = Some("item-1".to_string());
    let all = vec![
        entry(Source::Shortcut, "Ctrl+Shift+B", "Ouvrir la board"),
        media,
        sound("Ctrl+1", "item-1"),
        sound("Ctrl+3", "item-2"),
        category("Ctrl+4", "cat-1"),
    ];
    let answer = |accelerator, item, category| {
        serde_json::to_value(super::plan::check_accelerator(
            &all,
            accelerator,
            item,
            category,
        ))
        .expect("json")
    };
    assert_eq!(answer("Ctrl+9", None, None), json!({ "ok": true }));
    assert_eq!(
        answer("Control+Shift+B", Some("item-1"), None),
        json!({ "ok": false, "conflict": { "source": "shortcut", "label": "Ouvrir la board" } })
    );
    // The edited sound keeps its own combination…
    assert_eq!(
        answer("Ctrl+1", Some("item-1"), None),
        json!({ "ok": true })
    );
    // …but not one of another sound, nor the media binding of its item.
    assert_eq!(
        answer("Ctrl+3", Some("item-1"), None),
        json!({ "ok": false, "conflict": { "source": "soundboard_sound", "label": "sound item-2" } })
    );
    assert_eq!(
        answer("Ctrl+2", Some("item-1"), None),
        json!({ "ok": false, "conflict": { "source": "media_binding", "label": MEDIA_BINDING_LABEL } })
    );
    // A new sound (no item yet) conflicts with every sound.
    assert_eq!(answer("Ctrl+1", None, None)["ok"], json!(false));
    // A category keeps its own random shortcut, not another one.
    assert_eq!(answer("Ctrl+4", None, Some("cat-1")), json!({ "ok": true }));
    assert_eq!(answer("Ctrl+4", None, Some("cat-2"))["ok"], json!(false));
    assert_eq!(answer("Ctrl+4", None, None)["ok"], json!(false));
    // Editing a sound does not skip a category, nor the reverse.
    assert_eq!(
        answer("Ctrl+4", Some("item-1"), Some("cat-9"))["ok"],
        json!(false)
    );
    assert_eq!(
        answer("Ctrl+1", Some("item-9"), Some("cat-1"))["ok"],
        json!(false)
    );
}

#[test]
fn a_settings_shortcut_may_not_take_a_soundboard_combination() {
    use super::soundboard_conflict;
    let soundboard = [sound("Ctrl+1", "item-1"), category("Ctrl+2", "cat-1")];
    let previous = ShortcutSettings::default();
    let next = ShortcutSettings {
        soundboard_next: Some("Control+2".to_string()),
        ..ShortcutSettings::default()
    };
    let error = soundboard_conflict(&previous, &next, &soundboard).expect_err("taken");
    assert_eq!(error.field, "shortcuts.soundboardNext");
    assert!(
        error.message.contains("category cat-1"),
        "{}",
        error.message
    );

    let next = ShortcutSettings {
        stop: Some("Ctrl+1".to_string()),
        ..ShortcutSettings::default()
    };
    let error = soundboard_conflict(&previous, &next, &soundboard).expect_err("taken");
    assert_eq!(error.field, "shortcuts.stop");

    // A conflict that already existed does not block another change.
    let other = ShortcutSettings {
        mute_all: Some("Ctrl+5".to_string()),
        ..next.clone()
    };
    assert_eq!(soundboard_conflict(&next, &other, &soundboard), Ok(()));
    assert_eq!(
        soundboard_conflict(&previous, &previous, &soundboard),
        Ok(())
    );
}

#[test]
fn the_settings_check_compares_with_the_sounds_and_categories_only() {
    let bindings = [
        SoundboardBinding {
            accelerator: "Ctrl+1".to_string(),
            action: SoundboardAction::Play {
                item_id: "item-1".to_string(),
            },
            label: "Airhorn".to_string(),
        },
        SoundboardBinding {
            accelerator: "Ctrl+2".to_string(),
            action: SoundboardAction::Random {
                category_id: Some("cat-1".to_string()),
            },
            label: "Memes".to_string(),
        },
    ];
    let sources: Vec<_> = super::soundboard_wanted(&bindings)
        .iter()
        .map(|entry| (entry.source, entry.label.clone()))
        .collect();
    assert_eq!(
        sources,
        [
            (Source::SoundboardSound, "Airhorn".to_string()),
            (Source::SoundboardCategory, "Memes".to_string()),
        ],
        "no manual reload: settings_set validates it on its own"
    );
}

#[test]
fn changed_fields_lists_the_edited_settings_only() {
    let previous = ShortcutSettings {
        stop: Some("Ctrl+1".to_string()),
        soundboard_pause: Some("Ctrl+2".to_string()),
        ..ShortcutSettings::default()
    };
    let next = ShortcutSettings {
        stop: Some("Ctrl+1".to_string()),
        soundboard_pause: None,
        soundboard_replay: Some("Ctrl+3".to_string()),
        ..ShortcutSettings::default()
    };
    assert_eq!(
        super::changed_fields(&previous, &next),
        ["shortcuts.soundboardPause", "shortcuts.soundboardReplay"]
    );
    assert!(super::changed_fields(&next, &next).is_empty());
}

#[test]
fn a_settings_failure_names_its_field_and_cause() {
    let mut pause = entry(Source::SoundboardLocal, "Ctrl+1", "pause");
    pause.field = Some("shortcuts.soundboardPause");
    let refused = super::settings_error(&Conflict {
        wanted: pause.clone(),
        reason: Reason::OsRefused,
        winner: None,
    });
    assert_eq!(refused.field, "shortcuts.soundboardPause");
    assert_eq!(
        refused.message,
        "le système a refusé d'enregistrer ce raccourci"
    );
    let taken = super::settings_error(&Conflict {
        wanted: pause,
        reason: Reason::Conflict,
        winner: Some("Ouvrir la board".to_string()),
    });
    assert_eq!(taken.field, "shortcuts.soundboardPause");
    assert_eq!(
        taken.message,
        "raccourci déjà utilisé par « Ouvrir la board »"
    );
}

#[test]
fn a_new_media_binding_may_not_take_a_combination_in_use() {
    let others = [
        entry(
            Source::ManualReload,
            MANUAL_RELOAD_ACCELERATOR,
            MANUAL_RELOAD_LABEL,
        ),
        entry(Source::SoundboardLocal, "Ctrl+1", "pause"),
        sound("Ctrl+2", "item-1"),
    ];
    let previous = MediaBindings::from([("Ctrl+2".to_string(), "media-old".to_string())]);
    let next = MediaBindings::from([
        // Kept from before: a sound created since does not block it.
        ("Control+2".to_string(), "media-old".to_string()),
        ("Control+1".to_string(), "media-a".to_string()),
        ("Ctrl+Shift+Alt+R".to_string(), "media-b".to_string()),
        ("Ctrl+3".to_string(), "media-c".to_string()),
    ]);
    assert_eq!(
        super::taken_bindings(&others, &previous, &next),
        ["Control+1", "Ctrl+Shift+Alt+R"]
    );
    assert!(super::taken_bindings(&others, &next, &next).is_empty());
}

#[test]
fn conflict_payload_matches_the_contract() {
    let mut sound = entry(Source::SoundboardSound, "Ctrl+1", "Airhorn");
    sound.item_id = Some("item-1".to_string());
    let conflict = Conflict {
        wanted: sound,
        reason: Reason::Conflict,
        winner: Some("Ouvrir la board".to_string()),
    };
    assert_eq!(
        serde_json::to_value(conflict.view()).expect("json"),
        json!({
            "accelerator": "Ctrl+1",
            "source": "soundboard_sound",
            "itemId": "item-1",
            "reason": "conflict",
            "winner": "Ouvrir la board",
        })
    );
    let mut category = entry(Source::SoundboardCategory, "Ctrl+2", "Memes");
    category.category_id = Some("cat-1".to_string());
    let refused = Conflict {
        wanted: category,
        reason: Reason::OsRefused,
        winner: None,
    };
    assert_eq!(
        serde_json::to_value(refused.view()).expect("json"),
        json!({
            "accelerator": "Ctrl+2",
            "source": "soundboard_category",
            "categoryId": "cat-1",
            "reason": "os_refused",
        })
    );
    let names: Vec<_> = SOURCES
        .iter()
        .map(|source| serde_json::to_value(source).expect("json"))
        .collect();
    assert_eq!(
        names,
        [
            json!("manual_reload"),
            json!("shortcut"),
            json!("soundboard_local"),
            json!("media_binding"),
            json!("soundboard_sound"),
            json!("soundboard_category"),
        ]
    );
}

// --- registry -------------------------------------------------------------

#[test]
fn apply_registers_the_winners_and_reports_the_losers() {
    let mut os = FakeOs::default();
    let mut registry = Registry::default();
    registry.apply(
        &mut os,
        vec![
            entry(Source::SoundboardSound, "Ctrl+1", "sound"),
            entry(Source::Shortcut, "Control+1", "shortcut"),
            entry(Source::MediaBinding, "Ctrl+2", "media"),
        ],
    );
    assert_eq!(labels(registry.active()), ["shortcut", "media"]);
    assert_eq!(
        lost(registry.conflicts()),
        [("sound", Reason::Conflict, Some("shortcut"))]
    );
    assert!(os.holds("Ctrl+1") && os.holds("Ctrl+2"));
    assert_eq!(os.registered.len(), 2);
    assert_eq!(
        registry.action_for(&Key::of("Ctrl+1")),
        Some(Action::TriggerMedia {
            item_id: "shortcut".to_string()
        })
    );
    assert_eq!(registry.action_for(&Key::of("Ctrl+3")), None);
}

#[test]
fn an_os_refusal_is_reported_and_the_rest_still_registered() {
    let mut os = FakeOs::taking(&["Ctrl+1"]);
    let mut registry = Registry::default();
    registry.apply(
        &mut os,
        vec![
            entry(Source::Shortcut, "Ctrl+1", "taken"),
            entry(Source::SoundboardSound, "Ctrl+2", "free"),
            entry(Source::SoundboardSound, "not a key", "invalid"),
        ],
    );
    assert_eq!(labels(registry.active()), ["free"]);
    assert_eq!(
        lost(registry.conflicts()),
        [
            ("taken", Reason::OsRefused, None),
            ("invalid", Reason::OsRefused, None)
        ]
    );
    assert!(!os.holds("Ctrl+1"));
    assert_eq!(registry.action_for(&Key::of("Ctrl+1")), None);
}

#[test]
fn reapplying_the_same_entries_touches_nothing() {
    let desired = vec![
        entry(Source::Shortcut, "Ctrl+1", "a"),
        entry(Source::MediaBinding, "Ctrl+2", "b"),
    ];
    let mut os = FakeOs::default();
    let mut registry = Registry::default();
    registry.apply(&mut os, desired.clone());
    let calls = os.calls;
    registry.apply(&mut os, desired);
    assert_eq!(os.calls, calls, "no call to the OS for an unchanged plan");
    assert!(os.doubles.is_empty() && os.strays.is_empty());
}

#[test]
fn a_combination_moved_to_another_action_stays_registered() {
    let mut os = FakeOs::default();
    let mut registry = Registry::default();
    let mut stop = entry(Source::Shortcut, "Ctrl+1", "stop");
    stop.action = Action::Stop;
    registry.apply(&mut os, vec![stop]);
    let calls = os.calls;
    let mut board = entry(Source::Shortcut, "Control+1", "board");
    board.action = Action::OpenBoard;
    registry.apply(&mut os, vec![board]);
    assert_eq!(os.calls, calls, "same combination, no new registration");
    assert_eq!(
        registry.action_for(&Key::of("Ctrl+1")),
        Some(Action::OpenBoard)
    );
}

#[test]
fn a_lost_combination_comes_back_when_its_winner_leaves() {
    let mut os = FakeOs::default();
    let mut registry = Registry::default();
    let sound = entry(Source::SoundboardSound, "Ctrl+1", "sound");
    registry.apply(
        &mut os,
        vec![entry(Source::Shortcut, "Ctrl+1", "shortcut"), sound.clone()],
    );
    assert_eq!(registry.conflicts().len(), 1);
    registry.apply(&mut os, vec![sound]);
    assert_eq!(labels(registry.active()), ["sound"]);
    assert!(registry.conflicts().is_empty());
    assert!(os.holds("Ctrl+1"));
    assert_eq!(
        registry.action_for(&Key::of("Ctrl+1")),
        Some(Action::TriggerMedia {
            item_id: "sound".to_string()
        })
    );
}

#[test]
fn removed_entries_are_unregistered() {
    let mut os = FakeOs::default();
    let mut registry = Registry::default();
    registry.apply(
        &mut os,
        vec![
            entry(Source::Shortcut, "Ctrl+1", "a"),
            entry(Source::Shortcut, "Ctrl+2", "b"),
        ],
    );
    registry.apply(&mut os, vec![entry(Source::Shortcut, "Ctrl+2", "b")]);
    assert!(!os.holds("Ctrl+1") && os.holds("Ctrl+2"));
    // Nothing wanted any more: everything is unregistered.
    registry.apply(&mut os, Vec::new());
    assert!(os.registered.is_empty());
    assert!(registry.active().is_empty() && registry.conflicts().is_empty());
    assert!(registry.desired().is_empty());
    assert!(os.doubles.is_empty() && os.strays.is_empty());
}

#[test]
fn a_failed_strict_apply_restores_the_previous_state() {
    let mut os = FakeOs::taking(&["Ctrl+9"]);
    let mut registry = Registry::default();
    let mut stop = entry(Source::Shortcut, "Ctrl+1", "stop");
    stop.field = Some("shortcuts.stop");
    let before = vec![
        stop.clone(),
        entry(Source::MediaBinding, "Ctrl+2", "media"),
        entry(Source::SoundboardSound, "Ctrl+2", "sound"),
        entry(Source::SoundboardSound, "Ctrl+9", "refused"),
    ];
    registry.apply(&mut os, before.clone());
    let snapshot = (
        os.registered.clone(),
        registry.active().to_vec(),
        registry.conflicts().to_vec(),
    );

    // The stop moves to a combination another application holds, and the
    // media to a free one.
    let mut moved = stop;
    moved.accelerator = "Ctrl+9".to_string();
    let after = vec![moved, entry(Source::MediaBinding, "Ctrl+3", "media")];
    let failures = registry
        .apply_strict(&mut os, after, |entry| {
            entry.field == Some("shortcuts.stop")
        })
        .expect_err("the OS refuses the new stop");
    assert_eq!(lost(&failures), [("stop", Reason::OsRefused, None)]);
    assert_eq!(
        (
            os.registered.clone(),
            registry.active().to_vec(),
            registry.conflicts().to_vec(),
        ),
        snapshot,
        "registrations, owners and conflicts are back"
    );
    assert_eq!(registry.desired(), before);
    assert!(os.doubles.is_empty() && os.strays.is_empty());
}

#[test]
fn a_strict_apply_keeps_what_does_not_need_to_succeed() {
    let mut os = FakeOs::taking(&["Ctrl+9"]);
    let mut registry = Registry::default();
    let mut stop = entry(Source::Shortcut, "Ctrl+1", "stop");
    stop.field = Some("shortcuts.stop");
    let desired = vec![stop, entry(Source::SoundboardSound, "Ctrl+9", "refused")];
    registry
        .apply_strict(&mut os, desired.clone(), |entry| entry.field.is_some())
        .expect("only the stop has to succeed");
    assert_eq!(registry.desired(), desired);
    assert_eq!(labels(registry.active()), ["stop"]);
    assert_eq!(
        lost(registry.conflicts()),
        [("refused", Reason::OsRefused, None)]
    );
}

#[test]
fn media_bindings_lists_the_registered_bindings_only() {
    let mut os = FakeOs::taking(&["Ctrl+3"]);
    let mut registry = Registry::default();
    let binding = |accelerator: &str, item: &str| {
        let mut media = entry(Source::MediaBinding, accelerator, MEDIA_BINDING_LABEL);
        media.item_id = Some(item.to_string());
        media
    };
    registry.apply(
        &mut os,
        vec![
            entry(Source::Shortcut, "Ctrl+1", "shortcut"),
            binding("Ctrl+1", "lost"),
            binding("Ctrl+2", "kept"),
            binding("Ctrl+3", "refused"),
        ],
    );
    assert_eq!(
        registry.media_bindings(),
        MediaBindings::from([("Ctrl+2".to_string(), "kept".to_string())])
    );
}

#[test]
fn a_media_bindings_result_is_ok_only_without_failures() {
    use super::MediaBindingsApplyResult;
    assert!(MediaBindingsApplyResult::success(MediaBindings::default(), Vec::new()).ok);
    assert!(
        !MediaBindingsApplyResult::success(MediaBindings::default(), vec!["Ctrl+1".to_string()]).ok
    );
}

// --- transactions of the commands -------------------------------------------

fn some(accelerator: &str) -> Option<String> {
    Some(accelerator.to_string())
}

fn bindings(pairs: &[(&str, &str)]) -> MediaBindings {
    pairs
        .iter()
        .map(|(accelerator, item)| (accelerator.to_string(), item.to_string()))
        .collect()
}

fn airhorn(accelerator: &str) -> SoundboardBinding {
    SoundboardBinding {
        accelerator: accelerator.to_string(),
        action: SoundboardAction::Play {
            item_id: "item-1".to_string(),
        },
        label: "Airhorn".to_string(),
    }
}

fn session<'a>(
    shortcuts: &'a ShortcutSettings,
    media_bindings: &'a MediaBindings,
    soundboard: &'a [SoundboardBinding],
    guest_mode: bool,
) -> Session<'a> {
    Session {
        shortcuts,
        media_bindings,
        soundboard,
        guest_mode,
    }
}

/// A registry that already applied `session`.
fn applied(os: &mut FakeOs, session: Session<'_>) -> Registry {
    let mut registry = Registry::default();
    registry.apply(os, session.desired());
    registry
}

#[test]
fn unchanged_settings_touch_nothing() {
    let shortcuts = ShortcutSettings {
        stop: some("Ctrl+1"),
        ..ShortcutSettings::default()
    };
    let none = MediaBindings::new();
    let mut os = FakeOs::default();
    let mut registry = Registry::default();
    replace_settings(
        &mut registry,
        &mut os,
        session(&shortcuts, &none, &[], false),
        &shortcuts.clone(),
    )
    .expect("nothing to replace");
    assert_eq!(os.calls, 0);
    assert!(registry.desired().is_empty());
}

#[test]
fn a_changed_settings_shortcut_replaces_the_old_one_and_keeps_the_rest() {
    let before = ShortcutSettings {
        stop: some("Ctrl+1"),
        open_board: some("Ctrl+2"),
        ..ShortcutSettings::default()
    };
    let after = ShortcutSettings {
        stop: some("Ctrl+3"),
        ..before.clone()
    };
    let media = bindings(&[("Ctrl+M", "media-1")]);
    let soundboard = [airhorn("Ctrl+Alt+A")];
    let mut os = FakeOs::default();
    let current = session(&before, &media, &soundboard, false);
    let mut registry = applied(&mut os, current);
    replace_settings(&mut registry, &mut os, current, &after).expect("the new stop is free");
    for held in [
        MANUAL_RELOAD_ACCELERATOR,
        "Ctrl+3",
        "Ctrl+2",
        "Ctrl+M",
        "Ctrl+Alt+A",
    ] {
        assert!(os.holds(held), "{held} is registered");
    }
    assert!(!os.holds("Ctrl+1"), "the old stop is released");
    assert_eq!(
        registry.desired(),
        session(&after, &media, &soundboard, false).desired()
    );
    assert!(os.doubles.is_empty() && os.strays.is_empty());
}

#[test]
fn a_refused_settings_shortcut_names_its_field_and_restores_the_previous_ones() {
    let before = ShortcutSettings {
        stop: some("Ctrl+1"),
        ..ShortcutSettings::default()
    };
    let after = ShortcutSettings {
        stop: some("Ctrl+9"),
        mute_all: some("Ctrl+2"),
        ..ShortcutSettings::default()
    };
    let none = MediaBindings::new();
    let mut os = FakeOs::taking(&["Ctrl+9"]);
    let current = session(&before, &none, &[], false);
    let mut registry = applied(&mut os, current);
    let error = replace_settings(&mut registry, &mut os, current, &after)
        .expect_err("another application holds the new stop");
    assert_eq!(error.field, "shortcuts.stop");
    assert_eq!(
        error.message,
        "le système a refusé d'enregistrer ce raccourci"
    );
    assert_eq!(registry.desired(), current.desired());
    assert!(os.holds("Ctrl+1") && !os.holds("Ctrl+2"));
}

#[test]
fn a_settings_change_is_not_failed_by_an_unchanged_lost_shortcut() {
    let before = ShortcutSettings {
        stop: some("Ctrl+9"),
        ..ShortcutSettings::default()
    };
    let after = ShortcutSettings {
        open_board: some("Ctrl+2"),
        ..before.clone()
    };
    let none = MediaBindings::new();
    let mut os = FakeOs::taking(&["Ctrl+9"]);
    let current = session(&before, &none, &[], false);
    let mut registry = applied(&mut os, current);
    replace_settings(&mut registry, &mut os, current, &after)
        .expect("only the board shortcut changed");
    assert!(os.holds("Ctrl+2"));
    let refused: Vec<_> = registry
        .conflicts()
        .iter()
        .map(|conflict| (conflict.wanted.field, conflict.reason))
        .collect();
    assert_eq!(refused, [(Some("shortcuts.stop"), Reason::OsRefused)]);
}

#[test]
fn a_guest_saves_soundboard_shortcuts_without_registering_them() {
    let before = ShortcutSettings::default();
    let after = ShortcutSettings {
        stop: some("Ctrl+1"),
        soundboard_next: some("Ctrl+9"),
        ..ShortcutSettings::default()
    };
    let none = MediaBindings::new();
    // Refused by the OS too: a guest does not register it, so no failure.
    let mut os = FakeOs::taking(&["Ctrl+9"]);
    let mut registry = Registry::default();
    replace_settings(
        &mut registry,
        &mut os,
        session(&before, &none, &[], true),
        &after,
    )
    .expect("a guest does not register soundboard shortcuts");
    assert!(os.holds("Ctrl+1"));
    assert!(registry
        .desired()
        .iter()
        .all(|entry| entry.source != Source::SoundboardLocal));
}

#[test]
fn a_guest_registers_no_media_binding_and_drops_them() {
    let shortcuts = ShortcutSettings {
        stop: some("Ctrl+1"),
        ..ShortcutSettings::default()
    };
    let saved = bindings(&[("Ctrl+M", "media-1")]);
    // The second one takes the stop: dropped like the rest, not refused.
    let next = bindings(&[("Ctrl+N", "media-2"), ("Control+1", "media-3")]);
    let mut os = FakeOs::default();
    let mut registry = Registry::default();
    let result = replace_media_bindings(
        &mut registry,
        &mut os,
        session(&shortcuts, &saved, &[], true),
        &next,
    );
    assert!(result.ok);
    assert!(result.applied_bindings.is_empty());
    assert!(result.failed_accelerators.is_empty());
    assert!(os.holds(MANUAL_RELOAD_ACCELERATOR) && os.holds("Ctrl+1"));
    assert!(!os.holds("Ctrl+M") && !os.holds("Ctrl+N"));
    assert!(registry
        .desired()
        .iter()
        .all(|entry| entry.source != Source::MediaBinding));
}

#[test]
fn a_new_media_binding_on_a_used_combination_is_refused_and_nothing_changes() {
    let shortcuts = ShortcutSettings {
        open_board: some("Ctrl+B"),
        ..ShortcutSettings::default()
    };
    let saved = bindings(&[("Ctrl+M", "media-1")]);
    let soundboard = [airhorn("Ctrl+Alt+A")];
    // The kept binding is not checked again; the two new ones take the board
    // shortcut (through an alias) and a soundboard sound.
    let next = bindings(&[
        ("Ctrl+M", "media-1"),
        ("Control+B", "media-2"),
        ("Ctrl+Alt+A", "media-3"),
    ]);
    let mut os = FakeOs::default();
    let current = session(&shortcuts, &saved, &soundboard, false);
    let mut registry = applied(&mut os, current);
    let calls = os.calls;
    let result = replace_media_bindings(&mut registry, &mut os, current, &next);
    assert!(!result.ok);
    assert_eq!(result.failed_accelerators, ["Control+B", "Ctrl+Alt+A"]);
    assert_eq!(result.applied_bindings, saved);
    assert_eq!(os.calls, calls, "nothing registered or released");
    assert_eq!(registry.desired(), current.desired());
}

#[test]
fn a_media_binding_refused_by_the_system_restores_the_previous_ones() {
    let shortcuts = ShortcutSettings::default();
    let saved = bindings(&[("Ctrl+M", "media-1")]);
    let next = bindings(&[("Ctrl+N", "media-2"), ("Ctrl+9", "media-3")]);
    let mut os = FakeOs::taking(&["Ctrl+9"]);
    let current = session(&shortcuts, &saved, &[], false);
    let mut registry = applied(&mut os, current);
    let result = replace_media_bindings(&mut registry, &mut os, current, &next);
    assert!(!result.ok);
    assert_eq!(result.failed_accelerators, ["Ctrl+9"]);
    assert_eq!(result.applied_bindings, saved);
    assert!(os.holds("Ctrl+M") && !os.holds("Ctrl+N"));
    assert_eq!(registry.desired(), current.desired());
}

#[test]
fn new_media_bindings_are_registered_and_returned() {
    let shortcuts = ShortcutSettings {
        stop: some("Ctrl+1"),
        ..ShortcutSettings::default()
    };
    let saved = bindings(&[("Ctrl+M", "media-1")]);
    let next = bindings(&[("Ctrl+N", "media-2")]);
    let soundboard = [airhorn("Ctrl+Alt+A")];
    let mut os = FakeOs::default();
    let current = session(&shortcuts, &saved, &soundboard, false);
    let mut registry = applied(&mut os, current);
    let result = replace_media_bindings(&mut registry, &mut os, current, &next);
    assert!(result.ok);
    assert!(result.failed_accelerators.is_empty());
    assert_eq!(result.applied_bindings, next);
    for held in ["Ctrl+1", "Ctrl+N", "Ctrl+Alt+A"] {
        assert!(os.holds(held), "{held} is registered");
    }
    assert!(!os.holds("Ctrl+M"), "the old binding is released");
}

#[test]
fn the_lost_shortcuts_are_reported_only_when_they_change() {
    let mut os = FakeOs::taking(&["Ctrl+9"]);
    let mut registry = Registry::default();
    let desired = vec![
        entry(Source::Shortcut, "Ctrl+1", "kept"),
        entry(Source::SoundboardSound, "Ctrl+9", "refused"),
    ];
    let (registered, first) = apply_and_report(&mut registry, &mut os, |registry, os| {
        registry.apply(os, desired.clone());
        registry.active().len()
    });
    assert_eq!(registered, 1, "the apply's own result comes back");
    let first = first.expect("a shortcut was just lost");
    let reported: Vec<_> = first
        .iter()
        .map(|view| (view.accelerator.as_str(), view.reason))
        .collect();
    assert_eq!(reported, [("Ctrl+9", Reason::OsRefused)]);

    let ((), again) = apply_and_report(&mut registry, &mut os, |registry, os| {
        registry.apply(os, desired.clone());
    });
    assert_eq!(again, None, "same losers: nothing to tell the board");

    let ((), cleared) = apply_and_report(&mut registry, &mut os, |registry, os| {
        registry.apply(os, Vec::new());
    });
    assert_eq!(
        cleared,
        Some(Vec::new()),
        "the board learns the list is empty"
    );
}

#[test]
fn a_pressed_shortcut_runs_only_when_its_action_is_allowed() {
    let media = Action::TriggerMedia {
        item_id: "media-1".to_string(),
    };
    // (overlay enabled, guest mode) -> (manual reload runs, board media runs)
    let cases = [
        ((true, false), (true, true)),
        ((true, true), (true, false)),
        ((false, false), (false, false)),
        ((false, true), (false, false)),
    ];
    for ((enabled, guest), (reload, board_media)) in cases {
        let context = format!("enabled {enabled}, guest {guest}");
        assert_eq!(
            Action::ManualReload.runs(enabled, guest),
            reload,
            "{context}"
        );
        assert_eq!(media.runs(enabled, guest), board_media, "{context}");
        for always in [
            Action::Stop,
            Action::StopLocal,
            Action::MuteAll,
            Action::OpenBoard,
            Action::Soundboard(SoundboardAction::Next),
            Action::SaveReplay,
        ] {
            assert!(always.runs(enabled, guest), "{always:?}, {context}");
        }
    }
}

#[test]
fn an_accelerator_that_does_not_parse_is_an_error_not_a_free_combination() {
    let all = [entry(Source::Shortcut, "Ctrl+1", "stop")];
    for invalid in ["not a key", "", "Ctrl+"] {
        assert!(
            checked_accelerator(&all, invalid, None, None).is_err(),
            "{invalid:?}"
        );
    }
    let taken = checked_accelerator(&all, "Control+1", None, None).expect("it parses");
    assert!(!taken.ok);
    let free = checked_accelerator(&all, "Ctrl+2", None, None).expect("it parses");
    assert!(free.ok);
}

// --- keys pressed alone -----------------------------------------------------

/// Every key name the capture of the board can produce (accelerators.js).
fn captured_key_names() -> Vec<String> {
    let mut names: Vec<String> = [
        "Backspace",
        "Tab",
        "Enter",
        "Pause",
        "CapsLock",
        "Escape",
        "Space",
        "PageUp",
        "PageDown",
        "End",
        "Home",
        "ArrowLeft",
        "ArrowUp",
        "ArrowRight",
        "ArrowDown",
        "PrintScreen",
        "Insert",
        "Delete",
        "NumpadMultiply",
        "NumpadAdd",
        "NumpadSubtract",
        "NumpadDecimal",
        "NumpadDivide",
        "NumLock",
        "ScrollLock",
        "AudioVolumeMute",
        "AudioVolumeDown",
        "AudioVolumeUp",
        "MediaTrackNext",
        "MediaTrackPrevious",
        "MediaStop",
        "MediaPlayPause",
        "Semicolon",
        "Equal",
        "Comma",
        "Minus",
        "Period",
        "Slash",
        "Backquote",
        "BracketLeft",
        "Backslash",
        "BracketRight",
        "Quote",
    ]
    .iter()
    .map(|name| name.to_string())
    .collect();
    names.extend(('A'..='Z').map(String::from));
    names.extend(('0'..='9').map(String::from));
    names.extend((0..=9).map(|digit| format!("num{digit}")));
    names.extend((1..=24).map(|number| format!("F{number}")));
    names
}

#[test]
fn every_key_the_capture_names_is_a_valid_accelerator_alone() {
    for name in captured_key_names() {
        assert!(os_id(&name).is_some(), "{name} alone does not parse");
        let with_modifier = format!("CommandOrControl+{name}");
        assert!(os_id(&with_modifier).is_some(), "{with_modifier}");
        assert_ne!(
            Key::of(&name),
            Key::of(&with_modifier),
            "{name} alone is not the combination with Ctrl"
        );
        let all = [entry(Source::Shortcut, "Ctrl+1", "stop")];
        let checked = checked_accelerator(&all, &name, None, None)
            .unwrap_or_else(|_| panic!("{name} alone is refused"));
        assert!(checked.ok, "{name} alone is free");
    }
}

#[test]
fn a_key_alone_is_the_same_key_under_its_aliases() {
    for (left, right) in [
        ("F13", "f13"),
        ("A", "KeyA"),
        ("a", " KeyA "),
        ("1", "Digit1"),
    ] {
        assert_eq!(Key::of(left), Key::of(right), "{left} / {right}");
        assert!(accelerators_match(left, right), "{left} / {right}");
    }
    assert_ne!(Key::of("F13"), Key::of("F14"));
    assert_ne!(Key::of("A"), Key::of("Alt+A"));
}

#[test]
fn a_key_alone_that_does_not_parse_is_still_an_error() {
    let all = [entry(Source::Shortcut, "Ctrl+1", "stop")];
    // A modifier on its own is not a key, and neither is an unknown name.
    for invalid in ["Ctrl", "Shift", "Alt", "Dead", "F25", "ab"] {
        assert!(
            checked_accelerator(&all, invalid, None, None).is_err(),
            "{invalid:?}"
        );
    }
}

#[test]
fn a_key_alone_is_refused_when_taken_and_registered_once_otherwise() {
    let all = [entry(Source::SoundboardSound, "F13", "boom")];
    assert!(
        !checked_accelerator(&all, "f13", None, None)
            .expect("parses")
            .ok
    );
    assert!(
        checked_accelerator(&all, "Ctrl+F13", None, None)
            .expect("parses")
            .ok
    );

    let mut os = FakeOs::taking(&["Pause"]);
    let mut registry = Registry::default();
    registry.apply(
        &mut os,
        vec![
            entry(Source::SoundboardSound, "F13", "boom"),
            entry(Source::SoundboardCategory, "f13", "cat"),
            entry(Source::MediaBinding, "Pause", "media"),
            entry(Source::Shortcut, "A", "letter"),
            entry(Source::SoundboardSound, "Ctrl+A", "chord"),
        ],
    );
    assert!(os.doubles.is_empty(), "registered twice: {:?}", os.doubles);
    assert!(os.holds("F13") && os.holds("A") && os.holds("Ctrl+A"));
    assert!(!os.holds("Pause"), "the OS refused it");
    let mut reported = lost(registry.conflicts());
    reported.sort_by_key(|(label, _, _)| *label);
    assert_eq!(
        reported,
        vec![
            ("cat", Reason::Conflict, Some("boom")),
            ("media", Reason::OsRefused, None),
        ]
    );
}

// --- properties -------------------------------------------------------------

const POOL: [&str; 14] = [
    "F13",
    "f13",
    "A",
    "KeyA",
    "Pause",
    "Ctrl+Pause",
    "Ctrl+1",
    "Control+1",
    "CommandOrControl+1",
    "Ctrl+2",
    "Alt+F4",
    "Shift+F5",
    "Ctrl+Shift+A",
    "not a key",
];

fn source() -> impl Strategy<Value = Source> {
    prop::sample::select(SOURCES.to_vec())
}

fn wanted_list() -> impl Strategy<Value = Vec<Wanted>> {
    prop::collection::vec((source(), 0..POOL.len(), 0..3u8), 0..10).prop_map(|entries| {
        entries
            .into_iter()
            .map(|(source, accelerator, tag)| {
                entry(source, POOL[accelerator], &format!("{source:?}-{tag}"))
            })
            .collect()
    })
}

fn taken() -> impl Strategy<Value = FakeOs> {
    prop::collection::vec(prop::bool::ANY, POOL.len()).prop_map(|flags| {
        let held: Vec<&str> = POOL
            .iter()
            .zip(flags)
            .filter_map(|(accelerator, held)| held.then_some(*accelerator))
            .collect();
        FakeOs::taking(&held)
    })
}

/// `left` and `right` hold the same entries, as many times each.
fn same_multiset(left: &[Wanted], right: &[Wanted]) -> bool {
    let mut pool: Vec<&Wanted> = right.iter().collect();
    for entry in left {
        match pool.iter().position(|candidate| *candidate == entry) {
            Some(index) => {
                pool.swap_remove(index);
            }
            None => return false,
        }
    }
    pool.is_empty()
}

fn check_invariants(os: &FakeOs, registry: &Registry, desired: &[Wanted]) {
    assert!(os.doubles.is_empty(), "registered twice: {:?}", os.doubles);
    assert!(
        os.strays.is_empty(),
        "unregistered unknown: {:?}",
        os.strays
    );

    let active_ids: Vec<u32> = registry
        .active()
        .iter()
        .map(|entry| os_id(&entry.accelerator).expect("only valid ones register"))
        .collect();
    let unique: BTreeSet<u32> = active_ids.iter().copied().collect();
    assert_eq!(unique.len(), active_ids.len(), "one owner per combination");
    assert_eq!(unique, os.registered, "the OS holds exactly the owners");

    let mut accounted: Vec<Wanted> = registry.active().to_vec();
    accounted.extend(registry.conflicts().iter().map(|c| c.wanted.clone()));
    assert!(
        same_multiset(&accounted, desired),
        "every wanted entry is registered or reported, once"
    );

    for owner in registry.active() {
        let stronger = desired.iter().any(|d| {
            Key::of(&d.accelerator) == Key::of(&owner.accelerator) && d.source < owner.source
        });
        assert!(
            !stronger,
            "{} owns a combination of a stronger entry",
            owner.label
        );
    }
    for conflict in registry.conflicts() {
        let key = Key::of(&conflict.wanted.accelerator);
        match conflict.reason {
            Reason::Conflict => {
                let winner = conflict
                    .winner
                    .as_deref()
                    .expect("a conflict names its winner");
                assert!(
                    desired.iter().any(|d| d.label == winner
                        && Key::of(&d.accelerator) == key
                        && d.source <= conflict.wanted.source),
                    "{winner} is a stronger user of {}",
                    conflict.wanted.accelerator
                );
            }
            Reason::OsRefused => {
                assert!(conflict.winner.is_none());
                let refused =
                    os_id(&conflict.wanted.accelerator).is_none_or(|id| os.taken.contains(&id));
                assert!(refused, "{} was not refused", conflict.wanted.accelerator);
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn every_wanted_shortcut_is_registered_once_or_reported(
        mut os in taken(),
        steps in prop::collection::vec(wanted_list(), 1..6),
    ) {
        let mut registry = Registry::default();
        for desired in steps {
            registry.apply(&mut os, desired.clone());
            check_invariants(&os, &registry, &desired);
        }
        registry.apply(&mut os, Vec::new());
        prop_assert!(os.registered.is_empty());
        prop_assert!(os.strays.is_empty());
    }

    #[test]
    fn a_strict_apply_succeeds_or_changes_nothing(
        mut os in taken(),
        first in wanted_list(),
        second in wanted_list(),
        must in source(),
    ) {
        let mut registry = Registry::default();
        registry.apply(&mut os, first.clone());
        let snapshot = (
            os.registered.clone(),
            registry.active().to_vec(),
            registry.conflicts().to_vec(),
        );
        match registry.apply_strict(&mut os, second.clone(), |entry| entry.source == must) {
            Ok(()) => {
                check_invariants(&os, &registry, &second);
                prop_assert!(registry.conflicts().iter().all(|c| c.wanted.source != must));
            }
            Err(failures) => {
                prop_assert!(!failures.is_empty());
                prop_assert!(failures.iter().all(|c| c.wanted.source == must));
                prop_assert_eq!(registry.desired(), &first[..]);
                prop_assert_eq!(
                    (os.registered.clone(), registry.active().to_vec(), registry.conflicts().to_vec()),
                    snapshot
                );
                check_invariants(&os, &registry, &first);
            }
        }
    }
}
