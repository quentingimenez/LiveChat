//! The registry change on the user's microphone. Protects what a mistake
//! here would break: removal must give back the endpoint exactly as it was
//! (a manufacturer's effect, "audio enhancements" off), installing twice
//! must change nothing, the manufacturer's effects must keep running before
//! ours, changes made by someone else after the installation must survive
//! the removal, and a leftover CLSID of ours must never stay in the list
//! once its COM class is gone. The post-mix effect, for a microphone whose
//! driver reports no processing modes, follows the same rules, and a
//! manufacturer's one is never replaced.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_mic_ring::install::APO_CLSID;
use lc_mic_setup::plan::{
    carries, effective_mfx, gfx_free, install, install_in, remove_leftover, slot_for, slot_of,
    uninstall, Backup, Endpoint, Slot, Value, MODE_DEFAULT, REG_DWORD, REG_MULTI_SZ, REG_SZ,
};
use proptest::prelude::*;

const VENDOR: &str = "{5989FCE8-9CD0-467D-8A6A-5419E31529D4}";
const OTHER: &str = "{11111111-2222-3333-4444-555555555555}";
const MODE_RAW: &str = "{9E90EA20-B493-4FD1-A1A8-7E1361A956CF}";
const MODE_COMMS: &str = "{98951333-B9CD-48B1-A0A3-FF40682D73F7}";

