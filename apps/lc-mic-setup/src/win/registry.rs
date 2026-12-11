//! Registry reads and writes of the helper: the endpoint values of the plan,
//! the COM and APO registration, and the helper's own key.
//!
//! The endpoint keys belong to the audio service: an administrator writes
//! them only through backup/restore semantics, with `SeBackupPrivilege` and
//! `SeRestorePrivilege` enabled (`enable_privileges`).
#![allow(unsafe_code)]

use lc_mic_ring::install::{
    APO_CLSID, REGISTRY_KEY, VALUE_APO_VERSION, VALUE_DISABLED, VALUE_DLL_PATH, VALUE_USER_SID,
};
use lc_mic_setup::cli::{parse_endpoint, EndpointId};
use lc_mic_setup::plan::{
    Endpoint, Slot, Value, COMPOSITE_MFX, DISABLE_SYSFX, GFX, MFX, MFX_MODES,
};
use lc_mic_setup::status::{LastFailure, Progress, PROGRESS_KEY, VALUE_PROGRESS};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, ERROR_NOT_ALL_ASSIGNED, HANDLE, LUID,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_BACKUP_NAME,
    SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteTreeW, RegDeleteValueW, RegEnumKeyExW,
    RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE,
    KEY_ALL_ACCESS, KEY_READ, REG_OPEN_CREATE_OPTIONS, REG_OPTION_NON_VOLATILE, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_core::{HSTRING, PCWSTR, PWSTR};

/// Capture endpoints of the audio service.
const CAPTURE: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture";

/// What `IMMDevice::GetId` puts before a capture endpoint's `{guid}`.
const CAPTURE_ID_PREFIX: &str = "{0.0.1.00000000}.";

/// Value of a microphone's key under [`backups_path`]: the endpoint's
/// values before the installation (`Backup::to_text`).
pub const VALUE_BACKUP: &str = "Backup";
/// Value of a microphone's key under [`backups_path`] (`REG_DWORD` 1): the
/// APO was seen running on it since its values were last written, under
/// the driver kept beside it ([`VALUE_DRIVER`]).
pub const VALUE_CHECKED: &str = "Checked";

pub type Res<T> = Result<T, String>;

/// Options of a `Mode::Restore` open: backup/restore semantics, which need
/// the privileges only the elevated helper holds. The tests run unelevated
/// against a redirected HKLM (`fake::Hklm`), where plain options reach the
/// same keys; this is the one line they do not run as shipped.
#[cfg(not(test))]
const RESTORE_OPTIONS: REG_OPEN_CREATE_OPTIONS =
    windows::Win32::System::Registry::REG_OPTION_BACKUP_RESTORE;
#[cfg(test)]
const RESTORE_OPTIONS: REG_OPEN_CREATE_OPTIONS = REG_OPTION_NON_VOLATILE;

/// An open key, closed on drop.
pub struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key is open and closed once.
        unsafe {
            let _closed = RegCloseKey(self.0);
        }
    }
}

/// How to open a key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Read,
    /// Create if missing, read and write.
    Write,
    /// Create if missing, with backup/restore semantics (endpoint keys).
    Restore,
}

/// Opens `HKLM\path`; `None` when reading a missing key.
pub fn open(path: &str, mode: Mode) -> Res<Option<Key>> {
    let mut key = HKEY::default();
    let name = HSTRING::from(path);
    // SAFETY: `key` receives the handle; strings live for the call.
    let status = unsafe {
        match mode {
            Mode::Read => RegOpenKeyExW(HKEY_LOCAL_MACHINE, &name, None, KEY_READ, &mut key),
            Mode::Write | Mode::Restore => {
                let options = if mode == Mode::Restore {
                    RESTORE_OPTIONS
                } else {
                    REG_OPTION_NON_VOLATILE
                };
                RegCreateKeyExW(
                    HKEY_LOCAL_MACHINE,
                    &name,
                    None,
                    PCWSTR::null(),
                    options,
                    KEY_ALL_ACCESS,
                    None,
                    &mut key,
                    None,
                )
            }
        }
    };
    if status.is_ok() {
        Ok(Some(Key(key)))
    } else if mode == Mode::Read && status == ERROR_FILE_NOT_FOUND {
        Ok(None)
    } else {
        Err(format!("open HKLM\\{path}: {status:?}"))
    }
}

impl Key {
    pub fn get(&self, name: &str) -> Option<Value> {
        let name = HSTRING::from(name);
        let mut kind = REG_VALUE_TYPE::default();
        let mut len = 0u32;
        // SAFETY: size query, no buffer.
        let sized =
            unsafe { RegQueryValueExW(self.0, &name, None, Some(&mut kind), None, Some(&mut len)) };
        if sized.is_err() {
            return None;
        }
        let mut data = vec![0u8; usize::try_from(len).ok()?];
        // SAFETY: `data` holds `len` writable bytes.
        let read = unsafe {
            RegQueryValueExW(
                self.0,
                &name,
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr()),
                Some(&mut len),
            )
        };
        if read.is_err() {
            return None;
        }
        data.truncate(usize::try_from(len).ok()?);
        Some(Value { kind: kind.0, data })
    }

    pub fn set(&self, name: &str, value: &Value) -> Res<()> {
        // SAFETY: the data slice lives for the call.
        let status = unsafe {
            RegSetValueExW(
                self.0,
                &HSTRING::from(name),
                None,
                REG_VALUE_TYPE(value.kind),
                Some(&value.data),
            )
        };
        status.ok().map_err(|e| format!("set {name}: {e}"))
    }

    pub fn delete(&self, name: &str) -> Res<()> {
        // SAFETY: plain call on an open key.
        let status = unsafe { RegDeleteValueW(self.0, &HSTRING::from(name)) };
        if status.is_ok() || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("delete {name}: {status:?}"))
        }
    }

    /// Sets `value`, or deletes the value for `None`.
    pub fn put(&self, name: &str, value: Option<&Value>) -> Res<()> {
        match value {
            Some(value) => self.set(name, value),
            None => self.delete(name),
        }
    }

    /// Names of every value of the key.
    pub fn names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for index in 0u32.. {
            let mut name = [0u16; 512];
            let mut len = u32::try_from(name.len()).unwrap_or(0);
            // SAFETY: `name` holds `len` UTF-16 units; data is not read.
            let status = unsafe {
                RegEnumValueW(
                    self.0,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if status.is_err() {
                break;
            }
            let len = usize::try_from(len).unwrap_or(0).min(name.len());
            out.push(String::from_utf16_lossy(
                name.get(..len).unwrap_or_default(),
            ));
        }
        out
    }

    /// Names of every subkey of the key.
    pub fn subkeys(&self) -> Vec<String> {
        let mut out = Vec::new();
        for index in 0u32.. {
            // Key names stop at 255 characters.
            let mut name = [0u16; 256];
            let mut len = u32::try_from(name.len()).unwrap_or(0);
            // SAFETY: `name` holds `len` UTF-16 units; the class and the
            // time are not read.
            let status = unsafe {
                RegEnumKeyExW(
                    self.0,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if status.is_err() {
                break;
            }
            let len = usize::try_from(len).unwrap_or(0).min(name.len());
            out.push(String::from_utf16_lossy(
                name.get(..len).unwrap_or_default(),
            ));
        }
        out
    }

    pub fn get_sz(&self, name: &str) -> Option<String> {
        self.get(name).and_then(|v| v.as_sz())
    }

    pub fn get_dword(&self, name: &str) -> Option<u32> {
        self.get(name).and_then(|v| v.as_dword())
    }
}

/// Enables the backup and restore privileges; fails when not elevated.
pub fn enable_privileges() -> Res<()> {
    let mut token = HANDLE::default();
    // SAFETY: opens our own process token.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .map_err(|e| e.to_string())?;
    let result = (|| {
        for name in [SE_BACKUP_NAME, SE_RESTORE_NAME] {
            let mut luid = LUID::default();
            // SAFETY: `luid` receives the privilege id.
            unsafe { LookupPrivilegeValueW(PCWSTR::null(), name, &mut luid) }
                .map_err(|e| e.to_string())?;
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            // SAFETY: adjusts our own token with a well-formed structure.
            unsafe { AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None) }
                .map_err(|e| e.to_string())?;
            // SAFETY: reads this thread's last error, right after the call.
            if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
                return Err(
                    "run as administrator: the backup/restore privileges are not held".to_owned(),
                );
            }
        }
        Ok(())
    })();
    // SAFETY: the token handle is ours and closed once.
    unsafe {
        drop(CloseHandle(token));
    }
    result
}

