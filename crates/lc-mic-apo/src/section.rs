//! The shared section and the registry settings (Windows).
//!
//! The section is created by the first stream that mixes and stays for the
//! life of audiodg: its handle is never closed, because a named object
//! loses its name when its last handle closes, even while a view stays
//! mapped (P0 finding). Creation is retried at each stream start while it
//! fails (no user SID yet, kill switch on), never on the real-time path.
#![allow(unsafe_code)]

use std::sync::{Mutex, PoisonError};

use lc_mic_ring::atomic::AtomicU32;
use lc_mic_ring::install::{REGISTRY_KEY, VALUE_DISABLED, VALUE_USER_SID};
use lc_mic_ring::{
    section_sddl, Header, View, RINGS_SAMPLES, RING_OFFSET, SECTION_BYTES, SECTION_NAME,
    TAP_OFFSET, TAP_SAMPLES,
};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, HLOCAL,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, FILE_MAP_ALL_ACCESS, PAGE_READWRITE,
};
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};
use windows_core::{BOOL, HSTRING};

use crate::config::{test_section_name, Config, TEST_SECTION_ENV};
use crate::log::log;

/// Base address of the mapped view, once created (never unmapped).
static SECTION: Mutex<Option<usize>> = Mutex::new(None);

/// The kill switch and the user SID, as the setup helper wrote them.
pub(crate) fn read_config() -> Config {
    let disabled = read_dword(VALUE_DISABLED);
    let sid = read_string(VALUE_USER_SID);
    Config::from_values(disabled, sid.as_deref())
}

/// The section, created on first use. `None` while it cannot be created.
pub(crate) fn get_or_create(config: &Config) -> Option<View<'static>> {
    let mut guard = SECTION.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.is_none() {
        *guard = create(config);
    }
    guard.map(view_at)
}

/// True when process `pid` is proven ended: it exited, or no process has
/// that ID any more. This process, a live one, or one this service may not
/// look at keeps its claims (`lc_mic_ring::free_dead_claims`); a reused ID
/// keeps a dead claim, which is safe. Never on the real-time path.
pub(crate) fn claimer_dead(pid: u32) -> bool {
    // SAFETY: opens a handle to the process, closed below.
    let opened = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    };
    match opened {
        // SAFETY: `handle` is open until closed here.
        Ok(handle) => unsafe {
            let ended = WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
            drop(CloseHandle(handle));
            ended
        },
        // No process has that ID: it ended and nobody holds it any more.
        Err(error) => error.code() == ERROR_INVALID_PARAMETER.to_hresult(),
    }
}

fn read_dword(value: &str) -> Option<u32> {
    let mut data = 0u32;
    let mut len = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
    // SAFETY: `data` is a writable u32 and `len` its size in bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(REGISTRY_KEY),
            &HSTRING::from(value),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast()),
            Some(&mut len),
        )
    };
    status.is_ok().then_some(data)
}

fn read_string(value: &str) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut len = u32::try_from(std::mem::size_of_val(&buf)).unwrap_or(0);
    // SAFETY: `buf` is writable for `len` bytes; RegGetValueW terminates it.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(REGISTRY_KEY),
            &HSTRING::from(value),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    if status.is_err() {
        return None;
    }
    let chars = usize::try_from(len)
        .unwrap_or(0)
        .checked_div(2)
        .unwrap_or(0);
    let text: Vec<u16> = buf
        .iter()
        .take(chars)
        .copied()
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16(&text).ok()
}

/// Security descriptor from SDDL, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn from_sddl(sddl: &str) -> Option<Descriptor> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sd` receives a LocalAlloc'd descriptor, freed in `drop`.
        let made = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        };
        match made {
            Ok(()) => Some(Descriptor(sd)),
            Err(e) => {
                log(&format!("section: SDDL refused: {e}"));
                None
            }
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from LocalAlloc and is freed once.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0 .0)));
        }
    }
}

