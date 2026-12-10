//! The commands end to end on a redirected HKLM (`fake::Hklm`), with files
//! and services recorded by `Recorder`: what each command leaves in the
//! registry, what it asks of the PC, and its exit code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use lc_mic_ring::install::{APO_CLSID, APO_VERSION, VALUE_APO_VERSION, VALUE_USER_SID};
use lc_mic_setup::cli::{parse_endpoint, Command, Exit};
use lc_mic_setup::plan::{
    carries, Backup, Endpoint, Value, COMPOSITE_MFX, DISABLE_SYSFX, MFX_MODES, MODE_DEFAULT,
};

use super::fake::{endpoint, list, locked_endpoint, remove_endpoint, Hklm};
use super::registry::{self, dword, sz, Res};
use super::{execute, read_status, status_exit, System};

/// The P0 microphone: a manufacturer's effect, enhancements off.
const MIC: &str = "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}";
/// A headset without effects.
const HEADSET: &str = "{0.0.1.00000000}.{aaaaaaaa-1111-2222-3333-444444444444}";
/// A webcam microphone.
const WEBCAM: &str = "{0.0.1.00000000}.{cccccccc-5555-6666-7777-888888888888}";
const SID: &str = "S-1-5-21-1111111111-2222222222-3333333333-1001";
const VENDOR: &str = "{11111111-2222-3333-4444-555555555555}";
const MODE_COMMS: &str = "{98951333-B9CD-48B1-A0A3-FF40682D73F7}";
const DLL_V1: &str = r"C:\Program Files\LiveChat\MicApo\lc_mic_apo-v1-000000000001.dll";
const DLL_V2: &str = r"C:\Program Files\LiveChat\MicApo\lc_mic_apo-v1-000000000002.dll";

/// Files and services, as the commands ask for them.
struct Recorder {
    prepare: Res<()>,
    dll: Result<(PathBuf, bool), (bool, String)>,
    restart: Res<Vec<String>>,
    calls: Vec<String>,
    logs: Vec<String>,
}

impl Recorder {
    /// A PC where everything works and the DLL `path` is copied (`new`).
    fn with_dll(path: &str, new: bool) -> Recorder {
        Recorder {
            prepare: Ok(()),
            dll: Ok((PathBuf::from(path), new)),
            restart: Ok(vec!["restarted".to_owned()]),
            calls: Vec::new(),
            logs: Vec::new(),
        }
    }

    fn new() -> Recorder {
        Recorder::with_dll(DLL_V1, true)
    }

    /// The same DLL as the one installed: only endpoint changes restart.
    fn same_dll() -> Recorder {
        Recorder::with_dll(DLL_V1, false)
    }

    fn restarts(&self) -> Vec<&str> {
        self.calls
            .iter()
            .map(String::as_str)
            .filter(|call| call.starts_with("restart"))
            .collect()
    }

    fn logged(&self, text: &str) -> bool {
        self.logs.iter().any(|line| line.contains(text))
    }
}

impl System for Recorder {
    fn prepare_data_dir(&mut self) -> Res<()> {
        self.calls.push("prepare_data_dir".to_owned());
        self.prepare.clone()
    }

    fn install_dll(&mut self) -> Result<(PathBuf, bool), (bool, String)> {
        self.calls.push("install_dll".to_owned());
        self.dll.clone()
    }

    fn delete_dlls(&mut self, keep: Option<&Path>) -> Vec<String> {
        let keep = keep.map_or("none".to_owned(), |path| path.display().to_string());
        self.calls.push(format!("delete_dlls keep={keep}"));
        vec![format!("kept {keep}")]
    }

    fn remove_data_dir(&mut self) {
        self.calls.push("remove_data_dir".to_owned());
    }

    fn restart_engine(&mut self) -> Res<Vec<String>> {
        self.calls.push("restart_engine".to_owned());
        self.restart.clone()
    }

    fn log(&mut self, message: &str) {
        self.logs.push(message.to_owned());
    }
}

fn guid(id: &str) -> String {
    parse_endpoint(id).unwrap().guid
}

/// The ID `status` reports for `id`: the GUID in lower case.
fn reported(id: &str) -> String {
    format!("{{0.0.1.00000000}}.{}", guid(id))
}

