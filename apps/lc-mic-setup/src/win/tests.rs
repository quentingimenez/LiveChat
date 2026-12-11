//! The commands end to end on a redirected HKLM (`fake::Hklm`), with files,
//! services and the check of the microphones recorded by `Recorder`: what
//! each command leaves in the registry, what it asks of the PC, and its
//! exit code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use lc_mic_ring::install::{
    APO_CLSID, APO_VERSION, VALUE_APO_VERSION, VALUE_DISABLED, VALUE_USER_SID,
};
use lc_mic_setup::check::Check;
use lc_mic_setup::cli::{parse_endpoint, Command, EndpointId, Exit};
use lc_mic_setup::plan::{
    carries, slot_of, Backup, Endpoint, Slot, Value, COMPOSITE_MFX, DISABLE_SYSFX, GFX, MFX_MODES,
    MODE_DEFAULT,
};
use lc_mic_setup::status::Phase;

use super::fake::{endpoint, list, locked_endpoint, remove_endpoint, Hklm};
use super::registry::{self, dword, sz, Res, DRIVER_CONFIGURATION};
use super::{execute, read_status, status_exit, System};

/// The P0 microphone: a manufacturer's effect, enhancements off.
const MIC: &str = "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}";
/// A headset without effects.
const HEADSET: &str = "{0.0.1.00000000}.{aaaaaaaa-1111-2222-3333-444444444444}";
/// A webcam microphone.
const WEBCAM: &str = "{0.0.1.00000000}.{cccccccc-5555-6666-7777-888888888888}";
/// A microphone Windows runs no effect on (Steam Streaming Microphone).
const STEAM: &str = "{0.0.1.00000000}.{b561a736-4331-45af-b205-c494dbb59fb1}";
/// Its driver, as Windows describes it in the endpoint's properties.
const STEAM_DRIVER: &str = r"oem48.inf:951e44ef99bea2f1:SteamStreamingMicrophone.NT:8.33.15.17:ROOT\SteamStreamingMicrophone";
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
    /// What the check finds on a microphone, by ID; `Runs` for the others.
    checks: Vec<(&'static str, Check)>,
    /// What the check finds on a microphone in one place only.
    places: Vec<(&'static str, Slot, Check)>,
    /// A restart of this command went through: the check sees the streams
    /// it built.
    restarted: bool,
    /// A witness of the check runs the APO: a silence is then a refusal,
    /// as `lc_mic_setup::check::run` finds it.
    witness_runs: bool,
    /// The witnesses each check was given.
    witnessed: Vec<Vec<String>>,
    calls: Vec<String>,
    /// The progress told to the overlay, `done` for `None`.
    phases: Vec<String>,
    logs: Vec<String>,
}

impl Recorder {
    /// A PC where everything works and the DLL `path` is copied (`new`).
    fn with_dll(path: &str, new: bool) -> Recorder {
        Recorder {
            prepare: Ok(()),
            dll: Ok((PathBuf::from(path), new)),
            restart: Ok(vec!["restarted".to_owned()]),
            checks: Vec::new(),
            places: Vec::new(),
            restarted: false,
            witness_runs: false,
            witnessed: Vec::new(),
            calls: Vec::new(),
            phases: Vec::new(),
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

    /// The check finds `check` on microphone `id`.
    fn finding(mut self, id: &'static str, check: Check) -> Recorder {
        self.checks.push((id, check));
        self
    }

    /// Windows runs no effect of ours on microphone `id` in `slot`, and
    /// runs it in the other one.
    fn refusing(mut self, id: &'static str, slot: Slot) -> Recorder {
        self.places.push((id, slot, Check::Refused));
        self
    }

    /// No reader of the APO shows anywhere while microphone `id` is in
    /// `slot`; it runs in the other one.
    fn unseen_in(mut self, id: &'static str, slot: Slot) -> Recorder {
        self.places.push((id, slot, Check::Unseen));
        self
    }

    /// The witnesses of the check run the APO.
    fn with_witnesses_running(mut self) -> Recorder {
        self.witness_runs = true;
        self
    }

    /// The microphones each check was asked for.
    fn checked(&self) -> Vec<&str> {
        self.calls
            .iter()
            .filter_map(|call| call.strip_prefix("check "))
            .collect()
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
        self.restarted |= self.restart.is_ok();
        self.restart.clone()
    }

    fn log(&mut self, message: &str) {
        self.logs.push(message.to_owned());
    }

    fn progress(&mut self, phase: Option<Phase>) {
        self.phases
            .push(phase.map_or("done", Phase::name).to_owned());
    }

    fn check(&mut self, endpoints: &[EndpointId], witnesses: &[EndpointId]) -> Vec<Check> {
        let ids: Vec<&str> = endpoints.iter().map(|e| e.guid.as_str()).collect();
        self.calls.push(format!("check {}", ids.join(" ")));
        self.witnessed
            .push(witnesses.iter().map(|w| w.guid.clone()).collect());
        let proof = self.witness_runs && !witnesses.is_empty();
        // P2-a of the review of 2026-12-11: a check in streams no restart
        // of this command built (one failed before) judges the old values.
        assert!(
            self.restarted,
            "checked before any restart of this command: {:?}",
            self.calls
        );
        endpoints
            .iter()
            .map(|endpoint| {
                let slot = slot_of(&registry::read_endpoint(&endpoint.guid).unwrap(), APO_CLSID);
                let place = self
                    .places
                    .iter()
                    .find(|(id, place, _)| guid(id) == endpoint.guid && Some(*place) == slot);
                let check = match place {
                    Some((_, _, check)) => check.clone(),
                    None => self
                        .checks
                        .iter()
                        .find(|(id, _)| guid(id) == endpoint.guid)
                        .map_or(Check::Runs, |(_, check)| check.clone()),
                };
                match check {
                    Check::Unseen if proof => Check::Refused,
                    other => other,
                }
            })
            .collect()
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
            format!("check {}", guid(MIC)),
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

// ------------------------------------------------------------ the check

/// Steam Streaming Microphone as Windows lists it: no effect, its driver
/// described in its properties.
fn steam(disable_sysfx: Option<u32>) {
    let mut props = vec![(DRIVER_CONFIGURATION, Value::sz(STEAM_DRIVER))];
    props.extend(disable_sysfx.map(|v| (DISABLE_SYSFX, Value::dword(v))));
    endpoint(&guid(STEAM), None, &props);
}

/// The defect of 2026-12-11: the APO went into Steam's effect list, the
/// engine restarted, and Windows never ran it there; `status` still said
/// the microphone carried it, so the board showed it « Équipé ». Windows
/// builds the composite chain only for a driver that reports processing
/// modes, which Steam's does not: the same run moves the APO to the
/// post-mix effect, restarts once more and checks again. It runs there.
#[test]
fn a_microphone_without_processing_modes_gets_the_post_mix_effect() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    steam(None);
    let steam_before = read(STEAM);
    let mut system = Recorder::new().refusing(STEAM, Slot::Mfx);
    ok(&mut system, &install_on(&[MIC, STEAM]));

    let steam = read(STEAM);
    assert_eq!(steam.gfx, Some(Value::sz(APO_CLSID)));
    assert_eq!(
        (steam.composite_mfx, steam.mfx_modes),
        (None, None),
        "out of the composite list"
    );
    assert_eq!(
        slot_of(&read(MIC), APO_CLSID),
        Some(Slot::Mfx),
        "the other stays"
    );
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(MIC), reported(STEAM)]);
    assert!(status.unchecked.is_empty() && status.refused.is_empty());
    assert_eq!(registry::read_slot(&guid(STEAM)).unwrap(), Some(Slot::Gfx));
    assert_eq!(
        system.restarts(),
        ["restart_engine", "restart_engine"],
        "two cuts"
    );
    assert_eq!(
        system.checked(),
        [format!("{} {}", guid(MIC), guid(STEAM)), guid(STEAM)],
        "both at once, then Steam alone"
    );
    let calls: Vec<&str> = system.calls.iter().map(String::as_str).collect();
    let second = calls.iter().rposition(|c| *c == "restart_engine").unwrap();
    let recheck = calls.iter().rposition(|c| c.starts_with("check ")).unwrap();
    assert!(second < recheck, "checked again once restarted: {calls:?}");
    assert_eq!(
        system.phases,
        ["applying", "checking", "applying", "checking", "done"]
    );
    // Taken off, Steam is as it was.
    ok(&mut Recorder::new(), &Command::Uninstall);
    assert_eq!(read(STEAM), steam_before);
}

/// The place that works is kept: ticked again later, Steam goes straight
/// to the post-mix effect, with one cut.
#[test]
fn the_post_mix_place_is_kept_for_the_next_time() {
    let _hklm = Hklm::new();
    steam(None);
    bare(HEADSET);
    ok(
        &mut Recorder::new().refusing(STEAM, Slot::Mfx),
        &install_on(&[HEADSET, STEAM]),
    );
    ok(&mut Recorder::same_dll(), &install(HEADSET));
    assert!(!carried(STEAM), "unticked");
    let mut again = Recorder::same_dll().refusing(STEAM, Slot::Mfx);
    ok(&mut again, &install_on(&[HEADSET, STEAM]));
    assert_eq!(read(STEAM).gfx, Some(Value::sz(APO_CLSID)));
    assert_eq!(read(STEAM).composite_mfx, None);
    assert_eq!(again.restarts(), ["restart_engine"]);
    assert_eq!(again.checked(), [guid(STEAM)]);
}

/// A driver update wipes the post-mix effect: the repair puts it back
/// there, where it runs, not in the composite list.
#[test]
fn a_repair_puts_the_apo_back_in_its_place() {
    let _hklm = Hklm::new();
    steam(None);
    ok(
        &mut Recorder::new().refusing(STEAM, Slot::Mfx),
        &install(STEAM),
    );
    registry::write_endpoint(
        &guid(STEAM),
        &read(STEAM),
        &Endpoint {
            gfx: None,
            ..read(STEAM)
        },
    )
    .unwrap();
    assert_eq!(read_status().unwrap().lost, [reported(STEAM)]);
    let mut repair = Recorder::same_dll().refusing(STEAM, Slot::Mfx);
    ok(&mut repair, &Command::Repair);
    assert_eq!(read(STEAM).gfx, Some(Value::sz(APO_CLSID)));
    assert_eq!(repair.checked(), [guid(STEAM)]);
    assert_eq!(repair.restarts(), ["restart_engine"]);
}

/// A manufacturer's post-mix effect is never replaced: a microphone that
/// runs nothing in the composite list is then put back and refused.
#[test]
fn a_manufacturer_post_mix_effect_is_never_replaced() {
    let _hklm = Hklm::new();
    endpoint(
        &guid(STEAM),
        Some(&[(GFX, Value::sz(VENDOR))]),
        &[(DRIVER_CONFIGURATION, Value::sz(STEAM_DRIVER))],
    );
    let before = read(STEAM);
    let mut system = Recorder::new().refusing(STEAM, Slot::Mfx);
    ok(&mut system, &install(STEAM));
    assert_eq!(read(STEAM), before);
    assert_eq!(read_status().unwrap().refused, [reported(STEAM)]);
    assert_eq!(system.restarts(), ["restart_engine"]);
    assert_eq!(system.checked(), [guid(STEAM)]);
}

/// Windows runs ours in neither place: the microphone is put back as it
/// was, in the same run, and refused; the other one keeps the APO.
#[test]
fn a_microphone_windows_runs_no_effect_on_is_put_back_and_refused() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    steam(None);
    let steam_before = read(STEAM);
    let mut system = Recorder::new().finding(STEAM, Check::Refused);
    ok(&mut system, &install_on(&[MIC, STEAM]));

    assert_eq!(read(STEAM), steam_before, "as it was before");
    assert_eq!(backup_text(STEAM), None, "no longer ours");
    assert!(carried(MIC), "the one that runs keeps it");
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(MIC)]);
    assert_eq!(status.refused, [reported(STEAM)]);
    assert!(status.lost.is_empty() && !status.needs_repair());
    assert_eq!(registry::read_slot(&guid(STEAM)).unwrap(), None);
    assert_eq!(system.restarts(), ["restart_engine", "restart_engine"]);
    assert_eq!(
        system.checked(),
        [format!("{} {}", guid(MIC), guid(STEAM)), guid(STEAM)]
    );
    assert!(system.logged("refused"), "{:?}", system.logs);
}

