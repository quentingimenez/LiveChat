//! The commands, applied to this PC (Windows).
//!
//! The registry is used directly (the tests redirect HKLM, `fake::Hklm`);
//! files, services and the log go through `System`, so the tests check what
//! each command asks of them without elevation or an audio restart.

mod check;
#[cfg(test)]
mod fake;
mod files;
mod registry;
mod services;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use lc_mic_ring::install::{
    APO_CLSID, APO_VERSION, VALUE_APO_VERSION, VALUE_DISABLED, VALUE_DLL_PATH, VALUE_USER_SID,
};
use lc_mic_setup::check::Check;
use lc_mic_setup::cli::{Command, EndpointId, Exit};
use lc_mic_setup::plan::{self, Backup, Slot};
use lc_mic_setup::status::{self, unix_now, LastFailure, Phase, Progress, Status};

use registry::{dword, sz, Res};

/// Shown in the sound control panel's effect list and the registration.
const FRIENDLY_NAME: &str = "LiveChat Mic APO";

struct Failure {
    exit: Exit,
    message: String,
}

type Step<T> = Result<T, Failure>;

fn fail(exit: Exit) -> impl Fn(String) -> Failure {
    move |message| Failure { exit, message }
}

/// What the commands do besides the registry.
trait System {
    /// Creates the log folder with its ACL.
    fn prepare_data_dir(&mut self) -> Res<()>;
    /// Copies the bundled DLL into Program Files: its path and whether it
    /// is new; an error says whether the bundled DLL is missing.
    fn install_dll(&mut self) -> Result<(PathBuf, bool), (bool, String)>;
    /// Deletes every installed DLL but `keep`; returns notes for the log.
    fn delete_dlls(&mut self, keep: Option<&Path>) -> Vec<String>;
    fn remove_data_dir(&mut self);
    /// Restarts Audiosrv, never the endpoint builder: audiodg builds every
    /// stream again with the microphones' effects as they are now, and
    /// loads a new DLL.
    fn restart_engine(&mut self) -> Res<Vec<String>>;
    fn log(&mut self, message: &str);
    /// Tells the overlay what the command is doing (`None`: it is done).
    fn progress(&mut self, phase: Option<Phase>);
    /// Opens each of `endpoints` and watches the APO's section for a
    /// reader of it (`lc_mic_setup::check`): one answer each, in order.
    /// `witnesses` are opened beside them, never judged: their readers
    /// show the APO loads.
    fn check(&mut self, endpoints: &[EndpointId], witnesses: &[EndpointId]) -> Vec<Check>;
}

/// This PC.
struct Machine {
    /// When the command started (`Progress::at`).
    started: u64,
}

impl System for Machine {
    fn prepare_data_dir(&mut self) -> Res<()> {
        files::prepare_data_dir(&files::data_dir()?)
    }

    fn install_dll(&mut self) -> Result<(PathBuf, bool), (bool, String)> {
        let exe = std::env::current_exe().map_err(|e| (false, e.to_string()))?;
        let dir = files::dll_dir().map_err(|e| (false, e))?;
        files::copy_dll(&exe.with_file_name(files::DLL_NAME), &dir)
    }

    fn delete_dlls(&mut self, keep: Option<&Path>) -> Vec<String> {
        files::dll_dir()
            .map(|dir| files::delete_dlls(&dir, keep))
            .unwrap_or_default()
    }

    fn remove_data_dir(&mut self) {
        if let Ok(dir) = files::data_dir() {
            files::remove_dir_and_parent(&dir);
        }
    }

    fn restart_engine(&mut self) -> Res<Vec<String>> {
        services::restart_engine(&mut services::Scm::open()?)
    }

    fn log(&mut self, message: &str) {
        files::log(message);
    }

    fn progress(&mut self, phase: Option<Phase>) {
        let progress = phase.map(|phase| Progress {
            at: self.started,
            phase,
        });
        if let Err(message) = registry::write_progress(progress.as_ref()) {
            files::log(&format!("progress not recorded: {message}"));
        }
    }

    fn check(&mut self, endpoints: &[EndpointId], witnesses: &[EndpointId]) -> Vec<Check> {
        check::check(endpoints, witnesses)
    }
}