fn install_on(ids: &[&str]) -> Command {
    Command::Install {
        endpoints: ids.iter().map(|id| parse_endpoint(id).unwrap()).collect(),
        sid: SID.to_owned(),
    }
}

fn install(id: &str) -> Command {
    install_on(&[id])
}

fn vendor_mic(id: &str) {
    endpoint(
        &guid(id),
        Some(&[(COMPOSITE_MFX, list(&[VENDOR]))]),
        &[(DISABLE_SYSFX, Value::dword(1))],
    );
}

fn bare(id: &str) {
    endpoint(&guid(id), None, &[]);
}

fn read(id: &str) -> Endpoint {
    registry::read_endpoint(&guid(id)).unwrap()
}

fn backup_text(id: &str) -> Option<String> {
    registry::read_backups()
        .unwrap()
        .into_iter()
        .find(|(known, _)| *known == guid(id))
        .and_then(|(_, text)| text)
}

fn backup(id: &str) -> Backup {
    Backup::from_text(&backup_text(id).unwrap()).unwrap()
}

fn carried(id: &str) -> bool {
    carries(&read(id), APO_CLSID)
}

/// Runs `command` with `system`, which must succeed.
fn ok(system: &mut Recorder, command: &Command) {
    assert_eq!(execute(system, command), Exit::Ok, "{:?}", system.logs);
}

/// Installs on `ids` with a fresh recorder; the recorder is returned.
fn installed_on(ids: &[&str]) -> Recorder {
    let mut system = Recorder::new();
    ok(&mut system, &install_on(ids));
    system
}

#[test]
fn install_adds_the_apo_after_the_vendor_effect_and_records_how_to_undo_it() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    let system = installed_on(&[MIC]);

    let after = read(MIC);
    assert_eq!(
        after.composite_mfx.and_then(|v| v.as_list()),
        Some(vec![VENDOR.to_owned(), APO_CLSID.to_owned()])
    );
    assert!(after
        .mfx_modes
        .and_then(|v| v.as_list())
        .is_some_and(|modes| modes.iter().any(|m| m == MODE_DEFAULT)));
    assert_eq!(
        after.disable_sysfx,
        Some(Value::dword(0)),
        "enhancements back on"
    );

    let ours = registry::read_ours().unwrap().unwrap();
    assert_eq!(ours.sid.as_deref(), Some(SID));
    assert_eq!(ours.dll.as_deref(), Some(DLL_V1));
    assert_eq!(ours.version, Some(APO_VERSION));
    assert!(!ours.disabled);
    let backup = backup(MIC);
    assert!(backup.fx_key);
    assert_eq!(backup.composite_mfx, Some(list(&[VENDOR])));
    assert_eq!(backup.disable_sysfx, Some(Value::dword(1)));
    assert!(registry::com_registered().unwrap());

    assert_eq!(
        system.calls,
        [
            "prepare_data_dir".to_owned(),
            "install_dll".to_owned(),
            "restart_engine".to_owned(),
            format!("delete_dlls keep={DLL_V1}"),
        ]
    );
    assert!(system.logged("restarted") && system.logged(&format!("kept {DLL_V1}")));
}

/// Several microphones in one run: one DLL copy, one audio restart, each
/// microphone with its own backup.
#[test]
fn several_microphones_are_set_up_in_one_run_with_one_restart() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    bare(WEBCAM);
    let system = installed_on(&[MIC, HEADSET]);
    assert!(carried(MIC) && carried(HEADSET));
    assert!(!carried(WEBCAM), "only the ones listed");
    assert_eq!(backup(MIC).disable_sysfx, Some(Value::dword(1)));
    assert!(!backup(HEADSET).fx_key, "the headset's own backup");
    assert_eq!(backup_text(WEBCAM), None);
    assert_eq!(system.restarts(), ["restart_engine"]);
    assert_eq!(
        system.calls.iter().filter(|c| *c == "install_dll").count(),
        1
    );
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(MIC), reported(HEADSET)]);
    assert!(status.lost.is_empty() && !status.needs_repair());
}