#[test]
fn a_refusal_lasts_while_the_driver_stays_the_same() {
    let _hklm = Hklm::new();
    steam(None);
    bare(HEADSET);
    ok(
        &mut Recorder::new().finding(STEAM, Check::Refused),
        &install_on(&[HEADSET, STEAM]),
    );
    // Another installation leaves the refusal alone.
    ok(&mut Recorder::same_dll(), &install(HEADSET));
    assert_eq!(read_status().unwrap().refused, [reported(STEAM)]);
    // A new driver: the microphone may be tried again.
    endpoint(
        &guid(STEAM),
        None,
        &[(
            DRIVER_CONFIGURATION,
            Value::sz("oem52.inf:0:Steam.NT:9.0.0.0:ROOT\\Steam"),
        )],
    );
    assert!(read_status().unwrap().refused.is_empty());
}

/// A microphone refused in the post-mix effect it ran in before (a driver
/// update since) forgets that place: under a new driver it is tried in the
/// composite list first, like any microphone.
#[test]
fn a_refused_microphone_forgets_its_post_mix_place() {
    let _hklm = Hklm::new();
    steam(None);
    ok(
        &mut Recorder::new().refusing(STEAM, Slot::Mfx),
        &install(STEAM),
    );
    assert_eq!(registry::read_slot(&guid(STEAM)).unwrap(), Some(Slot::Gfx));
    // The update wipes the post-mix effect; the repair finds nothing runs.
    registry::write_endpoint(
        &guid(STEAM),
        &read(STEAM),
        &Endpoint {
            gfx: None,
            ..read(STEAM)
        },
    )
    .unwrap();
    ok(
        &mut Recorder::same_dll().finding(STEAM, Check::Refused),
        &Command::Repair,
    );
    assert_eq!(read_status().unwrap().refused, [reported(STEAM)]);
    assert_eq!(registry::read_slot(&guid(STEAM)).unwrap(), None);
    endpoint(
        &guid(STEAM),
        None,
        &[(
            DRIVER_CONFIGURATION,
            Value::sz("oem52.inf:0:Steam.NT:9.0.0.0:ROOT\\Steam"),
        )],
    );
    let mut again = Recorder::same_dll();
    ok(&mut again, &install(STEAM));
    assert_eq!(slot_of(&read(STEAM), APO_CLSID), Some(Slot::Mfx));
    assert_eq!(again.checked(), [guid(STEAM)]);
}