pub fn run(command: &Command) -> Exit {
    if command.needs_admin() {
        if let Err(message) = registry::enable_privileges() {
            eprintln!("{message}");
            return Exit::NotElevated;
        }
    }
    execute(
        &mut Machine {
            started: unix_now(),
        },
        command,
    )
}

/// Runs `command` once the privileges it needs are held.
fn execute(system: &mut impl System, command: &Command) -> Exit {
    if *command == Command::Status {
        return status();
    }
    system.progress(Some(Phase::Applying));
    let result = match command {
        Command::Status => Ok(()),
        Command::Install { endpoints, sid } => install(system, endpoints, sid),
        Command::Uninstall => uninstall(system),
        Command::Repair => repair(system),
        Command::Disable => set_disabled(system, true),
        Command::Enable => set_disabled(system, false),
    };
    system.progress(None);
    // The overlay runs the command elevated and sees only its exit code:
    // the failure goes where `status` reads it, until a command succeeds.
    // « Nothing installed » is an answer, not a failure.
    let recorded = match &result {
        Ok(()) => registry::clear_failure(),
        Err(failure) if failure.exit == Exit::NotInstalled => Ok(()),
        Err(failure) => registry::write_failure(&LastFailure::new(
            unix_now(),
            &format!("{:?}: {}", failure.exit, failure.message),
        )),
    };
    if let Err(message) = recorded {
        system.log(&format!("last failure not recorded: {message}"));
    }
    match result {
        Ok(()) => Exit::Ok,
        Err(failure) => {
            system.log(&format!("failed ({:?}): {}", failure.exit, failure.message));
            failure.exit
        }
    }
}

/// The `{guid}` of every capture endpoint that carries the APO, read from
/// the endpoints themselves.
fn equipped() -> Res<Vec<String>> {
    let mut guids = Vec::new();
    for guid in registry::capture_endpoints()? {
        if plan::carries(&registry::read_endpoint(&guid)?, APO_CLSID) {
            guids.push(guid);
        }
    }
    Ok(guids)
}

/// The microphones of ours, each once with its backup text: the ones with
/// a backup, then the ones that carry the APO without one.
fn ours(
    equipped: &[String],
    backups: &[(String, Option<String>)],
) -> Vec<(String, Option<String>)> {
    let mut all: Vec<(String, Option<String>)> = backups.to_vec();
    for guid in equipped {
        if !all.iter().any(|(known, _)| known == guid) {
            all.push((guid.clone(), None));
        }
    }
    all
}

/// Takes the APO off `guid`: back to its backup, or only our class out of
/// the list without a usable one. True when a value changed.
fn put_back(system: &mut impl System, guid: &str, backup: Option<&str>) -> Step<bool> {
    let changed = if registry::endpoint_exists(guid).map_err(fail(Exit::Registry))? {
        let current = registry::read_endpoint(guid).map_err(fail(Exit::Registry))?;
        let backup = backup.and_then(Backup::from_text);
        let target = match &backup {
            Some(backup) => plan::uninstall(&current, backup, APO_CLSID),
            None => plan::remove_leftover(&current, APO_CLSID),
        };
        registry::write_endpoint(guid, &current, &target).map_err(fail(Exit::Registry))?;
        system.log(&format!(
            "endpoint {guid} put back (backup={}, changed={})",
            backup.is_some(),
            current != target
        ));
        current != target
    } else {
        system.log(&format!("endpoint {guid} is gone: nothing to put back"));
        false
    };
    registry::delete_backup(guid).map_err(fail(Exit::Registry))?;
    Ok(changed)
}

/// Restarts the audio engine; its notes go to the log.
fn restart(system: &mut impl System) -> Step<()> {
    let notes = system.restart_engine().map_err(fail(Exit::Services))?;
    system.log(&notes.join("; "));
    Ok(())
}