#[test]
fn installing_again_changes_nothing_and_restarts_nothing() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    installed_on(&[MIC, HEADSET]);
    let (mic, headset) = (read(MIC), read(HEADSET));
    let mut again = Recorder::same_dll();
    // In another order: the set is what counts.
    ok(&mut again, &install_on(&[HEADSET, MIC]));
    assert_eq!((read(MIC), read(HEADSET)), (mic, headset));
    assert!(again.restarts().is_empty(), "{:?}", again.calls);
    assert_eq!(
        backup(MIC).disable_sysfx,
        Some(Value::dword(1)),
        "the backup keeps the values from before the first installation"
    );
}

#[test]
fn a_new_dll_restarts_the_engine_only() {
    for (path, new) in [(DLL_V2, true), (DLL_V1, true), (DLL_V2, false)] {
        let _hklm = Hklm::new();
        vendor_mic(MIC);
        installed_on(&[MIC]);
        let mut update = Recorder::with_dll(path, new);
        ok(&mut update, &install(MIC));
        assert_eq!(update.restarts(), ["restart_engine"], "{path} new={new}");
        assert_eq!(
            registry::read_ours().unwrap().unwrap().dll.as_deref(),
            Some(path)
        );
        assert!(update.calls.contains(&format!("delete_dlls keep={path}")));
    }
}

/// Unticking a microphone puts it back exactly as it was, and leaves the
/// others alone.
#[test]
fn a_microphone_left_out_is_put_back_and_the_others_stay() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    let mic_before = read(MIC);
    installed_on(&[MIC, HEADSET]);
    let headset = read(HEADSET);

    let mut changed = Recorder::same_dll();
    ok(&mut changed, &install(HEADSET));
    assert_eq!(read(MIC), mic_before);
    assert_eq!(backup_text(MIC), None, "its backup goes");
    assert_eq!(read(HEADSET), headset, "untouched");
    assert_eq!(changed.restarts(), ["restart_engine"]);
    assert_eq!(read_status().unwrap().endpoints, [reported(HEADSET)]);
}

#[test]
fn moving_to_another_microphone_puts_the_first_one_back() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    let mic_before = read(MIC);
    installed_on(&[MIC]);

    let mut moved = Recorder::same_dll();
    ok(&mut moved, &install(HEADSET));
    assert_eq!(read(MIC), mic_before);
    assert!(read(HEADSET)
        .composite_mfx
        .and_then(|v| v.as_list())
        .is_some_and(|list| list == [APO_CLSID]));
    assert!(!backup(HEADSET).fx_key, "the backup is the headset's own");
    assert_eq!(moved.restarts(), ["restart_engine"]);
}

/// The new microphone already carries the APO as an installation leaves it
/// (a leftover, or set up by hand): writing it changes nothing, but putting
/// the first one back does, and the engine must reload both.
#[test]
fn moving_onto_a_microphone_already_set_up_still_restarts_the_engine() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    endpoint(
        &guid(HEADSET),
        Some(&[
            (COMPOSITE_MFX, list(&[APO_CLSID])),
            (MFX_MODES, list(&[MODE_DEFAULT])),
        ]),
        &[],
    );
    let headset_before = read(HEADSET);
    installed_on(&[MIC]);

    let mut moved = Recorder::same_dll();
    ok(&mut moved, &install(HEADSET));
    assert_eq!(read(HEADSET), headset_before, "nothing to write there");
    assert_eq!(moved.restarts(), ["restart_engine"]);
}

/// A microphone that carries the APO without a backup (an older helper, a
/// lost backup): it is found on the endpoint itself, reported, and loses
/// only our class when it is left out.
#[test]
fn a_leftover_microphone_is_found_on_the_endpoint_and_loses_only_our_class() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    endpoint(
        &guid(WEBCAM),
        Some(&[
            (COMPOSITE_MFX, list(&[VENDOR, APO_CLSID])),
            (MFX_MODES, list(&[MODE_DEFAULT, MODE_COMMS])),
        ]),
        &[(DISABLE_SYSFX, Value::dword(0))],
    );
    let webcam = read(WEBCAM);
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(WEBCAM)]);
    assert!(status.installed.is_none());
    assert_eq!(status_exit(&status), Exit::Ok, "the uninstaller removes it");

    let mut system = Recorder::new();
    ok(&mut system, &install(MIC));
    assert_eq!(
        read(WEBCAM),
        Endpoint {
            composite_mfx: Some(list(&[VENDOR])),
            ..webcam
        }
    );
    assert!(system.logged("backup=false"), "{:?}", system.logs);
    assert_eq!(read_status().unwrap().endpoints, [reported(MIC)]);
}