fn list(items: &[&str]) -> Value {
    Value::multi_sz(&items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
}

fn items(value: &Option<Value>) -> Vec<String> {
    value.as_ref().and_then(Value::as_list).unwrap()
}

fn round_trip(endpoint: &Endpoint) -> (Endpoint, Backup, Endpoint) {
    let (target, backup) = install(endpoint, APO_CLSID, None);
    let back = uninstall(&target, &backup, APO_CLSID);
    (target, backup, back)
}

#[test]
fn an_empty_fx_key_gets_our_effect_and_the_default_mode_then_goes_back() {
    // The P0 endpoint: FxProperties present and empty.
    let endpoint = Endpoint {
        fx_key: true,
        ..Endpoint::default()
    };
    let (target, _, back) = round_trip(&endpoint);
    assert_eq!(items(&target.composite_mfx), [APO_CLSID]);
    assert_eq!(items(&target.mfx_modes), [MODE_DEFAULT]);
    assert_eq!(target.mfx, None, "the legacy value is never written");
    assert_eq!(back, endpoint);
}

#[test]
fn a_legacy_manufacturer_effect_keeps_running_first() {
    let endpoint = Endpoint {
        fx_key: true,
        mfx: Some(Value::sz(VENDOR)),
        mfx_modes: Some(list(&[MODE_RAW])),
        ..Endpoint::default()
    };
    let (target, _, back) = round_trip(&endpoint);
    assert_eq!(items(&target.composite_mfx), [VENDOR, APO_CLSID]);
    assert_eq!(target.mfx, endpoint.mfx);
    assert_eq!(items(&target.mfx_modes), [MODE_RAW, MODE_DEFAULT]);
    assert_eq!(back, endpoint);
}

#[test]
fn a_composite_list_wins_over_the_legacy_value() {
    let endpoint = Endpoint {
        fx_key: true,
        mfx: Some(Value::sz(OTHER)),
        composite_mfx: Some(list(&[VENDOR])),
        ..Endpoint::default()
    };
    let (target, _, back) = round_trip(&endpoint);
    assert_eq!(items(&target.composite_mfx), [VENDOR, APO_CLSID]);
    assert_eq!(back, endpoint);
}

#[test]
fn audio_enhancements_are_switched_on_then_back_off() {
    let endpoint = Endpoint {
        fx_key: true,
        disable_sysfx: Some(Value::dword(1)),
        ..Endpoint::default()
    };
    let (target, _, back) = round_trip(&endpoint);
    assert_eq!(target.disable_sysfx, Some(Value::dword(0)));
    assert_eq!(back.disable_sysfx, Some(Value::dword(1)));
    // Already on, or absent: untouched.
    for value in [Some(Value::dword(0)), None] {
        let endpoint = Endpoint {
            disable_sysfx: value.clone(),
            ..endpoint.clone()
        };
        assert_eq!(install(&endpoint, APO_CLSID, None).0.disable_sysfx, value);
    }
}

#[test]
fn a_missing_fx_key_is_created_then_removed() {
    let endpoint = Endpoint::default();
    let (target, _, back) = round_trip(&endpoint);
    assert!(target.fx_key);
    assert!(!back.fx_key);
    assert_eq!(back, endpoint);
}

#[test]
fn a_created_fx_key_stays_when_someone_else_wrote_to_it() {
    let (target, backup) = install(&Endpoint::default(), APO_CLSID, None);
    let changed = Endpoint {
        fx_others: true,
        ..target
    };
    let back = uninstall(&changed, &backup, APO_CLSID);
    assert!(back.fx_key);
    assert_eq!(back.composite_mfx, None);
    assert_eq!(back.mfx_modes, None);
}

#[test]
fn the_default_mode_is_never_duplicated_nor_removed_when_it_was_there() {
    let endpoint = Endpoint {
        fx_key: true,
        mfx_modes: Some(list(&[&MODE_DEFAULT.to_lowercase(), MODE_COMMS])),
        ..Endpoint::default()
    };
    let (target, _, back) = round_trip(&endpoint);
    assert_eq!(target.mfx_modes, endpoint.mfx_modes);
    assert_eq!(back, endpoint);
}

#[test]
fn a_leftover_clsid_of_ours_is_always_removed() {
    // A previous removal lost its backup: our CLSID is already listed.
    let endpoint = Endpoint {
        fx_key: true,
        composite_mfx: Some(list(&[VENDOR, &APO_CLSID.to_lowercase()])),
        ..Endpoint::default()
    };
    let (target, _, back) = round_trip(&endpoint);
    assert_eq!(items(&target.composite_mfx).len(), 2, "not added twice");
    assert_eq!(items(&back.composite_mfx), [VENDOR]);
    let only_ours = Endpoint {
        fx_key: true,
        composite_mfx: Some(list(&[APO_CLSID])),
        ..Endpoint::default()
    };
    assert_eq!(round_trip(&only_ours).2.composite_mfx, None);
}

#[test]
fn a_list_changed_by_someone_else_loses_only_our_entry() {
    let endpoint = Endpoint {
        fx_key: true,
        composite_mfx: Some(list(&[VENDOR])),
        ..Endpoint::default()
    };
    let (target, backup) = install(&endpoint, APO_CLSID, None);
    let changed = Endpoint {
        composite_mfx: Some(list(&[OTHER, VENDOR, APO_CLSID])),
        ..target.clone()
    };
    let back = uninstall(&changed, &backup, APO_CLSID);
    assert_eq!(items(&back.composite_mfx), [OTHER, VENDOR]);
    // Changed back to the original list but in another encoding: the
    // original bytes return.
    let reordered = Endpoint {
        composite_mfx: Some(list(&[VENDOR, APO_CLSID, ""])),
        ..target
    };
    assert_eq!(
        uninstall(&reordered, &backup, APO_CLSID).composite_mfx,
        endpoint.composite_mfx
    );
}

#[test]
fn a_value_replaced_by_someone_else_is_left_alone() {
    let endpoint = Endpoint {
        fx_key: true,
        disable_sysfx: Some(Value::dword(1)),
        ..Endpoint::default()
    };
    let (target, backup) = install(&endpoint, APO_CLSID, None);
    let changed = Endpoint {
        composite_mfx: Some(Value::sz("not a list")),
        disable_sysfx: Some(Value::dword(7)),
        ..target
    };
    let back = uninstall(&changed, &backup, APO_CLSID);
    assert_eq!(back.composite_mfx, changed.composite_mfx);
    assert_eq!(back.disable_sysfx, Some(Value::dword(7)));
}

/// The status and the removal start from the endpoints themselves: an
/// endpoint carries the APO when our CLSID is in its composite list, the
/// only value the installation writes it to.
#[test]
fn an_endpoint_carries_the_apo_when_its_list_names_our_class() {
    let with = |items: &[&str]| Endpoint {
        fx_key: true,
        composite_mfx: Some(list(items)),
        ..Endpoint::default()
    };
    assert!(carries(&with(&[VENDOR, APO_CLSID]), APO_CLSID));
    assert!(carries(&with(&[&APO_CLSID.to_lowercase()]), APO_CLSID));
    assert!(!carries(&with(&[VENDOR]), APO_CLSID));
    assert!(!carries(&with(&[]), APO_CLSID));
    assert!(!carries(&Endpoint::default(), APO_CLSID));
    assert!(
        !carries(
            &Endpoint {
                fx_key: true,
                mfx_modes: Some(list(&[APO_CLSID])),
                ..Endpoint::default()
            },
            APO_CLSID
        ),
        "a mode list is not an effect list"
    );
    let (installed, backup) = install(&with(&[VENDOR]), APO_CLSID, None);
    assert!(carries(&installed, APO_CLSID));
    assert!(!carries(
        &uninstall(&installed, &backup, APO_CLSID),
        APO_CLSID
    ));
}

/// A microphone that carries the APO without any backup (left by an older
/// helper, or its backup lost): only our CLSID goes, everything else of
/// the endpoint stays as it is.
#[test]
fn a_leftover_without_backup_loses_only_our_class() {
    let endpoint = Endpoint {
        fx_key: true,
        fx_others: true,
        mfx: Some(Value::sz(VENDOR)),
        composite_mfx: Some(list(&[VENDOR, APO_CLSID, OTHER])),
        mfx_modes: Some(list(&[MODE_DEFAULT, MODE_COMMS])),
        gfx: Some(Value::sz(OTHER)),
        disable_sysfx: Some(Value::dword(0)),
    };
    let removed = remove_leftover(&endpoint, APO_CLSID);
    assert_eq!(
        removed,
        Endpoint {
            composite_mfx: Some(list(&[VENDOR, OTHER])),
            ..endpoint.clone()
        }
    );
    let only_ours = Endpoint {
        fx_key: true,
        composite_mfx: Some(list(&[&APO_CLSID.to_lowercase()])),
        mfx_modes: Some(list(&[MODE_DEFAULT])),
        ..Endpoint::default()
    };
    assert_eq!(
        remove_leftover(&only_ours, APO_CLSID),
        Endpoint {
            composite_mfx: None,
            ..only_ours
        },
        "an emptied list goes, the key and the modes stay"
    );
    let without = Endpoint {
        composite_mfx: Some(list(&[VENDOR])),
        ..endpoint
    };
    assert_eq!(remove_leftover(&without, APO_CLSID), without);
}

#[test]
fn value_decoding_is_strict() {
    assert_eq!(Value::dword(5).as_dword(), Some(5));
    assert_eq!(
        Value {
            kind: REG_DWORD,
            data: vec![1, 2, 3]
        }
        .as_dword(),
        None
    );
    assert_eq!(
        Value {
            kind: REG_SZ,
            data: 5u32.to_le_bytes().to_vec()
        }
        .as_dword(),
        None
    );
    assert_eq!(Value::sz("abc").as_sz().as_deref(), Some("abc"));
    assert_eq!(
        Value {
            kind: REG_SZ,
            data: vec![0x61]
        }
        .as_sz(),
        None,
        "odd length"
    );
    assert_eq!(Value::sz("abc").as_list(), None);
    assert_eq!(list(&["a", "", "b"]).as_list().unwrap(), ["a", "b"]);
    assert_eq!(
        Value {
            kind: REG_MULTI_SZ,
            data: vec![]
        }
        .as_list()
        .unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(
        effective_mfx(&Endpoint {
            mfx: Some(Value::sz("")),
            ..Endpoint::default()
        }),
        Vec::<String>::new()
    );
}

#[test]
fn the_backup_text_is_versioned_and_strict() {
    let (_, backup) = install(&Endpoint::default(), APO_CLSID, None);
    let text = backup.to_text();
    assert!(text.starts_with("lc-mic-setup backup 2\n"));
    assert!(
        text.ends_with("\ngfx=absent\ninstalled_gfx=absent"),
        "{text}"
    );
    assert_eq!(Backup::from_text(&text), Some(backup.clone()));
    assert_eq!(Backup::from_text(""), None);
    assert_eq!(
        Backup::from_text(&text.replace("backup 2", "backup 3")),
        None
    );
    // The backups overlay 3.36 left on the PCs it installed the APO on:
    // no post-mix lines, still read, and only them.
    let v1 = text
        .replace("backup 2", "backup 1")
        .replace("\ngfx=absent\ninstalled_gfx=absent", "");
    assert_eq!(Backup::from_text(&v1), Some(backup));
    assert_eq!(
        Backup::from_text(&text.replace("backup 2", "backup 1")),
        None
    );
    assert_eq!(
        Backup::from_text(&text.replace("\ngfx=absent\ninstalled_gfx=absent", "")),
        None
    );
    assert_eq!(Backup::from_text(&format!("{text}\nextra")), None);
    assert_eq!(
        Backup::from_text(&text.replace("fx_key=false", "fx_key=maybe")),
        None
    );
    let short: Vec<&str> = text.lines().take(4).collect();
    assert_eq!(Backup::from_text(&short.join("\n")), None);
    // Hex digits only: a sign, a stray digit or another letter is refused.
    let installed = "installed_composite_mfx=7:7b";
    assert!(text.contains(installed));
    for bad in ["+7", "7", "7g", "é"] {
        let changed = text.replacen(installed, &format!("installed_composite_mfx=7:{bad}"), 1);
        assert_eq!(Backup::from_text(&changed), None, "{bad}");
    }
}

/// A driver update rewrites the endpoint's effects: ours is gone, the
/// overlay offers « Réparer », and the repair installs again over the
/// driver's values. Removal then gives back the driver's values, never the
/// ones from before the first installation (an old manufacturer CLSID the
/// new driver no longer registers would break the microphone).
#[test]
fn a_repair_after_a_driver_update_puts_back_the_driver_s_values() {
    let endpoint = Endpoint {
        fx_key: true,
        composite_mfx: Some(list(&[VENDOR])),
        mfx_modes: Some(list(&[MODE_RAW])),
        ..Endpoint::default()
    };
    let (_, backup) = install(&endpoint, APO_CLSID, None);
    let updated = Endpoint {
        fx_key: true,
        fx_others: true,
        mfx: None,
        composite_mfx: Some(list(&[OTHER])),
        mfx_modes: Some(list(&[MODE_COMMS])),
        gfx: None,
        disable_sysfx: Some(Value::dword(1)),
    };
    let (repaired, backup) = install(&updated, APO_CLSID, Some(&backup));
    assert_eq!(items(&repaired.composite_mfx), [OTHER, APO_CLSID]);
    assert_eq!(repaired.disable_sysfx, Some(Value::dword(0)));
    assert_eq!(uninstall(&repaired, &backup, APO_CLSID), updated);
}

/// The driver update deleted the whole `FxProperties` key: the repair
/// creates it again, and removal deletes it again.
#[test]
fn a_repair_after_the_fx_key_was_deleted_deletes_it_on_removal() {
    let endpoint = Endpoint {
        fx_key: true,
        composite_mfx: Some(list(&[VENDOR])),
        ..Endpoint::default()
    };
    let (_, backup) = install(&endpoint, APO_CLSID, None);
    let (repaired, backup) = install(&Endpoint::default(), APO_CLSID, Some(&backup));
    assert_eq!(items(&repaired.composite_mfx), [APO_CLSID]);
    assert_eq!(
        uninstall(&repaired, &backup, APO_CLSID),
        Endpoint::default()
    );
}

/// Steam Streaming Microphone (2026-12-11): no effect in the composite
/// list, the post-mix effect free. Ours goes there alone, enhancements on,
/// and removal gives the endpoint back.
#[test]
fn the_post_mix_effect_takes_our_class_alone_and_gives_the_endpoint_back() {
    let endpoint = Endpoint {
        fx_key: true,
        disable_sysfx: Some(Value::dword(1)),
        ..Endpoint::default()
    };
    let (target, backup) = install_in(&endpoint, APO_CLSID, None, Slot::Gfx);
    assert_eq!(target.gfx, Some(Value::sz(APO_CLSID)));
    assert_eq!(
        (target.composite_mfx.clone(), target.mfx_modes.clone()),
        (None, None)
    );
    assert_eq!(target.disable_sysfx, Some(Value::dword(0)));
    assert_eq!(slot_of(&target, APO_CLSID), Some(Slot::Gfx));
    assert!(carries(&target, APO_CLSID));
    assert_eq!(uninstall(&target, &backup, APO_CLSID), endpoint);
    // From no key at all: the key goes with our value.
    let (target, backup) = install_in(&Endpoint::default(), APO_CLSID, None, Slot::Gfx);
    assert!(target.fx_key);
    assert_eq!(uninstall(&target, &backup, APO_CLSID), Endpoint::default());
}

#[test]
fn the_place_of_our_class_is_read_from_the_endpoint() {
    let with_gfx = |value: &str| Endpoint {
        fx_key: true,
        gfx: Some(Value::sz(value)),
        ..Endpoint::default()
    };
    assert_eq!(slot_of(&with_gfx(APO_CLSID), APO_CLSID), Some(Slot::Gfx));
    assert_eq!(
        slot_of(&with_gfx(&APO_CLSID.to_lowercase()), APO_CLSID),
        Some(Slot::Gfx)
    );
    assert_eq!(slot_of(&with_gfx(VENDOR), APO_CLSID), None);
    let in_list = Endpoint {
        composite_mfx: Some(list(&[VENDOR, APO_CLSID])),
        ..with_gfx(VENDOR)
    };
    assert_eq!(slot_of(&in_list, APO_CLSID), Some(Slot::Mfx));
    assert_eq!(slot_of(&Endpoint::default(), APO_CLSID), None);
    // A list that is not a REG_SZ is not ours.
    let odd = Endpoint {
        gfx: Some(list(&[APO_CLSID])),
        ..Endpoint::default()
    };
    assert_eq!(slot_of(&odd, APO_CLSID), None);
    assert_eq!(Slot::from_name("gfx"), Some(Slot::Gfx));
    assert_eq!(Slot::from_name("mfx"), Some(Slot::Mfx));
    assert_eq!(Slot::from_name("GFX"), None);
}

/// A manufacturer's post-mix effect is someone else's: never overwritten.
#[test]
fn only_a_free_post_mix_effect_takes_our_class() {
    let with = |gfx: Option<Value>| Endpoint {
        fx_key: true,
        gfx,
        ..Endpoint::default()
    };
    assert!(gfx_free(&with(None), APO_CLSID));
    assert!(gfx_free(&with(Some(Value::sz(""))), APO_CLSID));
    assert!(gfx_free(
        &with(Some(Value::sz(&APO_CLSID.to_lowercase()))),
        APO_CLSID
    ));
    assert!(!gfx_free(&with(Some(Value::sz(VENDOR))), APO_CLSID));
    assert!(
        !gfx_free(&with(Some(Value::dword(7))), APO_CLSID),
        "unknown: not ours"
    );
    // The place: where it is, else the post-mix effect when learned and
    // free, else the composite list.
    let free = with(None);
    let taken = with(Some(Value::sz(VENDOR)));
    assert_eq!(slot_for(&free, APO_CLSID, None), Slot::Mfx);
    assert_eq!(slot_for(&free, APO_CLSID, Some(Slot::Mfx)), Slot::Mfx);
    assert_eq!(slot_for(&free, APO_CLSID, Some(Slot::Gfx)), Slot::Gfx);
    assert_eq!(slot_for(&taken, APO_CLSID, Some(Slot::Gfx)), Slot::Mfx);
    let (in_list, _) = install(&free, APO_CLSID, None);
    assert_eq!(
        slot_for(&in_list, APO_CLSID, Some(Slot::Gfx)),
        Slot::Mfx,
        "where it is"
    );
    let (in_gfx, _) = install_in(&free, APO_CLSID, None, Slot::Gfx);
    assert_eq!(slot_for(&in_gfx, APO_CLSID, None), Slot::Gfx, "where it is");
}

/// A leftover of ours in the post-mix effect goes, someone else's stays.
#[test]
fn a_leftover_in_the_post_mix_effect_is_removed() {
    let endpoint = Endpoint {
        fx_key: true,
        gfx: Some(Value::sz(APO_CLSID)),
        composite_mfx: Some(list(&[VENDOR])),
        ..Endpoint::default()
    };
    assert_eq!(
        remove_leftover(&endpoint, APO_CLSID),
        Endpoint {
            gfx: None,
            ..endpoint.clone()
        }
    );
    // Removal with a backup that does not know it (overlay 3.36's).
    let (_, backup) = install(&Endpoint::default(), APO_CLSID, None);
    let back = uninstall(&endpoint, &backup, APO_CLSID);
    assert_eq!(back.gfx, None);
    let theirs = Endpoint {
        gfx: Some(Value::sz(VENDOR)),
        ..endpoint
    };
    assert_eq!(remove_leftover(&theirs, APO_CLSID), theirs);
    assert_eq!(
        uninstall(&theirs, &backup, APO_CLSID).gfx,
        Some(Value::sz(VENDOR))
    );
}

/// The post-mix effect rewritten by someone else after the installation
/// (a driver update) is left alone by the removal.
#[test]
fn a_post_mix_effect_rewritten_since_is_left_alone() {
    let (target, backup) = install_in(&Endpoint::default(), APO_CLSID, None, Slot::Gfx);
    let rewritten = Endpoint {
        gfx: Some(Value::sz(VENDOR)),
        ..target
    };
    let back = uninstall(&rewritten, &backup, APO_CLSID);
    assert_eq!(back.gfx, Some(Value::sz(VENDOR)));
    assert!(back.fx_key, "their value keeps the key");
}

// ------------------------------------------------------------- properties

fn clsid() -> impl Strategy<Value = String> {
    (any::<u128>(), any::<bool>()).prop_map(|(n, upper)| {
        let hex = format!("{n:032x}");
        let text = format!(
            "{{{}-{}-{}-{}-{}}}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        if upper {
            text.to_uppercase()
        } else {
            text
        }
    })
}

fn foreign_clsid() -> impl Strategy<Value = String> {
    clsid().prop_filter("not ours", |c| !c.eq_ignore_ascii_case(APO_CLSID))
}

fn garbage() -> impl Strategy<Value = Value> {
    (0u32..12, proptest::collection::vec(any::<u8>(), 0..12))
        .prop_map(|(kind, data)| Value { kind, data })
}

fn clsid_list() -> impl Strategy<Value = Value> {
    proptest::collection::vec(foreign_clsid(), 0..4).prop_map(|l| Value::multi_sz(&l))
}

fn mode_list() -> impl Strategy<Value = Value> {
    proptest::collection::vec(
        prop_oneof![
            Just(MODE_DEFAULT.to_owned()),
            Just(MODE_RAW.to_owned()),
            Just(MODE_COMMS.to_owned()),
            foreign_clsid()
        ],
        0..4,
    )
    .prop_map(|l| Value::multi_sz(&l))
}

/// Endpoints as the registry can hold them, never with our CLSID listed.
fn endpoint() -> impl Strategy<Value = Endpoint> {
    (
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(prop_oneof![
            foreign_clsid().prop_map(|c| Value::sz(&c)),
            garbage()
        ]),
        proptest::option::of(prop_oneof![clsid_list(), garbage()]),
        proptest::option::of(prop_oneof![mode_list(), garbage()]),
        proptest::option::of(prop_oneof![any::<u32>().prop_map(Value::dword), garbage()]),
        proptest::option::of(prop_oneof![
            foreign_clsid().prop_map(|c| Value::sz(&c)),
            Just(Value::sz("")),
            garbage()
        ]),
    )
        .prop_map(
            |(fx_key, fx_others, mfx, composite_mfx, mfx_modes, disable_sysfx, gfx)| {
                if fx_key {
                    Endpoint {
                        fx_key,
                        fx_others,
                        mfx,
                        composite_mfx,
                        mfx_modes,
                        gfx,
                        disable_sysfx,
                    }
                } else {
                    Endpoint {
                        disable_sysfx,
                        ..Endpoint::default()
                    }
                }
            },
        )
}

fn count(list: &[String], item: &str) -> usize {
    list.iter().filter(|x| x.eq_ignore_ascii_case(item)).count()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn removing_after_installing_gives_the_endpoint_back(endpoint in endpoint()) {
        let (_, _, back) = round_trip(&endpoint);
        prop_assert_eq!(back, endpoint);
    }

    #[test]
    fn installing_twice_changes_nothing(endpoint in endpoint()) {
        let (target, backup) = install(&endpoint, APO_CLSID, None);
        let (again, backup_again) = install(&target, APO_CLSID, Some(&backup));
        prop_assert_eq!(&again, &target);
        prop_assert_eq!(&backup_again, &backup);
        prop_assert_eq!(uninstall(&again, &backup_again, APO_CLSID), endpoint);
    }

    #[test]
    fn removing_after_a_repair_gives_back_what_someone_else_wrote(
        endpoint in endpoint(),
        rewritten in endpoint(),
    ) {
        let (installed, backup) = install(&endpoint, APO_CLSID, None);
        // Someone else's values in a key that holds others of theirs. A
        // value that is by chance the one the installation wrote cannot be
        // told from one left alone (that one gets its original back).
        let rewritten = Endpoint { fx_key: true, fx_others: true, ..rewritten };
        prop_assume!(rewritten.mfx_modes != installed.mfx_modes);
        prop_assume!(rewritten.disable_sysfx != installed.disable_sysfx);
        let (repaired, backup) = install(&rewritten, APO_CLSID, Some(&backup));
        prop_assert_eq!(uninstall(&repaired, &backup, APO_CLSID), rewritten);
    }

    #[test]
    fn the_effects_already_there_run_first_and_ours_once(endpoint in endpoint()) {
        let (target, _) = install(&endpoint, APO_CLSID, None);
        let list = items(&target.composite_mfx);
        prop_assert_eq!(count(&list, APO_CLSID), 1);
        prop_assert!(list.last().unwrap().eq_ignore_ascii_case(APO_CLSID));
        let before = effective_mfx(&endpoint);
        prop_assert_eq!(&list[..list.len() - 1], before.as_slice());
        prop_assert_eq!(&target.mfx, &endpoint.mfx);
        prop_assert!(target.fx_key);
    }

    #[test]
    fn the_default_mode_is_supported_and_other_modes_kept(endpoint in endpoint()) {
        let (target, _) = install(&endpoint, APO_CLSID, None);
        let modes = items(&target.mfx_modes);
        let before = endpoint.mfx_modes.as_ref().and_then(Value::as_list).unwrap_or_default();
        prop_assert!(count(&modes, MODE_DEFAULT) == count(&before, MODE_DEFAULT).max(1));
        prop_assert_eq!(&modes[..before.len()], before.as_slice());
    }

    #[test]
    fn enhancements_end_up_on_only_when_they_were_off(endpoint in endpoint()) {
        let (target, _) = install(&endpoint, APO_CLSID, None);
        match endpoint.disable_sysfx.as_ref().and_then(Value::as_dword) {
            Some(v) if v != 0 => prop_assert_eq!(target.disable_sysfx, Some(Value::dword(0))),
            _ => prop_assert_eq!(target.disable_sysfx, endpoint.disable_sysfx),
        }
    }

    #[test]
    fn entries_added_by_someone_else_survive_the_removal(
        endpoint in endpoint(),
        extra in proptest::collection::vec((foreign_clsid(), any::<prop::sample::Index>()), 1..4),
    ) {
        let (target, backup) = install(&endpoint, APO_CLSID, None);
        let mut list = items(&target.composite_mfx);
        for (clsid, at) in &extra {
            let index = at.index(list.len() + 1);
            list.insert(index, clsid.clone());
        }
        let changed = Endpoint { composite_mfx: Some(Value::multi_sz(&list)), ..target };
        let back = uninstall(&changed, &backup, APO_CLSID);
        let expected: Vec<String> = list.iter().filter(|x| !x.eq_ignore_ascii_case(APO_CLSID)).cloned().collect();
        let after = back.composite_mfx.as_ref().and_then(Value::as_list).unwrap_or_default();
        prop_assert_eq!(after, expected);
    }

    #[test]
    fn a_leftover_removal_touches_nothing_but_our_class(
        endpoint in endpoint(),
        at in any::<prop::sample::Index>(),
    ) {
        prop_assume!(endpoint.fx_key);
        let mut list = effective_mfx(&endpoint);
        let index = at.index(list.len() + 1);
        list.insert(index, APO_CLSID.to_owned());
        let leftover = Endpoint { composite_mfx: Some(Value::multi_sz(&list)), ..endpoint.clone() };
        prop_assert!(carries(&leftover, APO_CLSID));
        let removed = remove_leftover(&leftover, APO_CLSID);
        prop_assert!(!carries(&removed, APO_CLSID));
        let rest: Vec<String> = list.iter().filter(|x| !x.eq_ignore_ascii_case(APO_CLSID)).cloned().collect();
        let after = removed.composite_mfx.as_ref().and_then(Value::as_list).unwrap_or_default();
        prop_assert_eq!(after, rest);
        prop_assert_eq!(Endpoint { composite_mfx: None, ..removed }, Endpoint { composite_mfx: None, ..endpoint });
    }

    #[test]
    fn our_clsid_never_stays_after_removal(
        endpoint in endpoint(),
        leftover in any::<bool>(),
    ) {
        let endpoint = if leftover && endpoint.fx_key {
            let mut list = effective_mfx(&endpoint);
            list.push(APO_CLSID.to_lowercase());
            Endpoint { composite_mfx: Some(Value::multi_sz(&list)), ..endpoint }
        } else {
            endpoint
        };
        let (_, _, back) = round_trip(&endpoint);
        let after = back.composite_mfx.as_ref().and_then(Value::as_list).unwrap_or_default();
        prop_assert_eq!(count(&after, APO_CLSID), 0);
    }

    #[test]
    fn the_post_mix_effect_round_trips_where_it_is_free(endpoint in endpoint()) {
        prop_assume!(gfx_free(&endpoint, APO_CLSID));
        let (target, backup) = install_in(&endpoint, APO_CLSID, None, Slot::Gfx);
        prop_assert_eq!(slot_of(&target, APO_CLSID), Some(Slot::Gfx));
        prop_assert_eq!(&target.composite_mfx, &endpoint.composite_mfx);
        prop_assert_eq!(&target.mfx_modes, &endpoint.mfx_modes);
        let (again, backup_again) = install_in(&target, APO_CLSID, Some(&backup), Slot::Gfx);
        prop_assert_eq!(&again, &target);
        prop_assert_eq!(uninstall(&again, &backup_again, APO_CLSID), endpoint);
    }

    #[test]
    fn the_composite_list_leaves_the_post_mix_effect_alone(endpoint in endpoint()) {
        let (target, backup) = install(&endpoint, APO_CLSID, None);
        prop_assert_eq!(&target.gfx, &endpoint.gfx);
        prop_assert_eq!(Backup::from_text(&backup.to_text()), Some(backup));
    }

    #[test]
    fn the_backup_text_round_trips(endpoint in endpoint()) {
        let (_, backup) = install(&endpoint, APO_CLSID, None);
        prop_assert_eq!(Backup::from_text(&backup.to_text()), Some(backup));
    }

    #[test]
    fn any_backup_text_parses_without_panicking(text in ".{0,400}") {
        drop(Backup::from_text(&text));
    }
}