/// Sets the APO on exactly `endpoints`, for `sid`, and puts every other
/// microphone of ours back, with one audio restart for it all.
fn install(system: &mut impl System, endpoints: &[EndpointId], sid: &str) -> Step<()> {
    for endpoint in endpoints {
        if !registry::endpoint_exists(&endpoint.guid).map_err(fail(Exit::Registry))? {
            return Err(fail(Exit::BadEndpoint)(format!(
                "no capture endpoint {}",
                endpoint.id
            )));
        }
    }
    system.prepare_data_dir().map_err(fail(Exit::Files))?;
    let ids: Vec<&str> = endpoints.iter().map(|e| e.id.as_str()).collect();
    system.log(&format!(
        "install v{APO_VERSION} on {} for {sid}",
        ids.join(", ")
    ));
    let (dll, new_dll) = system.install_dll().map_err(|(missing, message)| Failure {
        exit: if missing {
            Exit::MissingDll
        } else {
            Exit::Files
        },
        message,
    })?;
    let dll_text = dll.to_string_lossy().into_owned();
    let installed = registry::read_ours().map_err(fail(Exit::Registry))?;
    let disabled = installed.as_ref().is_some_and(|i| i.disabled);
    // audiodg picks up a new DLL, or a class registered again (repair),
    // only when the engine restarts.
    let reload = new_dll
        || !registry::com_registered().map_err(fail(Exit::Registry))?
        || installed.as_ref().and_then(|i| i.dll.as_deref()) != Some(dll_text.as_str());

    // The record comes first: the APO reads the user's SID when a stream
    // starts, and uninstall finds it whatever fails next.
    registry::write_ours(&[
        (VALUE_USER_SID, sz(sid)),
        (VALUE_DLL_PATH, sz(&dll_text)),
        (VALUE_APO_VERSION, dword(APO_VERSION)),
    ])
    .map_err(fail(Exit::Registry))?;
    registry::register_com(&dll_text, FRIENDLY_NAME).map_err(fail(Exit::Registry))?;

    let backups = registry::read_backups().map_err(fail(Exit::Registry))?;
    let equipped = equipped().map_err(fail(Exit::Registry))?;
    let mut changed = false;
    for (guid, backup) in ours(&equipped, &backups) {
        if !endpoints.iter().any(|e| e.guid == guid) {
            changed |= put_back(system, &guid, backup.as_deref())?;
        }
    }
    // The microphones to check: the ones this run writes, and the ones the
    // APO was never seen running on. The others, seen running under their
    // driver now, witness the check: their readers show the APO loads.
    let mut to_check = Vec::new();
    let mut witnesses = Vec::new();
    for endpoint in endpoints {
        let guid = &endpoint.guid;
        let current = registry::read_endpoint(guid).map_err(fail(Exit::Registry))?;
        let learned = registry::read_slot(guid).map_err(fail(Exit::Registry))?;
        // Where it is already, so never in both places.
        let slot = plan::slot_for(&current, APO_CLSID, learned);
        let previous = backup_of(&backups, guid);
        let previous = previous.as_deref().and_then(Backup::from_text);
        let written = equip(guid, &current, slot, previous.as_ref())?;
        changed |= written;
        if written || !registry::is_checked(guid).map_err(fail(Exit::Registry))? {
            to_check.push(endpoint.clone());
        } else {
            witnesses.push(endpoint.clone());
        }
    }

    // A check judges the streams a restart of this command built: one that
    // failed earlier left the streams of before, which may well not run
    // values written since.
    let checking = !to_check.is_empty() && !disabled;
    if changed || reload || checking {
        restart(system)?;
    }
    let silent = check(system, &to_check, &witnesses, disabled)?;
    for note in system.delete_dlls(Some(&dll)) {
        system.log(&note);
    }
    system.log(&format!(
        "installed {} (new DLL={new_dll}, endpoints changed={changed})",
        dll.display()
    ));
    if silent.is_empty() {
        Ok(())
    } else {
        Err(fail(Exit::NotLoaded)(format!(
            "no reader of the APO showed anywhere: {} left equipped, silent",
            silent.join(", ")
        )))
    }
}

/// The backup text kept for `guid` among `backups`.
fn backup_of(backups: &[(String, Option<String>)], guid: &str) -> Option<String> {
    backups
        .iter()
        .find(|(known, _)| known == guid)
        .and_then(|(_, text)| text.clone())
}

/// Installs the APO on `guid` (its values `current`) in `slot`, the backup
/// stored first: an interrupted installation can always be undone. True
/// when a value changed; the APO is then no longer known to run there.
fn equip(
    guid: &str,
    current: &plan::Endpoint,
    slot: Slot,
    previous: Option<&Backup>,
) -> Step<bool> {
    let (target, backup) = plan::install_in(current, APO_CLSID, previous, slot);
    registry::write_backup(guid, &backup.to_text()).map_err(fail(Exit::Registry))?;
    registry::write_endpoint(guid, current, &target).map_err(fail(Exit::Registry))?;
    let changed = *current != target;
    if changed {
        registry::set_checked(guid, false).map_err(fail(Exit::Registry))?;
    }
    Ok(changed)
}