/// The single-microphone record of overlay 3.36 (endpoint and backup as
/// values of our key): its microphone is put back exactly, enhancements
/// off again included, and the old values go.
#[test]
fn the_record_of_the_single_microphone_helper_puts_its_microphone_back() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    let mic_before = read(MIC);
    installed_on(&[MIC]);
    let text = backup_text(MIC).unwrap();
    registry::delete_backup(&guid(MIC)).unwrap();
    registry::write_ours(&[("Endpoint", sz(MIC)), ("Backup", sz(&text))]).unwrap();

    let mut moved = Recorder::same_dll();
    ok(&mut moved, &install(HEADSET));
    assert_eq!(read(MIC), mic_before, "enhancements off again");
    assert!(registry::read_backups()
        .unwrap()
        .iter()
        .all(|(known, _)| *known != guid(MIC)));
    let key = registry::open(lc_mic_ring::install::REGISTRY_KEY, registry::Mode::Read)
        .unwrap()
        .unwrap();
    assert_eq!(key.get("Endpoint"), None);
    assert_eq!(key.get("Backup"), None);
}

#[test]
fn uninstall_puts_every_microphone_back_and_removes_everything() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    endpoint(
        &guid(WEBCAM),
        Some(&[(COMPOSITE_MFX, list(&[APO_CLSID]))]),
        &[],
    );
    let (mic, headset) = (read(MIC), read(HEADSET));
    installed_on(&[MIC, HEADSET]);
    // A reinstall keeps the first backups.
    installed_on(&[MIC, HEADSET]);

    let mut system = Recorder::new();
    ok(&mut system, &Command::Uninstall);
    assert_eq!((read(MIC), read(HEADSET)), (mic, headset));
    assert!(!carried(WEBCAM), "the leftover goes too");
    assert!(registry::read_ours().unwrap().is_none());
    assert!(registry::read_backups().unwrap().is_empty());
    assert!(!registry::com_registered().unwrap());
    assert_eq!(
        system.calls,
        ["restart_engine", "delete_dlls keep=none", "remove_data_dir"]
    );
}

/// A microphone that got the APO after the installation, without a backup
/// (an endpoint copied by Windows, an older helper): uninstall finds it
/// beside the recorded ones.
#[test]
fn uninstall_takes_the_apo_off_a_microphone_equipped_after_the_install() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    let (mic, headset) = (read(MIC), read(HEADSET));
    installed_on(&[MIC, HEADSET]);
    endpoint(
        &guid(WEBCAM),
        Some(&[(COMPOSITE_MFX, list(&[VENDOR, APO_CLSID]))]),
        &[],
    );

    let mut system = Recorder::new();
    ok(&mut system, &Command::Uninstall);
    assert_eq!((read(MIC), read(HEADSET)), (mic, headset));
    assert_eq!(read(WEBCAM).composite_mfx, Some(list(&[VENDOR])));
}

#[test]
fn uninstall_without_installation_restarts_nothing() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    let mut system = Recorder::new();
    assert_eq!(
        execute(&mut system, &Command::Uninstall),
        Exit::NotInstalled
    );
    assert_eq!(
        system.calls,
        ["delete_dlls keep=none"],
        "leftover DLLs still go"
    );
    assert!(system.logged("failed (NotInstalled)"), "{:?}", system.logs);
}

#[test]
fn a_leftover_microphone_alone_is_uninstalled() {
    let _hklm = Hklm::new();
    endpoint(
        &guid(WEBCAM),
        Some(&[(COMPOSITE_MFX, list(&[APO_CLSID]))]),
        &[],
    );
    let mut system = Recorder::new();
    ok(&mut system, &Command::Uninstall);
    assert!(!carried(WEBCAM));
    assert_eq!(system.restarts(), ["restart_engine"]);
}