#[test]
fn a_refused_microphone_that_runs_at_the_next_try_is_no_longer_refused() {
    let _hklm = Hklm::new();
    steam(None);
    bare(HEADSET);
    ok(
        &mut Recorder::new().finding(STEAM, Check::Refused),
        &install(STEAM),
    );
    assert_eq!(read_status().unwrap().refused, [reported(STEAM)]);
    let mut again = Recorder::same_dll();
    ok(&mut again, &install(STEAM));
    assert_eq!(again.checked(), [guid(STEAM)]);
    let status = read_status().unwrap();
    assert!(status.refused.is_empty());
    assert_eq!(status.endpoints, [reported(STEAM)]);
    // Unticked later, it is a microphone like any other, not refused.
    ok(&mut Recorder::same_dll(), &install(HEADSET));
    assert!(read_status().unwrap().refused.is_empty());
}

/// Q2 of 2026-12-11: a microphone that cannot be opened stays equipped,
/// reported unchecked, and is checked at the next run that reaches it.
#[test]
fn a_microphone_that_cannot_be_checked_stays_equipped_and_is_checked_next_time() {
    let _hklm = Hklm::new();
    steam(None);
    let mut system = Recorder::new().finding(
        STEAM,
        Check::Unchecked("not opened: E_ACCESSDENIED".to_owned()),
    );
    ok(&mut system, &install(STEAM));
    assert!(carried(STEAM));
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(STEAM)]);
    assert_eq!(status.unchecked, [reported(STEAM)]);
    assert!(status.refused.is_empty());
    assert!(system.logged("E_ACCESSDENIED"), "{:?}", system.logs);
    let mut again = Recorder::same_dll();
    ok(&mut again, &install(STEAM));
    assert_eq!(
        again.checked(),
        [guid(STEAM)],
        "nothing written, still checked"
    );
    assert!(read_status().unwrap().unchecked.is_empty());
}