/// Puts `guid` back as it was and refuses it while its driver stays the
/// same: Windows runs no effect of ours on it. True when its enhancements
/// went back off (the streams the restart built had them on).
fn refuse(system: &mut impl System, guid: &str, backup: Option<&str>) -> Step<bool> {
    let before = registry::read_endpoint(guid).map_err(fail(Exit::Registry))?;
    put_back(system, guid, backup)?;
    let after = registry::read_endpoint(guid).map_err(fail(Exit::Registry))?;
    let driver = registry::driver_of(guid).map_err(fail(Exit::Registry))?;
    registry::write_refusal(guid, driver.as_deref()).map_err(fail(Exit::Registry))?;
    registry::write_slot(guid, Slot::Mfx).map_err(fail(Exit::Registry))?;
    registry::delete_silence(guid).map_err(fail(Exit::Registry))?;
    system.log(&format!(
        "endpoint {guid} refused: Windows runs no effect on it (driver {})",
        driver.as_deref().unwrap_or("unknown")
    ));
    Ok(after.disable_sysfx != before.disable_sysfx)
}

/// Checks that the APO runs on each microphone of `endpoints`, the engine
/// restarted since they were written. One that runs is no longer refused,
/// and keeps its place for the next time. One Windows runs no effect on in
/// the composite list gets the post-mix effect instead, when free, with
/// one more restart and check for all of those; one that runs in neither
/// is put back as it was and refused while its driver stays the same.
/// A silence is a refusal only once the APO is proven to run on this PC
/// (`Check::Refused`, or a reader in either round, `witnesses` included):
/// one unseen (`Check::Unseen`) tries the post-mix effect all the same
/// and, unseen there too, goes back to the place it was equipped in. One
/// unseen where it could not move is refused once the second round
/// proves the APO loads. With no proof at all, the unseen ones stay
/// equipped, silent (`registry::add_silence`): their IDs are returned.
/// Two rounds at most: nothing the second round tries is moved again, so
/// no state of the registry makes the helper restart the engine forever;
/// one restart after each round, for all it changed, so three cuts at
/// most with the one before the first check.
/// Nothing is checked while the component is `disabled`: the APO then
/// takes no slot of the section.
fn check(
    system: &mut impl System,
    endpoints: &[EndpointId],
    witnesses: &[EndpointId],
    disabled: bool,
) -> Step<Vec<String>> {
    if endpoints.is_empty() {
        return Ok(Vec::new());
    }
    if disabled {
        system.log("microphones not checked: the component is disabled");
        return Ok(Vec::new());
    }
    let mut round = endpoints.to_vec();
    // A reader seen in any round proves the DLL loads on this PC: a later
    // silence is then the place's.
    let mut proven = false;
    // Moved to the post-mix effect while nothing proved the APO runs.
    let mut moved_unseen: Vec<String> = Vec::new();
    // Unseen while nothing proved it yet: refused if a later round does.
    let mut unseen = Vec::new();
    for last in [false, true] {
        system.progress(Some(Phase::Checking));
        let checks = system.check(&round, witnesses);
        proven |= checks
            .iter()
            .any(|check| matches!(check, Check::Runs | Check::Refused));
        let backups = registry::read_backups().map_err(fail(Exit::Registry))?;
        let mut again = Vec::new();
        // Putting the enhancements of a microphone back off changes the
        // streams the restart built: one more restart for that too.
        let mut restart_again = false;
        for (endpoint, check) in round.iter().zip(checks) {
            let guid = &endpoint.guid;
            let current = registry::read_endpoint(guid).map_err(fail(Exit::Registry))?;
            let slot = plan::slot_of(&current, APO_CLSID);
            let check = match check {
                Check::Unseen if proven => Check::Refused,
                other => other,
            };
            let unproven = check == Check::Unseen;
            match check {
                Check::Runs => {
                    registry::set_checked(guid, true).map_err(fail(Exit::Registry))?;
                    registry::delete_refusal(guid).map_err(fail(Exit::Registry))?;
                    registry::delete_silence(guid).map_err(fail(Exit::Registry))?;
                    if let Some(slot) = slot {
                        registry::write_slot(guid, slot).map_err(fail(Exit::Registry))?;
                    }
                    system.log(&format!(
                        "endpoint {guid}: the APO runs ({})",
                        slot.map_or("nowhere", Slot::name)
                    ));
                }
                Check::Unchecked(why) => {
                    system.log(&format!("endpoint {guid} not checked: {why}"));
                }
                Check::Refused | Check::Unseen
                    if !last && slot == Some(Slot::Mfx) && plan::gfx_free(&current, APO_CLSID) =>
                {
                    if unproven {
                        moved_unseen.push(guid.clone());
                    }
                    put_back(system, guid, backup_of(&backups, guid).as_deref())?;
                    let restored = registry::read_endpoint(guid).map_err(fail(Exit::Registry))?;
                    equip(guid, &restored, Slot::Gfx, None)?;
                    system.log(&format!(
                        "endpoint {guid}: no effect in the composite list, trying the post-mix effect"
                    ));
                    again.push(endpoint.clone());
                    restart_again = true;
                }
                Check::Refused => {
                    restart_again |= refuse(system, guid, backup_of(&backups, guid).as_deref())?;
                }
                // Nothing proves the APO loads yet: not refused. The
                // composite list it was equipped in is put back.
                Check::Unseen => {
                    if moved_unseen.contains(guid) {
                        put_back(system, guid, backup_of(&backups, guid).as_deref())?;
                        let restored =
                            registry::read_endpoint(guid).map_err(fail(Exit::Registry))?;
                        equip(guid, &restored, Slot::Mfx, None)?;
                    }
                    unseen.push(endpoint.clone());
                }
            }
        }
        // Proven now, the silences of an earlier round, where nothing
        // could move, were their places': refused before the restart of
        // this round, which serves them too.
        if proven {
            for endpoint in unseen.drain(..) {
                restart_again |= refuse(
                    system,
                    &endpoint.guid,
                    backup_of(&backups, &endpoint.guid).as_deref(),
                )?;
            }
        }
        if restart_again {
            system.progress(Some(Phase::Applying));
            restart(system)?;
        }
        if again.is_empty() {
            break;
        }
        round = again;
    }
    // Left here, the silences no round proved to be their places'.
    let mut silent = Vec::new();
    for endpoint in unseen {
        let guid = &endpoint.guid;
        let slot = plan::slot_of(
            &registry::read_endpoint(guid).map_err(fail(Exit::Registry))?,
            APO_CLSID,
        );
        let tries = registry::add_silence(guid).map_err(fail(Exit::Registry))?;
        system.log(&format!(
            "endpoint {guid} silent: no reader of the APO anywhere (left in {}, silence {tries})",
            slot.map_or("nowhere", Slot::name)
        ));
        silent.push(endpoint.id);
    }
    Ok(silent)
}