pub(super) fn endpoint_path(guid: &str) -> String {
    format!(r"{CAPTURE}\{guid}")
}

/// True when `guid` is a capture endpoint of this PC.
pub fn endpoint_exists(guid: &str) -> Res<bool> {
    Ok(open(&endpoint_path(guid), Mode::Read)?.is_some())
}

/// The `{guid}` (lower case, sorted) of every capture endpoint Windows
/// keeps, plugged in or not.
pub fn capture_endpoints() -> Res<Vec<String>> {
    let mut guids: Vec<String> = open(CAPTURE, Mode::Read)?
        .map(|key| key.subkeys())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|name| endpoint_id(&name).map(|id| id.guid))
        .collect();
    guids.sort();
    guids.dedup();
    Ok(guids)
}

/// The endpoint ID of a capture endpoint's `{guid}`; `None` for a name
/// that is not a GUID.
pub fn endpoint_id(guid: &str) -> Option<EndpointId> {
    let id = parse_endpoint(&format!("{CAPTURE_ID_PREFIX}{guid}"))?;
    Some(EndpointId {
        id: format!("{CAPTURE_ID_PREFIX}{}", id.guid),
        guid: id.guid,
    })
}

/// The plan's values of an endpoint.
pub fn read_endpoint(guid: &str) -> Res<Endpoint> {
    let fx = open(
        &format!(r"{}\FxProperties", endpoint_path(guid)),
        Mode::Read,
    )?;
    let props = open(&format!(r"{}\Properties", endpoint_path(guid)), Mode::Read)?;
    let tracked = [MFX, COMPOSITE_MFX, MFX_MODES, GFX];
    Ok(Endpoint {
        fx_key: fx.is_some(),
        fx_others: fx.as_ref().is_some_and(|k| {
            k.names()
                .iter()
                .any(|n| !tracked.iter().any(|t| t.eq_ignore_ascii_case(n)))
        }),
        mfx: fx.as_ref().and_then(|k| k.get(MFX)),
        composite_mfx: fx.as_ref().and_then(|k| k.get(COMPOSITE_MFX)),
        mfx_modes: fx.as_ref().and_then(|k| k.get(MFX_MODES)),
        gfx: fx.as_ref().and_then(|k| k.get(GFX)),
        disable_sysfx: props.as_ref().and_then(|k| k.get(DISABLE_SYSFX)),
    })
}

/// Writes the values that differ between `current` and `target`.
pub fn write_endpoint(guid: &str, current: &Endpoint, target: &Endpoint) -> Res<()> {
    let fx_path = format!(r"{}\FxProperties", endpoint_path(guid));
    if target.fx_key {
        let fx = open(&fx_path, Mode::Restore)?.ok_or("FxProperties")?;
        for (name, before, after) in [
            (COMPOSITE_MFX, &current.composite_mfx, &target.composite_mfx),
            (MFX_MODES, &current.mfx_modes, &target.mfx_modes),
            (GFX, &current.gfx, &target.gfx),
        ] {
            if before != after {
                fx.put(name, after.as_ref())?;
            }
        }
    } else if current.fx_key {
        // Back to "no FxProperties key": remove our values, then the key if
        // nothing else is left in it.
        if let Some(fx) = open(&fx_path, Mode::Restore)? {
            fx.delete(COMPOSITE_MFX)?;
            fx.delete(MFX_MODES)?;
            fx.delete(GFX)?;
            let empty = fx.names().is_empty();
            drop(fx);
            if empty {
                // SAFETY: deletes an empty key by path.
                let status =
                    unsafe { RegDeleteKeyW(HKEY_LOCAL_MACHINE, &HSTRING::from(fx_path.as_str())) };
                if status.is_err() {
                    return Err(format!("delete FxProperties: {status:?}"));
                }
            }
        }
    }
    if current.disable_sysfx != target.disable_sysfx {
        let props = open(
            &format!(r"{}\Properties", endpoint_path(guid)),
            Mode::Restore,
        )?
        .ok_or("Properties")?;
        props.put(DISABLE_SYSFX, target.disable_sysfx.as_ref())?;
    }
    Ok(())
}

// ------------------------------------------------------------ registration

fn com_path() -> String {
    format!(r"SOFTWARE\Classes\CLSID\{APO_CLSID}")
}