#[test]
fn the_microphones_written_or_never_seen_running_are_checked() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    bare(HEADSET);
    installed_on(&[MIC]);
    let mut again = Recorder::same_dll();
    ok(&mut again, &install(MIC));
    assert!(
        again.checked().is_empty(),
        "nothing written: {:?}",
        again.calls
    );
    let mut more = Recorder::same_dll();
    ok(&mut more, &install_on(&[MIC, HEADSET]));
    assert_eq!(more.checked(), [guid(HEADSET)]);
    let mut fewer = Recorder::same_dll();
    ok(&mut fewer, &install(HEADSET));
    assert!(
        fewer.checked().is_empty(),
        "a microphone put back is not checked"
    );
    // Equipped by an older helper, which checked nothing: checked by the
    // next installation that keeps it, and by a repair.
    registry::set_checked(&guid(HEADSET), false).unwrap();
    assert_eq!(read_status().unwrap().unchecked, [reported(HEADSET)]);
    let mut older = Recorder::same_dll();
    ok(&mut older, &install(HEADSET));
    assert_eq!(older.checked(), [guid(HEADSET)]);
    assert_eq!(
        older.restarts(),
        ["restart_engine"],
        "nothing written, the engine restarted all the same to check it"
    );
    registry::set_checked(&guid(HEADSET), false).unwrap();
    let mut repair = Recorder::same_dll();
    ok(&mut repair, &Command::Repair);
    assert_eq!(repair.checked(), [guid(HEADSET)]);
}

/// Values written again (a repair after Windows took the APO off) are not
/// known to run until checked again.
#[test]
fn a_microphone_written_again_is_unchecked_until_seen_running() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    installed_on(&[MIC]);
    // Windows rewrote its effects: only the manufacturer's is left.
    vendor_mic(MIC);
    assert!(!carried(MIC));
    let unreachable = Check::Unchecked("not plugged".to_owned());
    let mut repair = Recorder::same_dll().finding(MIC, unreachable);
    ok(&mut repair, &Command::Repair);
    assert_eq!(read_status().unwrap().unchecked, [reported(MIC)]);
}

/// P2-a of the review of 2026-12-11: a restart that failed leaves the
/// streams of before; « Appliquer » again, with nothing to write, restarts
/// the engine before checking, so the old streams never refuse anything.
#[test]
fn after_a_failed_restart_the_next_run_restarts_before_checking() {
    let _hklm = Hklm::new();
    steam(None);
    let mut failed = Recorder::new();
    failed.restart = Err("Audiosrv did not stop".to_owned());
    assert_eq!(execute(&mut failed, &install(STEAM)), Exit::Services);
    assert!(failed.checked().is_empty(), "{:?}", failed.calls);
    assert_eq!(read_status().unwrap().unchecked, [reported(STEAM)]);
    let mut again = Recorder::same_dll();
    ok(&mut again, &install(STEAM));
    let calls: Vec<&str> = again.calls.iter().map(String::as_str).collect();
    let restart = calls.iter().position(|c| *c == "restart_engine");
    let check = calls.iter().position(|c| c.starts_with("check "));
    assert!(
        restart.is_some() && restart < check,
        "restarted, then checked: {calls:?}"
    );
    let status = read_status().unwrap();
    assert!(status.unchecked.is_empty() && status.refused.is_empty());
    assert_eq!(
        slot_of(&read(STEAM), APO_CLSID),
        Some(Slot::Mfx),
        "not moved"
    );
}

/// P1 of the review of 2026-12-11: no reader of the APO anywhere (its DLL
/// did not load, its section was not made) proves nothing about the
/// microphone. The post-mix effect is tried all the same; nothing showing
/// there either, the microphone goes back to the place it was equipped in,
/// unchecked, never refused, and the command fails with the reason.
#[test]
fn a_silence_with_no_reader_anywhere_never_refuses_a_microphone() {
    let _hklm = Hklm::new();
    steam(None);
    let mut system = Recorder::new()
        .unseen_in(STEAM, Slot::Mfx)
        .unseen_in(STEAM, Slot::Gfx);
    assert_eq!(execute(&mut system, &install(STEAM)), Exit::NotLoaded);
    assert_eq!(system.checked(), [guid(STEAM), guid(STEAM)], "both places");
    assert_eq!(system.restarts(), ["restart_engine", "restart_engine"]);
    assert_eq!(
        slot_of(&read(STEAM), APO_CLSID),
        Some(Slot::Mfx),
        "back in the place it was equipped in"
    );
    assert_eq!(read(STEAM).gfx, None);
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(STEAM)]);
    assert_eq!(status.silent, [reported(STEAM)], "{status:?}");
    assert!(status.unchecked.is_empty() && status.silent_again.is_empty());
    assert!(status.refused.is_empty() && status.refused_retry.is_empty());
    assert_eq!(registry::read_slot(&guid(STEAM)).unwrap(), None);
    let failure = status.last_failure.unwrap().message;
    assert!(failure.starts_with("NotLoaded: "), "{failure}");
    assert!(failure.contains(&guid(STEAM)), "{failure}");
    assert!(system.logged("no reader of the APO"), "{:?}", system.logs);
    // Taken off, it is as it was.
    ok(&mut Recorder::new(), &Command::Uninstall);
    assert!(!carried(STEAM));
}

