//! Test support: this process's HKLM redirected to a scratch key under HKCU
//! (`RegOverridePredefKey`), so the registry code and the commands run for
//! real, unelevated, without touching the PC's configuration; and whether
//! this process is elevated (the CI runner is, a developer's shell is not).
#![allow(unsafe_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use lc_mic_setup::plan::Value;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteTreeW, RegOverridePredefKey, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ALL_ACCESS, REG_OPTION_NON_VOLATILE,
    REG_OPTION_VOLATILE,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_core::{HSTRING, PCWSTR};

use super::registry::{self, endpoint_path, Mode};

/// Prefix of the scratch keys, each one straight under `HKCU\Software`.
/// They share no parent: under a common one, a test process deleting it
/// once empty raced another creating its key below it, whose create then
/// failed (`ERROR_KEY_DELETED`, or `ERROR_FILE_NOT_FOUND` on the CI runner).
const SCRATCH: &str = r"Software\LiveChat.test";

/// The redirection is process-wide: one fake HKLM at a time.
static LOCK: Mutex<()> = Mutex::new(());

/// HKLM of this process, redirected until dropped; the scratch key is
/// deleted on drop, even after a failed assertion.
pub struct Hklm {
    root: HKEY,
    path: String,
    _lock: MutexGuard<'static, ()>,
}

impl Hklm {
    pub fn new() -> Hklm {
        let lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let path = scratch_path();
        let root = create_scratch(&path);
        // SAFETY: redirects this process's HKLM to the open scratch key.
        let redirected = unsafe { RegOverridePredefKey(HKEY_LOCAL_MACHINE, Some(root)) };
        assert!(redirected.is_ok(), "redirect HKLM: {redirected:?}");
        Hklm {
            root,
            path,
            _lock: lock,
        }
    }
}

/// For a test that reads the real HKLM (the known folders): waits until no
/// fake one is in place, and keeps it so.
pub fn real_hklm() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drop for Hklm {
    fn drop(&mut self) {
        // SAFETY: undoes `new` on the handle it opened.
        unsafe {
            let _restored = RegOverridePredefKey(HKEY_LOCAL_MACHINE, None);
            let _closed = RegCloseKey(self.root);
        }
        delete_scratch(&self.path);
    }
}

/// A scratch key path no other fake HKLM uses, of this process or another.
fn scratch_path() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "{SCRATCH}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Creates scratch key `path` under HKCU and returns it open.
fn create_scratch(path: &str) -> HKEY {
    let mut root = HKEY::default();
    // SAFETY: `root` receives the handle; the string lives for the call.
    let created = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_ALL_ACCESS,
            None,
            &mut root,
            None,
        )
    };
    assert!(created.is_ok(), "create HKCU\\{path}: {created:?}");
    root
}

/// Deletes scratch key `path` and what it holds, and nothing else.
fn delete_scratch(path: &str) {
    // SAFETY: deletes keys of HKCU by path; the strings live for the calls.
    unsafe {
        let _deleted = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(path));
        let _deleted = RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(path));
    }
}

/// A capture endpoint as Windows lists it: `FxProperties` with `fx` (no
/// key for `None`), `Properties` with `props`.
pub fn endpoint(guid: &str, fx: Option<&[(&str, Value)]>, props: &[(&str, Value)]) {
    let base = endpoint_path(guid);
    let properties = registry::open(&format!(r"{base}\Properties"), Mode::Write)
        .unwrap()
        .unwrap();
    for (name, value) in props {
        properties.set(name, value).unwrap();
    }
    if let Some(fx) = fx {
        let key = registry::open(&format!(r"{base}\FxProperties"), Mode::Write)
            .unwrap()
            .unwrap();
        for (name, value) in fx {
            key.set(name, value).unwrap();
        }
    }
}

/// A capture endpoint whose key refuses new subkeys: Windows keeps a
/// volatile key in memory only and creates no persistent key under it, so
/// writing its `FxProperties` fails.
pub fn locked_endpoint(guid: &str) {
    let path = endpoint_path(guid);
    let parent = path.rsplit_once('\\').unwrap().0;
    drop(registry::open(parent, Mode::Write).unwrap());
    let mut key = HKEY::default();
    // SAFETY: `key` receives the handle, closed right after.
    let created = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(path.as_str()),
            None,
            PCWSTR::null(),
            REG_OPTION_VOLATILE,
            KEY_ALL_ACCESS,
            None,
            &mut key,
            None,
        )
    };
    assert!(created.is_ok(), "create volatile {path}: {created:?}");
    // SAFETY: closes the handle opened above.
    let _closed = unsafe { RegCloseKey(key) };
}

/// Removes capture endpoint `guid`, as when its device is gone for good.
pub fn remove_endpoint(guid: &str) {
    // SAFETY: deletes a key tree of the redirected HKLM by path.
    let status = unsafe {
        RegDeleteTreeW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(endpoint_path(guid).as_str()),
        )
    };
    assert!(status.is_ok(), "remove endpoint {guid}: {status:?}");
}

/// A `REG_MULTI_SZ` of `items`.
pub fn list(items: &[&str]) -> Value {
    Value::multi_sz(&items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
}

/// True when this process runs elevated.
pub fn elevated() -> bool {
    let mut token = HANDLE::default();
    // SAFETY: queries our own token into a structure of the right size.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).unwrap();
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            u32::try_from(size_of::<TOKEN_ELEVATION>()).unwrap(),
            &mut len,
        )
        .unwrap();
        drop(CloseHandle(token));
        elevation.TokenIsElevated != 0
    }
}

mod tests {
    use super::{create_scratch, delete_scratch, scratch_path};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };
    use windows_core::HSTRING;

    fn exists(path: &str) -> bool {
        let mut key = HKEY::default();
        // SAFETY: `key` receives the handle, closed right after.
        let opened = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(path),
                None,
                KEY_READ,
                &mut key,
            )
        };
        if opened.is_ok() {
            // SAFETY: closes the handle opened above.
            let _closed = unsafe { RegCloseKey(key) };
        }
        opened.is_ok()
    }

    /// nextest runs each test in a process of its own, each with its fake
    /// HKLM: one test cleaning up its scratch key must not pull the ground
    /// from under another creating its own. Two threads stand for two such
    /// test processes: they share no lock, only the registry. Each key is
    /// gone once cleaned up: nothing is left behind on the PC.
    #[test]
    fn a_fake_hklm_is_made_while_another_is_cleaned_up() {
        const ROUNDS: usize = 2_000;
        let test_process = || {
            for _ in 0..ROUNDS {
                let path = scratch_path();
                let root = create_scratch(&path);
                // SAFETY: closes the handle `create_scratch` opened.
                let _closed = unsafe { RegCloseKey(root) };
                delete_scratch(&path);
                assert!(!exists(&path), "HKCU\\{path} left behind");
            }
        };
        std::thread::scope(|s| {
            let first = s.spawn(test_process);
            let second = s.spawn(test_process);
            first.join().unwrap();
            second.join().unwrap();
        });
    }
}