#[test]
fn a_leftover_registration_is_removed_with_an_engine_restart() {
    let _hklm = Hklm::new();
    registry::register_com(DLL_V1, "LiveChat Mic APO").unwrap();
    let mut system = Recorder::new();
    ok(&mut system, &Command::Uninstall);
    assert!(!registry::com_registered().unwrap());
    assert_eq!(system.restarts(), ["restart_engine"]);
}

#[test]
fn a_microphone_gone_since_is_left_alone_and_forgotten() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    installed_on(&[MIC, HEADSET]);
    remove_endpoint(&guid(MIC));
    assert_eq!(
        read_status().unwrap().lost,
        Vec::<String>::new(),
        "gone is not lost: nothing to repair there"
    );
    let mut system = Recorder::same_dll();
    ok(&mut system, &install(HEADSET));
    assert!(
        !registry::endpoint_exists(&guid(MIC)).unwrap(),
        "not created again"
    );
    assert_eq!(backup_text(MIC), None);
    assert!(system.logged("is gone"), "{:?}", system.logs);
    assert!(system.restarts().is_empty(), "nothing changed");
}

#[test]
fn installing_on_an_unknown_microphone_changes_nothing() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    let before = read(MIC);
    for command in [install(HEADSET), install_on(&[MIC, HEADSET])] {
        let mut system = Recorder::new();
        assert_eq!(execute(&mut system, &command), Exit::BadEndpoint);
        assert!(system.calls.is_empty(), "{:?}", system.calls);
        assert_eq!(read(MIC), before);
        assert!(registry::read_ours().unwrap().is_none());
        assert!(!registry::com_registered().unwrap());
    }
}

#[test]
fn file_failures_stop_before_the_registry_with_their_own_exit_codes() {
    type Breakage = fn(&mut Recorder);
    let failures: [(Breakage, Exit); 3] = [
        (
            |r| r.dll = Err((true, "no DLL".to_owned())),
            Exit::MissingDll,
        ),
        (
            |r| r.dll = Err((false, "disk full".to_owned())),
            Exit::Files,
        ),
        (|r| r.prepare = Err("ACL".to_owned()), Exit::Files),
    ];
    for (break_it, exit) in failures {
        let _hklm = Hklm::new();
        vendor_mic(MIC);
        let before = read(MIC);
        let mut system = Recorder::new();
        break_it(&mut system);
        assert_eq!(execute(&mut system, &install(MIC)), exit);
        assert_eq!(read(MIC), before);
        assert!(registry::read_ours().unwrap().is_none());
        assert!(!registry::com_registered().unwrap());
        assert!(system.restarts().is_empty());
    }
}

#[test]
fn a_failed_restart_leaves_an_installation_that_can_be_undone() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    let before = (read(MIC), read(HEADSET));
    let mut system = Recorder::new();
    system.restart = Err("Audiosrv down".to_owned());
    assert_eq!(
        execute(&mut system, &install_on(&[MIC, HEADSET])),
        Exit::Services
    );
    assert!(system.logged("failed (Services)"), "{:?}", system.logs);
    ok(&mut Recorder::new(), &Command::Uninstall);
    assert_eq!((read(MIC), read(HEADSET)), before);
}

#[test]
fn the_backup_is_recorded_before_the_endpoint_changes() {
    // The endpoint write fails half-way: what is recorded must let
    // uninstall undo everything already done.
    let _hklm = Hklm::new();
    locked_endpoint(&guid(MIC));
    let mut system = Recorder::new();
    assert_eq!(execute(&mut system, &install(MIC)), Exit::Registry);
    assert!(system.restarts().is_empty());
    assert!(
        !backup(MIC).fx_key,
        "the backup says the endpoint had no effect key"
    );
    ok(&mut Recorder::new(), &Command::Uninstall);
    assert!(registry::read_ours().unwrap().is_none());
    assert!(!registry::com_registered().unwrap());
}