/// Unseen in the composite list, it runs in the post-mix effect: that
/// proves the APO loads, and the place is kept.
#[test]
fn an_unseen_microphone_that_runs_in_the_post_mix_effect_keeps_that_place() {
    let _hklm = Hklm::new();
    steam(None);
    let mut system = Recorder::new().unseen_in(STEAM, Slot::Mfx);
    ok(&mut system, &install(STEAM));
    assert_eq!(read(STEAM).gfx, Some(Value::sz(APO_CLSID)));
    assert_eq!(registry::read_slot(&guid(STEAM)).unwrap(), Some(Slot::Gfx));
    assert!(read_status().unwrap().unchecked.is_empty());
}

/// A reader seen in the first round proves the APO loads on this PC: a
/// silence of the second round, with no reader anywhere, is then the
/// post-mix effect's refusal.
#[test]
fn a_proof_in_the_first_round_makes_a_silence_of_the_second_a_refusal() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    steam(None);
    let steam_before = read(STEAM);
    let mut system = Recorder::new()
        .refusing(STEAM, Slot::Mfx)
        .unseen_in(STEAM, Slot::Gfx);
    ok(&mut system, &install_on(&[MIC, STEAM]));
    assert_eq!(read(STEAM), steam_before, "put back as it was");
    let status = read_status().unwrap();
    assert_eq!(status.refused, [reported(STEAM)]);
    assert_eq!(status.endpoints, [reported(MIC)]);
}

/// Unseen where it cannot move (a manufacturer's post-mix effect): it
/// stays where it is, silent, after one restart and one check.
#[test]
fn an_unseen_microphone_that_cannot_move_stays_where_it_is_silent() {
    let _hklm = Hklm::new();
    endpoint(
        &guid(STEAM),
        Some(&[(GFX, Value::sz(VENDOR))]),
        &[(DRIVER_CONFIGURATION, Value::sz(STEAM_DRIVER))],
    );
    let mut system = Recorder::new().finding(STEAM, Check::Unseen);
    assert_eq!(execute(&mut system, &install(STEAM)), Exit::NotLoaded);
    assert!(carried(STEAM));
    assert_eq!(read(STEAM).gfx, Some(Value::sz(VENDOR)), "never replaced");
    assert_eq!(system.restarts(), ["restart_engine"]);
    assert_eq!(system.checked(), [guid(STEAM)]);
    let status = read_status().unwrap();
    assert_eq!(status.silent, [reported(STEAM)]);
    assert!(status.unchecked.is_empty() && status.refused.is_empty());
}

/// P2-1 of the second review of 2026-12-11: a lone microphone, no other
/// equipped one to show the APO loads, silent in both places. It stays
/// equipped, silent, apart from the unchecked ones; a repair tries it once
/// more, and after that nothing calls for another one while its driver
/// stays the same. A new driver, and it is unchecked again.
#[test]
fn a_lone_silent_microphone_is_tried_once_more_then_left_alone() {
    let _hklm = Hklm::new();
    steam(None);
    let silent = || {
        Recorder::same_dll()
            .unseen_in(STEAM, Slot::Mfx)
            .unseen_in(STEAM, Slot::Gfx)
    };
    let mut first = silent();
    assert_eq!(execute(&mut first, &install(STEAM)), Exit::NotLoaded);
    assert_eq!(first.witnessed, [Vec::<String>::new(), Vec::new()]);
    let status = read_status().unwrap();
    assert_eq!(status.silent, [reported(STEAM)]);
    assert!(status.silent_again.is_empty() && status.unchecked.is_empty());
    let mut repair = silent();
    assert_eq!(execute(&mut repair, &Command::Repair), Exit::NotLoaded);
    assert_eq!(repair.restarts(), ["restart_engine", "restart_engine"]);
    let status = read_status().unwrap();
    assert_eq!(status.silent_again, [reported(STEAM)], "{status:?}");
    assert!(status.silent.is_empty() && status.unchecked.is_empty());
    let mut more = silent();
    assert_eq!(execute(&mut more, &Command::Repair), Exit::NotLoaded);
    assert_eq!(read_status().unwrap().silent_again, [reported(STEAM)]);
    assert!(carried(STEAM), "still equipped");
    endpoint(
        &guid(STEAM),
        None,
        &[(
            DRIVER_CONFIGURATION,
            Value::sz("oem52.inf:0:Steam.NT:9.0.0.0:ROOT\\Steam"),
        )],
    );
    let status = read_status().unwrap();
    assert_eq!(status.unchecked, [reported(STEAM)], "{status:?}");
    assert!(status.silent.is_empty() && status.silent_again.is_empty());
    // Once it runs, the silences are forgotten.
    ok(&mut Recorder::same_dll(), &Command::Repair);
    let status = read_status().unwrap();
    assert!(status.unchecked.is_empty() && status.silent.is_empty());
    assert!(status.silent_again.is_empty());
}