fn apo_path() -> String {
    format!(r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\{APO_CLSID}")
}

/// The DLL as an in-process COM server and as an audio processing object.
pub fn register_com(dll: &str, friendly: &str) -> Res<()> {
    let com = open(&com_path(), Mode::Write)?.ok_or("CLSID")?;
    com.set("", &Value::sz(friendly))?;
    let inproc =
        open(&format!(r"{}\InprocServer32", com_path()), Mode::Write)?.ok_or("InprocServer32")?;
    inproc.set("", &Value::sz(dll))?;
    inproc.set("ThreadingModel", &Value::sz("Both"))?;
    let apo = open(&apo_path(), Mode::Write)?.ok_or("AudioProcessingObjects")?;
    apo.set("FriendlyName", &Value::sz(friendly))?;
    apo.set("Copyright", &Value::sz("LiveChat"))?;
    for (name, value) in [
        ("MajorVersion", lc_mic_ring::install::APO_VERSION),
        ("MinorVersion", 0),
        // APO_FLAG_DEFAULT: rate, sample size and channel count must match.
        ("Flags", 0xE),
        ("MinInputConnections", 1),
        ("MaxInputConnections", 1),
        ("MinOutputConnections", 1),
        ("MaxOutputConnections", 1),
        ("MaxInstances", u32::MAX),
        ("NumAPOInterfaces", 1),
    ] {
        apo.set(name, &Value::dword(value))?;
    }
    // IID_IAudioProcessingObject.
    apo.set(
        "APOInterface0",
        &Value::sz("{FD7F2B29-24D0-4B5C-B177-592C39F9CA10}"),
    )
}

fn delete_tree(path: &str) -> Res<()> {
    // SAFETY: deletes a key tree by path.
    let status = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(path)) };
    if status.is_ok() || status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(format!("delete HKLM\\{path}: {status:?}"))
    }
}

/// True when the COM class is registered.
pub fn com_registered() -> Res<bool> {
    Ok(open(&com_path(), Mode::Read)?.is_some())
}

pub fn unregister_com() -> Res<()> {
    delete_tree(&com_path())?;
    delete_tree(&apo_path())
}

// ------------------------------------------------------------ our own key

/// What the helper recorded about the installation.
#[derive(Debug, Default)]
pub struct Installed {
    pub sid: Option<String>,
    pub dll: Option<String>,
    pub version: Option<u32>,
    pub disabled: bool,
}

pub fn read_ours() -> Res<Option<Installed>> {
    let Some(key) = open(REGISTRY_KEY, Mode::Read)? else {
        return Ok(None);
    };
    Ok(Some(Installed {
        sid: key.get_sz(VALUE_USER_SID),
        dll: key.get_sz(VALUE_DLL_PATH),
        version: key.get_dword(VALUE_APO_VERSION),
        disabled: key.get_dword(VALUE_DISABLED).is_some_and(|v| v != 0),
    }))
}

/// One key per microphone the APO is installed on, named by its `{guid}`,
/// under our key: its backup (`Backup::to_text`) in [`VALUE_BACKUP`], and
/// [`VALUE_CHECKED`] once the APO was seen running there.
pub fn backups_path() -> String {
    format!(r"{REGISTRY_KEY}\Endpoints")
}

/// The record of the single-microphone helper (overlay 3.36 and older):
/// the endpoint ID and its backup, as values of our key. Read as the
/// backup of that microphone, and dropped as soon as it is written again
/// or put back.
const OLD_ENDPOINT: &str = "Endpoint";
const OLD_BACKUP: &str = "Backup";

fn old_record() -> Res<Option<(String, String)>> {
    let Some(key) = open(REGISTRY_KEY, Mode::Read)? else {
        return Ok(None);
    };
    let guid = key
        .get_sz(OLD_ENDPOINT)
        .and_then(|id| parse_endpoint(&id))
        .map(|id| id.guid);
    Ok(guid.zip(key.get_sz(OLD_BACKUP)))
}

fn drop_old_record(guid: &str) -> Res<()> {
    if old_record()?.is_some_and(|(old, _)| old == guid) {
        write_ours(&[(OLD_ENDPOINT, None), (OLD_BACKUP, None)])?;
    }
    Ok(())
}

/// The backup of every microphone the APO was installed on, by `{guid}`
/// (sorted): the backup text, or `None` when it is missing.
pub fn read_backups() -> Res<Vec<(String, Option<String>)>> {
    let mut backups: Vec<(String, Option<String>)> = Vec::new();
    if let Some(key) = open(&backups_path(), Mode::Read)? {
        for name in key.subkeys() {
            let Some(id) = endpoint_id(&name) else {
                continue;
            };
            let text = open(&format!(r"{}\{name}", backups_path()), Mode::Read)?
                .and_then(|key| key.get_sz(VALUE_BACKUP));
            backups.push((id.guid, text));
        }
    }
    if let Some((guid, text)) = old_record()? {
        if !backups.iter().any(|(known, _)| *known == guid) {
            backups.push((guid, Some(text)));
        }
    }
    backups.sort();
    Ok(backups)
}

pub fn write_backup(guid: &str, text: &str) -> Res<()> {
    open(&format!(r"{}\{guid}", backups_path()), Mode::Write)?
        .ok_or("backup key")?
        .set(VALUE_BACKUP, &Value::sz(text))?;
    drop_old_record(guid)
}

pub fn delete_backup(guid: &str) -> Res<()> {
    delete_tree(&format!(r"{}\{guid}", backups_path()))?;
    drop_old_record(guid)
}

/// Records whether the APO was seen running on `guid`, beside its backup
/// (written first), with the driver it ran under.
pub fn set_checked(guid: &str, checked: bool) -> Res<()> {
    let driver = if checked { driver_of(guid)? } else { None };
    let key = open(&format!(r"{}\{guid}", backups_path()), Mode::Write)?.ok_or("backup key")?;
    key.put(VALUE_CHECKED, checked.then(|| Value::dword(1)).as_ref())?;
    key.put(VALUE_DRIVER, driver.as_deref().map(Value::sz).as_ref())
}

/// True when the APO was seen running on `guid` since it was written,
/// under the driver it has now: a new driver may build its chain
/// otherwise.
pub fn is_checked(guid: &str) -> Res<bool> {
    let Some(key) = open(&format!(r"{}\{guid}", backups_path()), Mode::Read)? else {
        return Ok(false);
    };
    let checked = key.get_dword(VALUE_CHECKED).is_some_and(|value| value != 0);
    Ok(checked && key.get_sz(VALUE_DRIVER) == driver_of(guid)?)
}

// ------------------------------------------------------------ slots

/// Value of a microphone's key under [`slots_path`]: where the APO runs on
/// it, when that is not the composite list (`Slot::name`).
pub const VALUE_SLOT: &str = "Slot";

/// One key per microphone the APO ran on in its post-mix effect only,
/// named by its `{guid}`, under our key: it keeps that place when it is
/// ticked again, without trying the composite list first, while its driver
/// stays the one kept beside it ([`VALUE_DRIVER`]).
pub fn slots_path() -> String {
    format!(r"{REGISTRY_KEY}\Slots")
}