fn uninstall(system: &mut impl System) -> Step<()> {
    let installed = registry::read_ours().map_err(fail(Exit::Registry))?;
    let registered = registry::com_registered().map_err(fail(Exit::Registry))?;
    let backups = registry::read_backups().map_err(fail(Exit::Registry))?;
    let equipped = equipped().map_err(fail(Exit::Registry))?;
    if installed.is_none() && !registered && equipped.is_empty() && backups.is_empty() {
        let _notes = system.delete_dlls(None);
        // A failure left by an installation that never went through is
        // all the uninstaller came for.
        registry::clear_failure().map_err(fail(Exit::Registry))?;
        return Err(fail(Exit::NotInstalled)(
            "the microphone APO is not installed".to_owned(),
        ));
    }
    system.log("uninstall");
    for (guid, backup) in ours(&equipped, &backups) {
        put_back(system, &guid, backup.as_deref())?;
    }
    registry::unregister_com().map_err(fail(Exit::Registry))?;
    registry::delete_ours().map_err(fail(Exit::Registry))?;
    // audiodg lets go of the DLL when the engine restarts.
    restart(system)?;
    for note in system.delete_dlls(None) {
        system.log(&note);
    }
    system.remove_data_dir();
    eprintln!("uninstalled");
    Ok(())
}