/// P2-1 of the second review: the equipped microphones the APO was seen
/// running on, under their driver now, are opened beside the ones checked
/// as witnesses. One that runs shows the APO loads: a silence is then a
/// refusal. A microphone not checked is no witness.
#[test]
fn the_microphones_seen_running_witness_the_check() {
    let _hklm = Hklm::new();
    bare(HEADSET);
    bare(WEBCAM);
    steam(None);
    installed_on(&[HEADSET]);
    ok(
        &mut Recorder::same_dll().finding(WEBCAM, Check::Unchecked("x".to_owned())),
        &install_on(&[HEADSET, WEBCAM]),
    );
    let mut system = Recorder::same_dll()
        .finding(STEAM, Check::Unseen)
        .finding(WEBCAM, Check::Unchecked("x".to_owned()))
        .with_witnesses_running();
    ok(&mut system, &install_on(&[HEADSET, WEBCAM, STEAM]));
    assert_eq!(
        system.checked()[0],
        format!("{} {}", guid(WEBCAM), guid(STEAM))
    );
    assert_eq!(
        system.witnessed[0],
        [guid(HEADSET)],
        "only the one seen running"
    );
    assert!(!carried(STEAM), "refused, put back");
    let status = read_status().unwrap();
    assert_eq!(status.refused, [reported(STEAM)]);
    assert!(status.silent.is_empty());
}

/// A silent microphone found running forgets its silences: equipped
/// again later under the same driver, a silence would otherwise count as
/// the second one, with no « Réparer ».
#[test]
fn a_microphone_that_runs_forgets_its_silences() {
    let _hklm = Hklm::new();
    steam(None);
    let mut silent = Recorder::same_dll()
        .unseen_in(STEAM, Slot::Mfx)
        .unseen_in(STEAM, Slot::Gfx);
    assert_eq!(execute(&mut silent, &install(STEAM)), Exit::NotLoaded);
    assert_eq!(registry::silences(&guid(STEAM)).unwrap(), 1);
    ok(&mut Recorder::same_dll(), &Command::Repair);
    assert_eq!(registry::silences(&guid(STEAM)).unwrap(), 0);
}

/// A silent microphone later refused (a witness proved the APO loads)
/// forgets its silences: ticked again under the same driver, it would
/// otherwise start out silent again, with no « Réparer ».
#[test]
fn a_refusal_forgets_the_silences() {
    let _hklm = Hklm::new();
    bare(HEADSET);
    steam(None);
    installed_on(&[HEADSET]);
    // The headset, its witness, shows nothing this time (unplugged).
    let mut first = Recorder::same_dll()
        .unseen_in(STEAM, Slot::Mfx)
        .unseen_in(STEAM, Slot::Gfx);
    let both = install_on(&[HEADSET, STEAM]);
    assert_eq!(execute(&mut first, &both), Exit::NotLoaded);
    assert_eq!(first.witnessed[0], [guid(HEADSET)]);
    assert_eq!(registry::silences(&guid(STEAM)).unwrap(), 1);
    let mut witnessed = Recorder::same_dll()
        .finding(STEAM, Check::Unseen)
        .with_witnesses_running();
    ok(&mut witnessed, &install_on(&[HEADSET, STEAM]));
    assert_eq!(read_status().unwrap().refused, [reported(STEAM)]);
    assert_eq!(registry::silences(&guid(STEAM)).unwrap(), 0);
}

/// P3.1 of the second review: a microphone silent in the first round with
/// no proof yet, that could not move, is refused once the second round
/// proves the APO loads (another one runs in the post-mix effect); the
/// command does not say the APO ran nowhere.
#[test]
fn a_proof_in_the_second_round_refuses_the_silences_of_the_first() {
    let _hklm = Hklm::new();
    steam(None);
    webcam_behind_its_maker();
    let webcam_before = read(WEBCAM);
    let mut system = Recorder::new()
        .unseen_in(STEAM, Slot::Mfx)
        .unseen_in(WEBCAM, Slot::Mfx);
    ok(&mut system, &install_on(&[STEAM, WEBCAM]));
    assert_eq!(slot_of(&read(STEAM), APO_CLSID), Some(Slot::Gfx));
    assert_eq!(read(WEBCAM), webcam_before, "put back as it was");
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(STEAM)]);
    assert_eq!(status.refused, [reported(WEBCAM)]);
    assert!(status.silent.is_empty() && status.unchecked.is_empty());
    assert!(status.last_failure.is_none());
    // The webcam's enhancements went back off: its streams change, one
    // more restart, after the last check.
    assert_eq!(system.restarts().len(), 3, "{:?}", system.calls);
    let last = |what: &str| system.calls.iter().rposition(|call| call.starts_with(what));
    assert!(last("restart") > last("check"), "{:?}", system.calls);
}