/// The place learned for `guid`, unless it was learned under another
/// driver: a new driver may run the composite list.
pub fn read_slot(guid: &str) -> Res<Option<Slot>> {
    let Some(key) = open(&format!(r"{}\{guid}", slots_path()), Mode::Read)? else {
        return Ok(None);
    };
    let slot = key
        .get_sz(VALUE_SLOT)
        .and_then(|name| Slot::from_name(&name));
    let driver = driver_of(guid)?;
    Ok(slot.filter(|_| key.get_sz(VALUE_DRIVER) == driver))
}

/// Records `slot` for `guid` with its driver now; the composite list, the
/// default, is recorded as nothing.
pub fn write_slot(guid: &str, slot: Slot) -> Res<()> {
    let path = format!(r"{}\{guid}", slots_path());
    match slot {
        Slot::Mfx => delete_tree(&path),
        Slot::Gfx => {
            let driver = driver_of(guid)?;
            let key = open(&path, Mode::Write)?.ok_or("slot key")?;
            key.set(VALUE_SLOT, &Value::sz(slot.name()))?;
            key.put(VALUE_DRIVER, driver.as_deref().map(Value::sz).as_ref())
        }
    }
}

pub fn write_ours(values: &[(&str, Option<Value>)]) -> Res<()> {
    let key = open(REGISTRY_KEY, Mode::Write)?.ok_or("LiveChat key")?;
    for (name, value) in values {
        key.put(name, value.as_ref())?;
    }
    Ok(())
}

pub fn delete_ours() -> Res<()> {
    delete_with_empty_parent(REGISTRY_KEY)
}

/// Deletes the key `path`, and its parent (`SOFTWARE\LiveChat`) when it
/// is left without values nor subkeys.
fn delete_with_empty_parent(path: &str) -> Res<()> {
    delete_tree(path)?;
    if let Some(parent) = path.rsplit_once('\\').map(|(parent, _)| parent) {
        let empty = open(parent, Mode::Read)?.is_some_and(|key| key.names().is_empty());
        if empty {
            // SAFETY: RegDeleteKeyW refuses a key that still has subkeys.
            let _status = unsafe { RegDeleteKeyW(HKEY_LOCAL_MACHINE, &HSTRING::from(parent)) };
        }
    }
    Ok(())
}

// ------------------------------------------------------------ refusals

/// `DEVPKEY_Device_ConfigurationId` in a capture endpoint's `Properties`
/// (`REG_SZ`, `<inf>:<hash>:<section>:<version>:<hardware id>`): it changes
/// whenever the microphone's driver does.
pub const DRIVER_CONFIGURATION: &str = "{83da6326-97a6-4088-9453-a1923f573b29},3";
/// Value of a refused microphone's key under [`refusals_path`], of a
/// learned place's under [`slots_path`] and beside [`VALUE_CHECKED`]: the
/// microphone's [`DRIVER_CONFIGURATION`] then (missing when Windows gave
/// none).
pub const VALUE_DRIVER: &str = "Driver";

/// One key per microphone Windows ran no effect on, named by its `{guid}`,
/// under our key: gone with the installation record.
pub fn refusals_path() -> String {
    format!(r"{REGISTRY_KEY}\Refused")
}

/// The driver of capture endpoint `guid`, as Windows describes it.
pub fn driver_of(guid: &str) -> Res<Option<String>> {
    Ok(
        open(&format!(r"{}\Properties", endpoint_path(guid)), Mode::Read)?
            .and_then(|key| key.get_sz(DRIVER_CONFIGURATION)),
    )
}

pub fn write_refusal(guid: &str, driver: Option<&str>) -> Res<()> {
    open(&format!(r"{}\{guid}", refusals_path()), Mode::Write)?
        .ok_or("refusal key")?
        .put(VALUE_DRIVER, driver.map(Value::sz).as_ref())
}

pub fn delete_refusal(guid: &str) -> Res<()> {
    delete_tree(&format!(r"{}\{guid}", refusals_path()))
}

/// Every refused microphone, by `{guid}` (sorted), with the driver it was
/// refused with.
pub fn read_refusals() -> Res<Vec<(String, Option<String>)>> {
    let mut refusals = Vec::new();
    if let Some(key) = open(&refusals_path(), Mode::Read)? {
        for name in key.subkeys() {
            let Some(id) = endpoint_id(&name) else {
                continue;
            };
            let driver = open(&format!(r"{}\{name}", refusals_path()), Mode::Read)?
                .and_then(|key| key.get_sz(VALUE_DRIVER));
            refusals.push((id.guid, driver));
        }
    }
    refusals.sort();
    Ok(refusals)
}

// ------------------------------------------------------------ silences

/// Value of a silent microphone's key under [`silences_path`]: how many
/// checks found it open with no reader of the APO anywhere, under the
/// driver kept beside it ([`VALUE_DRIVER`]).
pub const VALUE_TRIES: &str = "Tries";

/// One key per microphone the APO never started on while nothing proved
/// it loads anywhere, named by its `{guid}`, under our key: gone with the
/// installation record.
pub fn silences_path() -> String {
    format!(r"{REGISTRY_KEY}\Silent")
}

/// How many checks found `guid` silent under its driver now (none under
/// another driver).
pub fn silences(guid: &str) -> Res<u32> {
    let Some(key) = open(&format!(r"{}\{guid}", silences_path()), Mode::Read)? else {
        return Ok(0);
    };
    let driver = driver_of(guid)?;
    Ok(if key.get_sz(VALUE_DRIVER) == driver {
        key.get_dword(VALUE_TRIES).unwrap_or(0)
    } else {
        0
    })
}

/// Counts one more silence of `guid` under its driver now: the count.
pub fn add_silence(guid: &str) -> Res<u32> {
    let tries = silences(guid)?.saturating_add(1);
    let driver = driver_of(guid)?;
    let key = open(&format!(r"{}\{guid}", silences_path()), Mode::Write)?.ok_or("silence key")?;
    key.set(VALUE_TRIES, &Value::dword(tries))?;
    key.put(VALUE_DRIVER, driver.as_deref().map(Value::sz).as_ref())?;
    Ok(tries)
}

pub fn delete_silence(guid: &str) -> Res<()> {
    delete_tree(&format!(r"{}\{guid}", silences_path()))
}

// ------------------------------------------------------------ progress