fn create(config: &Config) -> Option<usize> {
    // Tests name a private section of their session; its security is the
    // real one, so they run the SID and descriptor path too.
    let test = std::env::var(TEST_SECTION_ENV).ok();
    let name = test_section_name(test.as_deref()).unwrap_or(SECTION_NAME);
    let Some(sid) = config.user_sid.as_deref() else {
        log("section: no valid user SID registered, the microphone passes through");
        return None;
    };
    let descriptor = Descriptor::from_sddl(&section_sddl(sid)?)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: descriptor.0 .0,
        bInheritHandle: BOOL(0),
    };
    // About 1.5 MiB: the high half of the size is always 0.
    let (high, low) = (0, u32::try_from(SECTION_BYTES).ok()?);
    // SAFETY: a pagefile-backed section; `attributes` outlives the call.
    let made = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            Some(&attributes as *const SECURITY_ATTRIBUTES),
            PAGE_READWRITE,
            high,
            low,
            &HSTRING::from(name),
        )
    };
    // SAFETY: reads the calling thread's last error, right after the call.
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    drop(descriptor);
    let handle = match made {
        Ok(handle) => handle,
        Err(e) => {
            log(&format!("section: CreateFileMappingW {name} failed: {e}"));
            return None;
        }
    };
    // SAFETY: maps the whole section; a smaller existing section fails here.
    let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, SECTION_BYTES) };
    if view.Value.is_null() {
        log(&format!("section: MapViewOfFile {name} failed"));
        // SAFETY: the handle is ours and not used afterwards.
        unsafe {
            drop(CloseHandle(handle));
        }
        return None;
    }
    // `handle` is never closed on purpose (see the module docs).
    let base = view.Value as usize;
    let mapped = view_at(base);
    // A section that outlived the previous audiodg (the overlay holds a
    // handle) keeps its state; a fresh one is initialised.
    let fresh = mapped.check().is_err();
    if fresh {
        mapped.reset();
    }
    log(&format!(
        "section: {name} mapped (existed={existed}, initialised={fresh})"
    ));
    Some(base)
}

fn view_at(base: usize) -> View<'static> {
    let start = base as *const u8;
    // SAFETY: `base` is a live view of `SECTION_BYTES` bytes that is never
    // unmapped. It is page aligned, so the `#[repr(C)]` header (alignment
    // 8) and the rings at their offsets are aligned, and every byte of the
    // section is part of an atomic: concurrent access from the overlay is
    // sound, and zeroed memory is a valid value of every field.
    unsafe {
        let header = &*(start as *const Header);
        let rings =
            std::slice::from_raw_parts(start.add(RING_OFFSET) as *const AtomicU32, RINGS_SAMPLES);
        let tap =
            std::slice::from_raw_parts(start.add(TAP_OFFSET) as *const AtomicU32, TAP_SAMPLES);
        View::new(header, rings, tap)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::os::windows::process::CommandExt as _;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    use super::claimer_dead;

    /// A child that waits for its input to close, with no console at all:
    /// no window, and no console host that would hold it once it ended.
    fn waiting_child() -> Child {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        Command::new("findstr")
            .arg("x")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS)
            .spawn()
            .unwrap()
    }

    /// True once Windows knows no process with ID `pid` (error 87).
    fn unknown(pid: u32) -> bool {
        // SAFETY: opens a handle to the process, closed at once.
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(handle) => {
                // SAFETY: `handle` was just opened.
                drop(unsafe { CloseHandle(handle) });
                false
            }
            Err(error) => error.code() == ERROR_INVALID_PARAMETER.to_hresult(),
        }
    }

    #[test]
    fn only_a_process_proven_ended_is_dead() {
        assert!(!claimer_dead(std::process::id()), "this process is dead");
        // Out of this user's reach (no `SYNCHRONIZE`), or alive: kept.
        assert!(!claimer_dead(4), "the System process is dead");
        let mut child = waiting_child();
        let pid = child.id();
        assert!(!claimer_dead(pid), "a live process is dead");
        // Ended while this process still holds it: the system keeps it.
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(!unknown(pid), "an ended process still held is unknown");
        assert!(claimer_dead(pid), "an ended process still held is alive");
        // Nobody holds it any more: Windows forgets it, once whoever else
        // looked at it (an antivirus) lets it go.
        drop(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !unknown(pid) {
            assert!(
                Instant::now() < deadline,
                "process {pid} still known 10 s after it ended"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(claimer_dead(pid), "a process gone is alive");
        // An ID no process has (IDs are multiples of 4, far below this).
        const NOBODY: u32 = 0xffff_fffc;
        assert!(unknown(NOBODY), "a process has ID {NOBODY:#x}");
        assert!(claimer_dead(NOBODY), "an unknown process is alive");
    }
}