#[test]
fn repair_reinstalls_on_every_microphone_for_the_recorded_user() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    installed_on(&[MIC, HEADSET]);
    let endpoints = (read(MIC), read(HEADSET));
    // A broken installation: the class is gone, the DLL record is old.
    registry::unregister_com().unwrap();
    registry::write_ours(&[(VALUE_APO_VERSION, dword(0))]).unwrap();
    let mut system = Recorder::same_dll();
    ok(&mut system, &Command::Repair);
    assert!(registry::com_registered().unwrap());
    let ours = registry::read_ours().unwrap().unwrap();
    assert_eq!(ours.version, Some(APO_VERSION));
    assert_eq!(ours.sid.as_deref(), Some(SID));
    assert_eq!((read(MIC), read(HEADSET)), endpoints);
    assert_eq!(
        system.restarts(),
        ["restart_engine"],
        "audiodg loads the class registered again only after a restart"
    );
}

/// Windows rewrote a microphone's effects (driver update) and dropped
/// ours: the status says so, repair puts it back, and uninstall then
/// leaves the effects as the driver wrote them.
#[test]
fn a_microphone_windows_took_the_apo_from_is_repaired() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    installed_on(&[MIC, HEADSET]);
    const DRIVER: &str = "{99999999-8888-7777-6666-555555555555}";
    endpoint(&guid(MIC), Some(&[(COMPOSITE_MFX, list(&[DRIVER]))]), &[]);
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(HEADSET)]);
    assert_eq!(status.lost, [reported(MIC)]);
    assert!(status.needs_repair());

    let mut system = Recorder::same_dll();
    ok(&mut system, &Command::Repair);
    assert!(carried(MIC) && carried(HEADSET));
    assert_eq!(system.restarts(), ["restart_engine"]);
    let status = read_status().unwrap();
    assert!(status.lost.is_empty() && !status.needs_repair());

    ok(&mut Recorder::new(), &Command::Uninstall);
    assert_eq!(read(MIC).composite_mfx, Some(list(&[DRIVER])));
}

/// A microphone Windows took the APO from, left out of the ticks: it keeps
/// the effects the driver wrote, loses its backup, and is no longer
/// reported as one to repair.
#[test]
fn a_lost_microphone_left_out_loses_its_backup_and_is_no_longer_reported() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    installed_on(&[MIC, HEADSET]);
    const DRIVER: &str = "{99999999-8888-7777-6666-555555555555}";
    endpoint(&guid(MIC), Some(&[(COMPOSITE_MFX, list(&[DRIVER]))]), &[]);
    assert_eq!(read_status().unwrap().lost, [reported(MIC)]);

    ok(&mut Recorder::same_dll(), &install(HEADSET));
    assert_eq!(backup_text(MIC), None, "its backup goes");
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(HEADSET)]);
    assert!(status.lost.is_empty(), "{:?}", status.lost);
    assert!(!status.needs_repair());
    assert_eq!(read(MIC).composite_mfx, Some(list(&[DRIVER])));
}

#[test]
fn repair_needs_a_recorded_user_and_a_microphone() {
    let _hklm = Hklm::new();
    assert_eq!(
        execute(&mut Recorder::new(), &Command::Repair),
        Exit::NotInstalled
    );
    registry::write_ours(&[(VALUE_USER_SID, sz(SID))]).unwrap();
    assert_eq!(
        execute(&mut Recorder::new(), &Command::Repair),
        Exit::NotInstalled,
        "no microphone"
    );
    vendor_mic(MIC);
    registry::write_backup(&guid(MIC), "damaged").unwrap();
    registry::write_ours(&[(VALUE_USER_SID, None)]).unwrap();
    let mut system = Recorder::new();
    assert_eq!(execute(&mut system, &Command::Repair), Exit::NotInstalled);
    assert!(system.calls.is_empty());
}

#[test]
fn the_switch_flips_and_restarts_the_engine() {
    let _hklm = Hklm::new();
    let mut system = Recorder::new();
    assert_eq!(execute(&mut system, &Command::Disable), Exit::NotInstalled);
    assert!(system.restarts().is_empty());

    vendor_mic(MIC);
    installed_on(&[MIC]);
    let mut system = Recorder::new();
    ok(&mut system, &Command::Disable);
    assert!(registry::read_ours().unwrap().unwrap().disabled);
    assert_eq!(system.restarts(), ["restart_engine"]);
    assert!(system.logged("disabled=true"));
    ok(&mut Recorder::new(), &Command::Enable);
    assert!(!registry::read_ours().unwrap().unwrap().disabled);
}