/// The webcam: its post-mix effect is the manufacturer's, the APO cannot
/// move there; its enhancements were off.
fn webcam_behind_its_maker() {
    endpoint(
        &guid(WEBCAM),
        Some(&[(GFX, Value::sz(VENDOR))]),
        &[
            (
                DRIVER_CONFIGURATION,
                Value::sz("usbvideo.inf:0:Cam.NT:1.0.0.0"),
            ),
            (DISABLE_SYSFX, Value::dword(1)),
        ],
    );
}

/// P3.1 of the third review of 2026-12-11: Steam's microphone, its
/// enhancements off, silent in the composite list then refused in the
/// post-mix effect, which proves the APO loads; the webcam silent in the
/// first round, where it could not move. Both go back as they were, their
/// enhancements off again, with one restart after the second round: three
/// cuts in all, as for a single microphone.
#[test]
fn a_proof_in_the_second_round_restarts_the_engine_three_times_at_most() {
    let _hklm = Hklm::new();
    steam(Some(1));
    webcam_behind_its_maker();
    let steam_before = read(STEAM);
    let webcam_before = read(WEBCAM);
    let mut system = Recorder::new()
        .unseen_in(STEAM, Slot::Mfx)
        .refusing(STEAM, Slot::Gfx)
        .unseen_in(WEBCAM, Slot::Mfx);
    ok(&mut system, &install_on(&[STEAM, WEBCAM]));
    assert_eq!(read(STEAM), steam_before, "put back as it was");
    assert_eq!(read(WEBCAM), webcam_before, "put back as it was");
    let mut refused = read_status().unwrap().refused;
    refused.sort();
    let mut both = vec![reported(STEAM), reported(WEBCAM)];
    both.sort();
    assert_eq!(refused, both);
    assert_eq!(system.restarts().len(), 3, "{:?}", system.calls);
    let last = |what: &str| system.calls.iter().rposition(|call| call.starts_with(what));
    assert!(last("restart") > last("check"), "{:?}", system.calls);
}

/// P3.3 of the review of 2026-12-11: the APO seen running is tied to the
/// driver it ran under; a new driver, and the microphone is checked again.
#[test]
fn a_check_lasts_while_the_driver_stays_the_same() {
    let _hklm = Hklm::new();
    steam(None);
    installed_on(&[STEAM]);
    let mut same = Recorder::same_dll();
    ok(&mut same, &install(STEAM));
    assert!(same.checked().is_empty(), "{:?}", same.calls);
    assert!(read_status().unwrap().unchecked.is_empty());
    endpoint(
        &guid(STEAM),
        None,
        &[(
            DRIVER_CONFIGURATION,
            Value::sz("oem52.inf:0:Steam.NT:9.0.0.0:ROOT\\Steam"),
        )],
    );
    assert!(carried(STEAM), "the effects are still there");
    assert_eq!(read_status().unwrap().unchecked, [reported(STEAM)]);
    let mut again = Recorder::same_dll();
    ok(&mut again, &install(STEAM));
    assert_eq!(again.checked(), [guid(STEAM)]);
    assert!(read_status().unwrap().unchecked.is_empty());
}

/// The post-mix place learned under one driver is learned again under
/// another: the composite list is tried first.
#[test]
fn a_learned_post_mix_place_lapses_with_the_driver() {
    let _hklm = Hklm::new();
    steam(None);
    bare(HEADSET);
    ok(
        &mut Recorder::new().refusing(STEAM, Slot::Mfx),
        &install_on(&[HEADSET, STEAM]),
    );
    assert_eq!(registry::read_slot(&guid(STEAM)).unwrap(), Some(Slot::Gfx));
    ok(&mut Recorder::same_dll(), &install(HEADSET));
    endpoint(
        &guid(STEAM),
        None,
        &[(
            DRIVER_CONFIGURATION,
            Value::sz("oem52.inf:0:Steam.NT:9.0.0.0:ROOT\\Steam"),
        )],
    );
    assert_eq!(registry::read_slot(&guid(STEAM)).unwrap(), None);
    let mut again = Recorder::same_dll();
    ok(&mut again, &install_on(&[HEADSET, STEAM]));
    assert_eq!(slot_of(&read(STEAM), APO_CLSID), Some(Slot::Mfx));
    assert_eq!(again.checked(), [guid(STEAM)]);
}

/// P3.3 of the review of 2026-12-11: a refusal with no driver to tie it
/// to cannot last. It is reported to be tried again, and ticking the
/// microphone tries it.
#[test]
fn a_refusal_without_a_driver_does_not_last() {
    let _hklm = Hklm::new();
    bare(STEAM);
    assert_eq!(registry::driver_of(&guid(STEAM)).unwrap(), None);
    ok(
        &mut Recorder::new().finding(STEAM, Check::Refused),
        &install(STEAM),
    );
    assert!(!carried(STEAM), "put back as it was");
    let status = read_status().unwrap();
    assert!(status.refused.is_empty(), "not a lasting refusal");
    assert_eq!(status.refused_retry, [reported(STEAM)]);
    // Ticked again and not opened: equipped, unchecked, no refusal.
    let unopened = Check::Unchecked("not opened".to_owned());
    ok(
        &mut Recorder::same_dll().finding(STEAM, unopened),
        &install(STEAM),
    );
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(STEAM)]);
    assert_eq!(status.unchecked, [reported(STEAM)]);
    assert!(
        status.refused_retry.is_empty() && status.refused.is_empty(),
        "{status:?}"
    );
    let mut again = Recorder::same_dll();
    ok(&mut again, &install(STEAM));
    assert_eq!(again.checked(), [guid(STEAM)]);
    let status = read_status().unwrap();
    assert_eq!(status.endpoints, [reported(STEAM)]);
    assert!(status.refused_retry.is_empty() && status.unchecked.is_empty());
}

