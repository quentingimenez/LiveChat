//! The commands, applied to this PC (Windows).
//!
//! The registry is used directly (the tests redirect HKLM, `fake::Hklm`);
//! files, services and the log go through `System`, so the tests check what
//! each command asks of them without elevation or an audio restart.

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
use lc_mic_setup::cli::{Command, EndpointId, Exit};
use lc_mic_setup::plan::{self, Backup};
use lc_mic_setup::status::{self, unix_now, LastFailure, Status};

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
}

/// This PC.
struct Machine;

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
}

pub fn run(command: &Command) -> Exit {
    if command.needs_admin() {
        if let Err(message) = registry::enable_privileges() {
            eprintln!("{message}");
            return Exit::NotElevated;
        }
    }
    execute(&mut Machine, command)
}

/// Runs `command` once the privileges it needs are held.
fn execute(system: &mut impl System, command: &Command) -> Exit {
    let result = match command {
        Command::Status => return status(),
        Command::Install { endpoints, sid } => install(system, endpoints, sid),
        Command::Uninstall => uninstall(system),
        Command::Repair => repair(system),
        Command::Disable => set_disabled(system, true),
        Command::Enable => set_disabled(system, false),
    };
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
    for endpoint in endpoints {
        let current = registry::read_endpoint(&endpoint.guid).map_err(fail(Exit::Registry))?;
        let previous = backups
            .iter()
            .find(|(guid, _)| *guid == endpoint.guid)
            .and_then(|(_, text)| text.as_deref())
            .and_then(Backup::from_text);
        let (target, backup) = plan::install(&current, APO_CLSID, previous.as_ref());
        // The backup is stored before the endpoint changes: an interrupted
        // installation can always be undone.
        registry::write_backup(&endpoint.guid, &backup.to_text()).map_err(fail(Exit::Registry))?;
        registry::write_endpoint(&endpoint.guid, &current, &target)
            .map_err(fail(Exit::Registry))?;
        changed |= current != target;
    }

    if changed || reload {
        restart(system)?;
    }
    for note in system.delete_dlls(Some(&dll)) {
        system.log(&note);
    }
    system.log(&format!(
        "installed {} (new DLL={new_dll}, endpoints changed={changed})",
        dll.display()
    ));
    Ok(())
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
        lost,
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