/// Leaves `progress` for the overlay, or clears it (`None`), with
/// `SOFTWARE\LiveChat` when left empty.
pub fn write_progress(progress: Option<&Progress>) -> Res<()> {
    match progress {
        Some(progress) => open(PROGRESS_KEY, Mode::Write)?
            .ok_or("progress key")?
            .set(VALUE_PROGRESS, &Value::sz(&progress.to_value())),
        None => delete_with_empty_parent(PROGRESS_KEY),
    }
}

/// The progress left in the registry, if any (the overlay reads it itself).
#[cfg(test)]
pub fn read_progress() -> Res<Option<Progress>> {
    Ok(open(PROGRESS_KEY, Mode::Read)?
        .and_then(|key| key.get_sz(VALUE_PROGRESS))
        .and_then(|value| Progress::from_value(&value)))
}

// ------------------------------------------------------------ last failure

/// Key of the last failure, beside the installation record: a failed first
/// installation leaves no record, and uninstall deletes the record.
pub const FAILURE_KEY: &str = r"SOFTWARE\LiveChat\MicApoSetup";
/// `REG_SZ`: [`LastFailure::to_value`].
pub const VALUE_LAST_FAILURE: &str = "LastFailure";

/// The recorded failure (`None` without one, or when it does not parse).
pub fn read_failure() -> Res<Option<LastFailure>> {
    Ok(open(FAILURE_KEY, Mode::Read)?
        .and_then(|key| key.get_sz(VALUE_LAST_FAILURE))
        .and_then(|value| LastFailure::from_value(&value)))
}

pub fn write_failure(failure: &LastFailure) -> Res<()> {
    open(FAILURE_KEY, Mode::Write)?
        .ok_or("LiveChat failure key")?
        .set(VALUE_LAST_FAILURE, &Value::sz(&failure.to_value()))
}

/// Deletes the failure, with `SOFTWARE\LiveChat` when left empty.
pub fn clear_failure() -> Res<()> {
    delete_with_empty_parent(FAILURE_KEY)
}

/// A `REG_SZ` value.
pub fn sz(text: &str) -> Option<Value> {
    Some(Value::sz(text))
}