/// The APO takes no slot of the section while the switch is off: nothing
/// would show, and nothing may be refused for it.
#[test]
fn nothing_is_checked_while_the_component_is_disabled() {
    let _hklm = Hklm::new();
    steam(None);
    bare(HEADSET);
    installed_on(&[HEADSET]);
    registry::write_ours(&[(VALUE_DISABLED, dword(1))]).unwrap();
    let mut system = Recorder::same_dll().finding(STEAM, Check::Refused);
    ok(&mut system, &install_on(&[HEADSET, STEAM]));
    assert!(system.checked().is_empty());
    assert!(carried(STEAM));
    assert_eq!(read_status().unwrap().unchecked, [reported(STEAM)]);
    assert!(system.logged("disabled"), "{:?}", system.logs);
}

/// A refused microphone whose enhancements were off had them turned on by
/// the installation, and the restart built its streams so: putting them
/// back off takes one more restart, in that case only.
#[test]
fn putting_back_enhancements_switched_off_restarts_once_more() {
    let _hklm = Hklm::new();
    endpoint(
        &guid(STEAM),
        Some(&[(GFX, Value::sz(VENDOR))]),
        &[(DISABLE_SYSFX, Value::dword(1))],
    );
    let before = read(STEAM);
    let mut system = Recorder::new().finding(STEAM, Check::Refused);
    ok(&mut system, &install(STEAM));
    assert_eq!(read(STEAM), before);
    assert_eq!(system.restarts(), ["restart_engine", "restart_engine"]);
    let last = system
        .calls
        .iter()
        .rposition(|c| c == "restart_engine")
        .unwrap();
    let check = system
        .calls
        .iter()
        .position(|c| c.starts_with("check "))
        .unwrap();
    assert!(check < last, "{:?}", system.calls);
}

/// Both places refused with enhancements off: the move, then putting them
/// back off; never more than three cuts.
#[test]
fn a_microphone_refused_in_both_places_with_enhancements_off_restarts_three_times() {
    let _hklm = Hklm::new();
    steam(Some(1));
    let before = read(STEAM);
    let mut system = Recorder::new().finding(STEAM, Check::Refused);
    ok(&mut system, &install(STEAM));
    assert_eq!(read(STEAM), before);
    assert_eq!(system.restarts().len(), 3, "{:?}", system.calls);
    assert_eq!(system.checked(), [guid(STEAM), guid(STEAM)]);
}

#[test]
fn uninstall_forgets_the_refusals_and_the_places() {
    let _hklm = Hklm::new();
    steam(None);
    bare(HEADSET);
    ok(
        &mut Recorder::new()
            .finding(STEAM, Check::Refused)
            .refusing(HEADSET, Slot::Mfx),
        &install_on(&[HEADSET, STEAM]),
    );
    assert_eq!(
        registry::read_slot(&guid(HEADSET)).unwrap(),
        Some(Slot::Gfx)
    );
    ok(&mut Recorder::new(), &Command::Uninstall);
    assert!(registry::read_refusals().unwrap().is_empty());
    assert!(read_status().unwrap().refused.is_empty());
    assert_eq!(registry::read_slot(&guid(HEADSET)).unwrap(), None);
}

/// « Tout retirer » leaves nothing of ours: the silences counted go with
/// the installation record.
#[test]
fn uninstall_forgets_the_silences() {
    let _hklm = Hklm::new();
    steam(None);
    let mut silent = Recorder::new()
        .unseen_in(STEAM, Slot::Mfx)
        .unseen_in(STEAM, Slot::Gfx);
    assert_eq!(execute(&mut silent, &install(STEAM)), Exit::NotLoaded);
    assert_eq!(registry::silences(&guid(STEAM)).unwrap(), 1);
    ok(&mut Recorder::new(), &Command::Uninstall);
    assert_eq!(registry::silences(&guid(STEAM)).unwrap(), 0);
}

/// The board shows what the elevated helper is doing: applying from the
/// start, checking once the engine restarted, done at the end, whatever
/// the outcome.
#[test]
fn the_progress_follows_the_command_and_ends_with_it() {
    let _hklm = Hklm::new();
    vendor_mic(MIC);
    let system = installed_on(&[MIC]);
    assert_eq!(system.phases, ["applying", "checking", "done"]);
    let mut unchanged = Recorder::same_dll();
    ok(&mut unchanged, &install(MIC));
    assert_eq!(unchanged.phases, ["applying", "done"], "nothing to check");
    let mut failed = Recorder::new();
    assert_eq!(execute(&mut failed, &install(HEADSET)), Exit::BadEndpoint);
    assert_eq!(failed.phases, ["applying", "done"]);
    let mut uninstall = Recorder::new();
    ok(&mut uninstall, &Command::Uninstall);
    assert_eq!(uninstall.phases, ["applying", "done"]);
    let mut status = Recorder::new();
    execute(&mut status, &Command::Status);
    assert!(
        status.phases.is_empty(),
        "status runs unelevated, beside a run"
    );
}