/// The microphones a repair installs on: the ones that carry the APO, and
/// the ones Windows took it from (a backup, the endpoint still there).
fn repair_targets() -> Res<Vec<EndpointId>> {
    let equipped = equipped()?;
    let mut targets = Vec::new();
    for (guid, _) in ours(&equipped, &registry::read_backups()?) {
        if registry::endpoint_exists(&guid)? {
            targets.extend(registry::endpoint_id(&guid));
        }
    }
    targets.sort_by(|a, b| a.guid.cmp(&b.guid));
    Ok(targets)
}

fn repair(system: &mut impl System) -> Step<()> {
    let installed = registry::read_ours()
        .map_err(fail(Exit::Registry))?
        .ok_or_else(|| fail(Exit::NotInstalled)("nothing to repair".to_owned()))?;
    let sid = installed
        .sid
        .ok_or_else(|| fail(Exit::NotInstalled)("no recorded user".to_owned()))?;
    let targets = repair_targets().map_err(fail(Exit::Registry))?;
    if targets.is_empty() {
        return Err(fail(Exit::NotInstalled)(
            "no microphone to repair".to_owned(),
        ));
    }
    install(system, &targets, &sid)
}

/// What `status` reports, read from the registry and the endpoints.
fn read_status() -> Res<Status> {
    let installed = registry::read_ours()?;
    let registered = registry::com_registered()?;
    let equipped = equipped()?;
    let mut lost = Vec::new();
    for (guid, _) in registry::read_backups()? {
        if !equipped.contains(&guid) && registry::endpoint_exists(&guid)? {
            lost.extend(registry::endpoint_id(&guid).map(|id| id.id));
        }
    }
    // A refusal lapses when the driver changes: the microphone may be
    // tried again. Without a driver to tie it to, it cannot last.
    let mut refused = Vec::new();
    let mut refused_retry = Vec::new();
    for (guid, driver) in registry::read_refusals()? {
        if equipped.contains(&guid) || !registry::endpoint_exists(&guid)? {
            continue;
        }
        let list = match driver {
            None => &mut refused_retry,
            Some(driver) if registry::driver_of(&guid)?.as_ref() == Some(&driver) => &mut refused,
            Some(_) => continue,
        };
        list.extend(registry::endpoint_id(&guid).map(|id| id.id));
    }
    let (mut unchecked, mut silent, mut silent_again) = (Vec::new(), Vec::new(), Vec::new());
    for guid in &equipped {
        if registry::is_checked(guid)? {
            continue;
        }
        let list = match registry::silences(guid)? {
            0 => &mut unchecked,
            1 => &mut silent,
            _ => &mut silent_again,
        };
        list.extend(registry::endpoint_id(guid).map(|id| id.id));
    }
    Ok(Status {
        bundled_version: APO_VERSION,
        registered,
        installed: installed.map(|i| status::Installed {
            version: i.version,
            dll: i.dll,
            disabled: i.disabled,
        }),
        endpoints: equipped
            .iter()
            .filter_map(|guid| registry::endpoint_id(guid).map(|id| id.id))
            .collect(),
        unchecked,
        lost,
        refused,
        refused_retry,
        silent,
        silent_again,
        last_failure: registry::read_failure()?,
    })
}

/// The exit code of `status`: `Exit::NotInstalled` when nothing of ours is
/// here (the uninstaller then removes the overlay without a UAC prompt).
fn status_exit(status: &Status) -> Exit {
    if status.present() {
        Exit::Ok
    } else {
        Exit::NotInstalled
    }
}

/// Prints the state (`Status::to_text`).
fn status() -> Exit {
    match read_status() {
        Ok(status) => {
            print!("{}", status.to_text());
            status_exit(&status)
        }
        Err(message) => {
            eprintln!("{message}");
            Exit::Registry
        }
    }
}

fn set_disabled(system: &mut impl System, disabled: bool) -> Step<()> {
    if registry::read_ours()
        .map_err(fail(Exit::Registry))?
        .is_none()
    {
        return Err(fail(Exit::NotInstalled)(
            "the microphone APO is not installed".to_owned(),
        ));
    }
    registry::write_ours(&[(VALUE_DISABLED, dword(u32::from(disabled)))])
        .map_err(fail(Exit::Registry))?;
    system.log(&format!("disabled={disabled}"));
    // Streams read the switch when they start: restart them now.
    restart(system)
}