/// A `REG_DWORD` value.
pub fn dword(value: u32) -> Option<Value> {
    Some(Value::dword(value))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::super::fake::{elevated, endpoint, list, Hklm};
    use super::*;
    use lc_mic_setup::plan::{self, MODE_DEFAULT};
    use lc_mic_setup::status::Phase;

    const GUID: &str = "{6e0a2d4c-1b7f-4a39-9c2e-5d8b7f1a0c33}";
    /// A manufacturer's effect.
    const VENDOR: &str = "{11111111-2222-3333-4444-555555555555}";
    const OTHER_PROPERTY: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},2";

    fn sorted(mut names: Vec<String>) -> Vec<String> {
        names.sort();
        names
    }

    #[test]
    fn a_key_keeps_what_is_written_and_lists_its_values() {
        let _hklm = Hklm::new();
        assert!(
            open(r"SOFTWARE\Test", Mode::Read).unwrap().is_none(),
            "reading creates nothing"
        );
        let key = open(r"SOFTWARE\Test", Mode::Write).unwrap().unwrap();
        let long = list(&["{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}"; 64]);
        key.set("", &Value::sz("default")).unwrap();
        key.set("text", &Value::sz("é ü")).unwrap();
        key.set("number", &Value::dword(7)).unwrap();
        key.put("list", Some(&long)).unwrap();

        let read = open(r"SOFTWARE\Test", Mode::Read).unwrap().unwrap();
        assert_eq!(read.get_sz("").as_deref(), Some("default"));
        assert_eq!(read.get_sz("text").as_deref(), Some("é ü"));
        assert_eq!(read.get_dword("number"), Some(7));
        assert_eq!(
            read.get("list"),
            Some(long),
            "a value of several KB reads back whole"
        );
        assert_eq!(read.get("missing"), None);
        assert_eq!(read.get_dword("text"), None);
        assert_eq!(read.get_sz("number"), None);
        assert_eq!(sorted(read.names()), ["", "list", "number", "text"]);

        key.put("list", None).unwrap();
        key.delete("number").unwrap();
        key.delete("number").unwrap();
        assert_eq!(
            sorted(read.names()),
            ["", "text"],
            "deleting twice is not an error"
        );
    }

    #[test]
    fn writing_creates_the_key_and_a_bad_path_is_an_error_not_a_missing_key() {
        let _hklm = Hklm::new();
        assert!(open(r"SOFTWARE\A\B", Mode::Restore).unwrap().is_some());
        assert!(open(r"SOFTWARE\A\B", Mode::Read).unwrap().is_some());
        // Registry key names stop at 255 characters.
        let bad = format!(r"SOFTWARE\{}", "x".repeat(300));
        let error = open(&bad, Mode::Read).err().unwrap();
        assert!(error.starts_with(r"open HKLM\SOFTWARE\xxx"), "{error}");
        assert!(open(&bad, Mode::Write).is_err());
    }

    #[test]
    fn an_endpoint_exists_once_windows_lists_it() {
        let _hklm = Hklm::new();
        assert!(!endpoint_exists(GUID).unwrap());
        endpoint(GUID, None, &[]);
        assert!(endpoint_exists(GUID).unwrap());
        assert!(!endpoint_exists("{00000000-0000-0000-0000-000000000000}").unwrap());
    }

    #[test]
    fn an_endpoint_reads_back_its_effect_values() {
        let _hklm = Hklm::new();
        assert_eq!(read_endpoint(GUID).unwrap(), Endpoint::default());
        endpoint(
            GUID,
            Some(&[
                (MFX, Value::sz(VENDOR)),
                (COMPOSITE_MFX, list(&[VENDOR])),
                (MFX_MODES, list(&[MODE_DEFAULT])),
                (GFX, Value::sz(VENDOR)),
            ]),
            &[(DISABLE_SYSFX, Value::dword(1))],
        );
        assert_eq!(
            read_endpoint(GUID).unwrap(),
            Endpoint {
                fx_key: true,
                fx_others: false,
                mfx: Some(Value::sz(VENDOR)),
                composite_mfx: Some(list(&[VENDOR])),
                mfx_modes: Some(list(&[MODE_DEFAULT])),
                gfx: Some(Value::sz(VENDOR)),
                disable_sysfx: Some(Value::dword(1)),
            }
        );
        let fx = open(
            &format!(r"{}\FxProperties", endpoint_path(GUID)),
            Mode::Write,
        )
        .unwrap()
        .unwrap();
        fx.delete(MFX).unwrap();
        // Value names are case-insensitive: still one of the tracked ones.
        fx.set(&MFX.to_uppercase(), &Value::sz(VENDOR)).unwrap();
        assert!(!read_endpoint(GUID).unwrap().fx_others);
        fx.set(OTHER_PROPERTY, &Value::sz("x")).unwrap();
        assert!(read_endpoint(GUID).unwrap().fx_others);
    }

    /// Named values of one key.
    type Values = Vec<(&'static str, Value)>;

    /// Endpoint shapes met on real PCs (`FxProperties`, `Properties`):
    /// bare, a manufacturer's composite effects with enhancements off, a
    /// legacy effect beside other properties, an empty `FxProperties`,
    /// enhancements explicitly on.
    fn shapes() -> Vec<(Option<Values>, Values)> {
        vec![
            (None, vec![]),
            (
                Some(vec![
                    (COMPOSITE_MFX, list(&[VENDOR])),
                    (MFX_MODES, list(&[MODE_DEFAULT])),
                ]),
                vec![(DISABLE_SYSFX, Value::dword(1))],
            ),
            (
                Some(vec![
                    (MFX, Value::sz(VENDOR)),
                    (OTHER_PROPERTY, Value::sz("x")),
                ]),
                vec![],
            ),
            (Some(vec![]), vec![]),
            (None, vec![(DISABLE_SYSFX, Value::dword(0))]),
            (
                Some(vec![(GFX, Value::sz(VENDOR))]),
                vec![(DISABLE_SYSFX, Value::dword(1))],
            ),
        ]
    }

    #[test]
    fn installing_then_removing_through_the_registry_puts_every_endpoint_back() {
        for (fx, props) in shapes() {
            let _hklm = Hklm::new();
            endpoint(GUID, fx.as_deref(), &props);
            let original = read_endpoint(GUID).unwrap();

            let (target, backup) = plan::install(&original, APO_CLSID, None);
            write_endpoint(GUID, &original, &target).unwrap();
            let installed = read_endpoint(GUID).unwrap();
            assert_eq!(installed, target, "{fx:?} {props:?}");
            assert_eq!(
                installed
                    .disable_sysfx
                    .as_ref()
                    .and_then(Value::as_dword)
                    .unwrap_or(0),
                0
            );

            let back = plan::uninstall(&installed, &backup, APO_CLSID);
            write_endpoint(GUID, &installed, &back).unwrap();
            assert_eq!(read_endpoint(GUID).unwrap(), original, "{fx:?} {props:?}");
        }
    }

    /// The post-mix effect, on every shape where it is free: written, then
    /// removed whole.
    #[test]
    fn the_post_mix_effect_goes_in_and_out_through_the_registry() {
        for (fx, props) in shapes() {
            let _hklm = Hklm::new();
            endpoint(GUID, fx.as_deref(), &props);
            let original = read_endpoint(GUID).unwrap();
            if !plan::gfx_free(&original, APO_CLSID) {
                continue;
            }
            let (target, backup) = plan::install_in(&original, APO_CLSID, None, Slot::Gfx);
            write_endpoint(GUID, &original, &target).unwrap();
            let installed = read_endpoint(GUID).unwrap();
            assert_eq!(installed, target, "{fx:?} {props:?}");
            assert_eq!(plan::slot_of(&installed, APO_CLSID), Some(Slot::Gfx));
            let back = plan::uninstall(&installed, &backup, APO_CLSID);
            write_endpoint(GUID, &installed, &back).unwrap();
            assert_eq!(read_endpoint(GUID).unwrap(), original, "{fx:?} {props:?}");
        }
    }

    /// The marks kept beside a microphone's backup: seen running, and the
    /// place it runs in when that is the post-mix effect.
    #[test]
    fn the_check_and_the_place_of_a_microphone_are_kept() {
        let _hklm = Hklm::new();
        assert!(!is_checked(GUID).unwrap());
        write_backup(GUID, "text").unwrap();
        set_checked(GUID, true).unwrap();
        assert!(is_checked(GUID).unwrap());
        set_checked(GUID, false).unwrap();
        assert!(!is_checked(GUID).unwrap());
        set_checked(GUID, true).unwrap();
        delete_backup(GUID).unwrap();
        assert!(!is_checked(GUID).unwrap(), "goes with the backup");
        assert_eq!(read_slot(GUID).unwrap(), None);
        write_slot(GUID, Slot::Gfx).unwrap();
        assert_eq!(read_slot(GUID).unwrap(), Some(Slot::Gfx));
        write_slot(GUID, Slot::Mfx).unwrap();
        assert_eq!(read_slot(GUID).unwrap(), None);
        let key = format!(r"{}\{GUID}", slots_path());
        assert!(open(&key, Mode::Read).unwrap().is_none(), "nothing left");
    }

    #[test]
    fn an_effect_key_someone_else_uses_since_stays_on_removal() {
        let _hklm = Hklm::new();
        endpoint(GUID, None, &[]);
        let original = read_endpoint(GUID).unwrap();
        let (target, backup) = plan::install(&original, APO_CLSID, None);
        write_endpoint(GUID, &original, &target).unwrap();
        let fx_path = format!(r"{}\FxProperties", endpoint_path(GUID));
        open(&fx_path, Mode::Write)
            .unwrap()
            .unwrap()
            .set(OTHER_PROPERTY, &Value::sz("x"))
            .unwrap();
        let installed = read_endpoint(GUID).unwrap();
        let back = plan::uninstall(&installed, &backup, APO_CLSID);
        write_endpoint(GUID, &installed, &back).unwrap();
        let fx = open(&fx_path, Mode::Read).unwrap().unwrap();
        assert_eq!(fx.names(), [OTHER_PROPERTY]);
    }

    #[test]
    fn an_emptied_effect_key_with_a_value_left_by_hand_is_kept() {
        // The plan asks for no key, but a value appeared in it since the
        // endpoint was read: the key stays.
        let _hklm = Hklm::new();
        endpoint(GUID, Some(&[(COMPOSITE_MFX, list(&[APO_CLSID]))]), &[]);
        let current = read_endpoint(GUID).unwrap();
        open(
            &format!(r"{}\FxProperties", endpoint_path(GUID)),
            Mode::Write,
        )
        .unwrap()
        .unwrap()
        .set(OTHER_PROPERTY, &Value::sz("x"))
        .unwrap();
        let target = Endpoint {
            fx_key: false,
            ..Endpoint::default()
        };
        write_endpoint(GUID, &current, &target).unwrap();
        let read = read_endpoint(GUID).unwrap();
        assert!(read.fx_key && read.fx_others && read.composite_mfx.is_none());
    }

    #[test]
    fn the_registration_names_the_dll_and_goes_away_whole() {
        let _hklm = Hklm::new();
        let dll = r"C:\Program Files\LiveChat\MicApo\lc_mic_apo-v1-0123456789ab.dll";
        assert!(!com_registered().unwrap());
        unregister_com().unwrap();
        register_com(dll, "LiveChat Mic APO").unwrap();
        assert!(com_registered().unwrap());
        // The keys COM and the audio engine look up.
        let com_key = format!(r"SOFTWARE\Classes\CLSID\{APO_CLSID}");
        let apo_key = format!(r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\{APO_CLSID}");
        let com = open(&com_key, Mode::Read).unwrap().unwrap();
        assert_eq!(com.get_sz("").as_deref(), Some("LiveChat Mic APO"));
        let inproc = open(&format!(r"{com_key}\InprocServer32"), Mode::Read)
            .unwrap()
            .unwrap();
        assert_eq!(inproc.get_sz("").as_deref(), Some(dll));
        assert_eq!(inproc.get_sz("ThreadingModel").as_deref(), Some("Both"));
        let apo = open(&apo_key, Mode::Read).unwrap().unwrap();
        assert_eq!(
            apo.get_sz("FriendlyName").as_deref(),
            Some("LiveChat Mic APO")
        );
        assert_eq!(
            apo.get_dword("MajorVersion"),
            Some(lc_mic_ring::install::APO_VERSION)
        );
        assert_eq!(apo.get_dword("Flags"), Some(0xE));
        assert_eq!(apo.get_dword("MaxInstances"), Some(u32::MAX));
        assert_eq!(apo.get_dword("NumAPOInterfaces"), Some(1));
        assert_eq!(
            apo.get_sz("APOInterface0").as_deref(),
            Some("{FD7F2B29-24D0-4B5C-B177-592C39F9CA10}")
        );
        drop((com, inproc, apo));
        unregister_com().unwrap();
        assert!(!com_registered().unwrap());
        assert!(open(&com_key, Mode::Read).unwrap().is_none());
        assert!(open(&apo_key, Mode::Read).unwrap().is_none());
    }

    fn handles() -> u32 {
        let mut count = 0;
        // SAFETY: the pseudo handle of this process and a writable count.
        unsafe {
            windows::Win32::System::Threading::GetProcessHandleCount(
                windows::Win32::System::Threading::GetCurrentProcess(),
                &mut count,
            )
        }
        .unwrap();
        count
    }

    #[test]
    fn a_key_closes_its_handle_when_dropped() {
        let _hklm = Hklm::new();
        open(r"SOFTWARE\LiveChat.handles", Mode::Write)
            .unwrap()
            .unwrap();
        let before = handles();
        for _ in 0..200 {
            drop(
                open(r"SOFTWARE\LiveChat.handles", Mode::Read)
                    .unwrap()
                    .unwrap(),
            );
        }
        let grown = handles().saturating_sub(before);
        assert!(grown < 100, "{grown} handles left open");
    }

    #[test]
    fn our_key_reads_back_and_leaves_with_its_empty_parent() {
        let _hklm = Hklm::new();
        assert!(read_ours().unwrap().is_none());
        write_ours(&[
            (VALUE_USER_SID, sz("S-1-5-21-1-2-3-1001")),
            (VALUE_DLL_PATH, sz(r"C:\x.dll")),
            (VALUE_APO_VERSION, dword(3)),
            (VALUE_DISABLED, dword(2)),
        ])
        .unwrap();
        write_backup(GUID, "backup").unwrap();
        let ours = read_ours().unwrap().unwrap();
        assert_eq!(ours.sid.as_deref(), Some("S-1-5-21-1-2-3-1001"));
        assert_eq!(ours.dll.as_deref(), Some(r"C:\x.dll"));
        assert_eq!(ours.version, Some(3));
        assert!(ours.disabled, "any non-zero switch disables");

        write_ours(&[(VALUE_DISABLED, dword(0)), (VALUE_USER_SID, None)]).unwrap();
        let ours = read_ours().unwrap().unwrap();
        assert!(!ours.disabled && ours.sid.is_none());
        assert_eq!(ours.version, Some(3), "other values stay");

        delete_ours().unwrap();
        assert!(read_backups().unwrap().is_empty(), "the backups go with it");
        assert!(read_ours().unwrap().is_none());
        let parent = REGISTRY_KEY.rsplit_once('\\').unwrap().0;
        assert!(
            open(parent, Mode::Read).unwrap().is_none(),
            "the empty parent goes too"
        );
        delete_ours().unwrap();
    }

    #[test]
    fn every_capture_endpoint_is_listed_by_its_lower_case_guid() {
        let _hklm = Hklm::new();
        assert!(
            capture_endpoints().unwrap().is_empty(),
            "no Capture key yet"
        );
        let upper = "{AAAAAAAA-1111-2222-3333-444444444444}";
        endpoint(GUID, None, &[]);
        endpoint(upper, None, &[]);
        drop(
            open(&endpoint_path("not-a-guid"), Mode::Write)
                .unwrap()
                .unwrap(),
        );
        assert_eq!(
            capture_endpoints().unwrap(),
            [
                "{6e0a2d4c-1b7f-4a39-9c2e-5d8b7f1a0c33}",
                "{aaaaaaaa-1111-2222-3333-444444444444}"
            ]
        );
        let id = endpoint_id(upper).unwrap();
        assert_eq!(
            id.id,
            "{0.0.1.00000000}.{aaaaaaaa-1111-2222-3333-444444444444}"
        );
        assert_eq!(id.guid, "{aaaaaaaa-1111-2222-3333-444444444444}");
        assert!(endpoint_id("not-a-guid").is_none());
    }

    /// One backup per microphone; the single record of an older helper
    /// counts as the backup of its microphone until that one is written
    /// again or put back.
    #[test]
    fn backups_are_kept_per_microphone_and_the_old_record_is_read_once() {
        let _hklm = Hklm::new();
        const OTHER: &str = "{aaaaaaaa-1111-2222-3333-444444444444}";
        const OLD: &str = "{bbbbbbbb-0000-0000-0000-000000000000}";
        assert!(read_backups().unwrap().is_empty());
        write_backup(OTHER, "other").unwrap();
        write_backup(GUID, "mine").unwrap();
        // A key without its value, and a name that is not a microphone.
        drop(open(&format!(r"{}\{OLD}", backups_path()), Mode::Write).unwrap());
        drop(open(&format!(r"{}\junk", backups_path()), Mode::Write).unwrap());
        assert_eq!(
            read_backups().unwrap(),
            [
                (GUID.to_owned(), Some("mine".to_owned())),
                (OTHER.to_owned(), Some("other".to_owned())),
                (OLD.to_owned(), None),
            ]
        );
        delete_backup(OLD).unwrap();

        let old_id = format!("{{0.0.1.00000000}}.{}", OLD.to_uppercase());
        write_ours(&[(OLD_ENDPOINT, sz(&old_id)), (OLD_BACKUP, sz("old"))]).unwrap();
        assert!(read_backups()
            .unwrap()
            .contains(&(OLD.to_owned(), Some("old".to_owned()))));
        write_backup(OLD, "moved").unwrap();
        assert!(
            old_record().unwrap().is_none(),
            "written again: the old record goes"
        );
        assert!(read_backups()
            .unwrap()
            .contains(&(OLD.to_owned(), Some("moved".to_owned()))));

        write_ours(&[(OLD_ENDPOINT, sz(&old_id)), (OLD_BACKUP, sz("old"))]).unwrap();
        delete_backup(OLD).unwrap();
        delete_backup(OTHER).unwrap();
        assert_eq!(
            read_backups().unwrap(),
            [(GUID.to_owned(), Some("mine".to_owned()))]
        );
        write_ours(&[(OLD_ENDPOINT, sz(&old_id)), (OLD_BACKUP, sz("old"))]).unwrap();
        delete_backup(GUID).unwrap();
        assert_eq!(
            old_record().unwrap(),
            Some((OLD.to_owned(), "old".to_owned())),
            "another microphone's record stays"
        );
    }

    #[test]
    fn a_parent_still_in_use_stays() {
        let parent = REGISTRY_KEY.rsplit_once('\\').unwrap().0;
        for sibling_value in [true, false] {
            let _hklm = Hklm::new();
            write_ours(&[(VALUE_APO_VERSION, dword(1))]).unwrap();
            let key = open(parent, Mode::Write).unwrap().unwrap();
            if sibling_value {
                key.set("Other", &Value::sz("x")).unwrap();
            } else {
                drop(open(&format!(r"{parent}\Overlay"), Mode::Write).unwrap());
            }
            delete_ours().unwrap();
            assert!(read_ours().unwrap().is_none());
            assert!(open(parent, Mode::Read).unwrap().is_some());
        }
    }

    #[test]
    fn the_last_failure_reads_back_and_leaves_with_its_empty_parent() {
        let _hklm = Hklm::new();
        assert_eq!(read_failure().unwrap(), None);
        clear_failure().unwrap();
        let failure = LastFailure::new(1_765_000_000, "Files: icacls refused");
        write_failure(&failure).unwrap();
        assert_eq!(read_failure().unwrap(), Some(failure));
        let replaced = LastFailure::new(1_765_000_001, "Registry: set Backup");
        write_failure(&replaced).unwrap();
        assert_eq!(read_failure().unwrap(), Some(replaced), "only the last one");

        clear_failure().unwrap();
        assert_eq!(read_failure().unwrap(), None);
        assert!(open(FAILURE_KEY, Mode::Read).unwrap().is_none());
        let parent = FAILURE_KEY.rsplit_once('\\').unwrap().0;
        assert!(
            open(parent, Mode::Read).unwrap().is_none(),
            "the empty parent goes too"
        );
    }

    #[test]
    fn the_failure_and_the_record_leave_the_parent_to_the_last_one() {
        let parent = FAILURE_KEY.rsplit_once('\\').unwrap().0;
        let _hklm = Hklm::new();
        write_ours(&[(VALUE_APO_VERSION, dword(1))]).unwrap();
        write_failure(&LastFailure::new(1, "Services: down")).unwrap();
        clear_failure().unwrap();
        assert!(read_ours().unwrap().is_some(), "the record stays");
        write_failure(&LastFailure::new(2, "Services: down")).unwrap();
        delete_ours().unwrap();
        assert!(read_failure().unwrap().is_some(), "the failure stays");
        clear_failure().unwrap();
        assert!(open(parent, Mode::Read).unwrap().is_none());
    }

    #[test]
    fn an_unreadable_failure_value_is_no_failure() {
        let _hklm = Hklm::new();
        open(FAILURE_KEY, Mode::Write)
            .unwrap()
            .unwrap()
            .set(VALUE_LAST_FAILURE, &Value::sz("not a failure"))
            .unwrap();
        assert_eq!(read_failure().unwrap(), None);
    }

    /// The overlay reads the progress while the elevated command runs; the
    /// command clears it at its end, without leaving `SOFTWARE\LiveChat`
    /// behind on a PC with nothing else of ours.
    #[test]
    fn the_progress_reads_back_and_leaves_with_its_empty_parent() {
        let parent = PROGRESS_KEY.rsplit_once('\\').unwrap().0;
        let _hklm = Hklm::new();
        let checking = Progress {
            at: 1_765_000_000,
            phase: Phase::Checking,
        };
        write_progress(Some(&checking)).unwrap();
        assert_eq!(read_progress().unwrap(), Some(checking));
        write_progress(None).unwrap();
        assert_eq!(read_progress().unwrap(), None);
        assert!(open(parent, Mode::Read).unwrap().is_none());
        write_ours(&[(VALUE_APO_VERSION, dword(1))]).unwrap();
        write_progress(Some(&checking)).unwrap();
        write_progress(None).unwrap();
        assert!(read_ours().unwrap().is_some(), "the record stays");
    }

    #[test]
    fn a_refusal_keeps_the_driver_it_was_refused_with() {
        let _hklm = Hklm::new();
        endpoint(
            GUID,
            None,
            &[(DRIVER_CONFIGURATION, Value::sz("oem48.inf:1:S.NT:1.0:ROOT"))],
        );
        assert_eq!(
            driver_of(GUID).unwrap().as_deref(),
            Some("oem48.inf:1:S.NT:1.0:ROOT")
        );
        write_refusal(GUID, driver_of(GUID).unwrap().as_deref()).unwrap();
        let other = "{aaaaaaaa-1111-2222-3333-444444444444}";
        write_refusal(other, None).unwrap();
        assert_eq!(
            read_refusals().unwrap(),
            [
                (
                    GUID.to_owned(),
                    Some("oem48.inf:1:S.NT:1.0:ROOT".to_owned())
                ),
                (other.to_owned(), None),
            ]
        );
        delete_refusal(GUID).unwrap();
        delete_refusal(GUID).unwrap();
        assert_eq!(read_refusals().unwrap(), [(other.to_owned(), None)]);
        assert_eq!(driver_of(other).unwrap(), None, "no endpoint, no driver");
    }

    #[test]
    fn the_privileges_are_held_only_by_an_elevated_helper() {
        let enabled = enable_privileges();
        assert_eq!(enabled.is_ok(), elevated(), "{enabled:?}");
        if let Err(message) = enabled {
            assert!(message.contains("administrator"), "{message}");
        }
    }
}