#[test]
fn status_reports_what_is_on_this_pc() {
    let _hklm = Hklm::new();
    let nothing = read_status().unwrap();
    assert!(!nothing.registered && nothing.installed.is_none());
    assert!(nothing.endpoints.is_empty() && nothing.lost.is_empty());
    assert_eq!(nothing.bundled_version, APO_VERSION);
    assert_eq!(status_exit(&nothing), Exit::NotInstalled);
    assert_eq!(
        execute(&mut Recorder::new(), &Command::Status),
        Exit::NotInstalled
    );

    vendor_mic(MIC);
    bare(HEADSET);
    installed_on(&[MIC]);
    let status = read_status().unwrap();
    assert!(status.registered);
    let installed = status.installed.clone().unwrap();
    assert_eq!(installed.version, Some(APO_VERSION));
    assert_eq!(installed.dll.as_deref(), Some(DLL_V1));
    assert!(!installed.disabled);
    assert_eq!(status.endpoints, [reported(MIC)]);
    assert_eq!(status_exit(&status), Exit::Ok);
    assert_eq!(execute(&mut Recorder::new(), &Command::Status), Exit::Ok);
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The overlay sees why an elevated command failed: the failure is
/// recorded with its exit and message, and `status` reports it.
#[test]
fn a_failure_is_recorded_with_its_message_for_the_overlay() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    let before = now();
    let mut system = Recorder::new();
    system.prepare = Err("icacls C:\\ProgramData\\LiveChat /setowner: refused".to_owned());
    assert_eq!(execute(&mut system, &install(MIC)), Exit::Files);
    let failure = read_status().unwrap().last_failure.unwrap();
    assert_eq!(
        failure.message,
        "Files: icacls C:\\ProgramData\\LiveChat /setowner: refused"
    );
    assert!(failure.at >= before && failure.at <= now(), "{failure:?}");
    let status = read_status().unwrap();
    assert!(status.installed.is_none() && !status.registered);
    assert_eq!(
        status_exit(&status),
        Exit::Ok,
        "the uninstaller clears the record too"
    );
}

#[test]
fn the_next_success_clears_the_failure() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    let mut system = Recorder::new();
    system.restart = Err("Audiosrv down".to_owned());
    assert_eq!(execute(&mut system, &install(MIC)), Exit::Services);
    assert!(read_status().unwrap().last_failure.is_some());
    installed_on(&[MIC]);
    assert_eq!(read_status().unwrap().last_failure, None);
}

/// « Nothing installed » is an answer, not a failure: it records nothing,
/// and an uninstall that finds nothing else clears an old failure.
#[test]
fn nothing_installed_records_nothing_and_uninstall_clears_an_old_failure() {
    let _hklm = Hklm::new();
    for command in [Command::Repair, Command::Disable, Command::Enable] {
        assert_eq!(execute(&mut Recorder::new(), &command), Exit::NotInstalled);
        assert_eq!(read_status().unwrap().last_failure, None, "{command:?}");
    }
    vendor_mic(MIC);
    let mut system = Recorder::new();
    system.dll = Err((true, "no DLL".to_owned()));
    assert_eq!(execute(&mut system, &install(MIC)), Exit::MissingDll);
    assert!(read_status().unwrap().last_failure.is_some());
    assert_eq!(
        execute(&mut Recorder::new(), &Command::Uninstall),
        Exit::NotInstalled
    );
    let status = read_status().unwrap();
    assert_eq!(status.last_failure, None);
    assert_eq!(status_exit(&status), Exit::NotInstalled);
}

#[test]
fn a_leftover_registration_alone_is_reported_present() {
    let _hklm = Hklm::new();
    registry::register_com(DLL_V1, "LiveChat Mic APO").unwrap();
    let status = read_status().unwrap();
    assert!(status.registered && status.installed.is_none());
    assert_eq!(
        status_exit(&status),
        Exit::Ok,
        "the uninstaller must remove it"
    );
}
