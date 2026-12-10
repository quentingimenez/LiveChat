//! What plays sound on this PC: the audio sessions of every active render
//! endpoint, and the processes behind them (their parent and executable),
//! for the replay recorder's process loopbacks; and who uses a microphone
//! (its sessions), for the soundboard's test chime.
#![allow(unsafe_code)]

use windows::core::{Interface, HSTRING, PWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    eRender, AudioSessionStateActive, AudioSessionStateExpired, IAudioSessionControl2,
    IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::com::ComScope;

/// One audio session of an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioSession {
    /// The process that opened it (never 0: the system sounds are left out).
    pub pid: u32,
    /// It is playing now (an inactive session has a stream open, silent).
    pub active: bool,
}

/// The active render endpoints (outputs) of this PC: none on a machine
/// without sound (a CI runner).
#[cfg(test)]
pub(crate) fn active_outputs() -> Result<u32, String> {
    let _com = ComScope::new(COINIT_MULTITHREADED);
    // SAFETY: COM is initialised on this thread for the whole function;
    // every interface is released when dropped.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.message())?;
        enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .and_then(|endpoints| endpoints.GetCount())
            .map_err(|e| e.message())
    }
}

/// The sessions of every active render endpoint, expired ones left out. A
/// process playing on two outputs has two sessions.
pub fn render_sessions() -> Result<Vec<AudioSession>, String> {
    let _com = ComScope::new(COINIT_MULTITHREADED);
    // SAFETY: COM is initialised on this thread for the whole function;
    // every interface is released when dropped.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.message())?;
        let endpoints = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| e.message())?;
        let count = endpoints.GetCount().map_err(|e| e.message())?;
        let mut sessions = Vec::new();
        for index in 0..count {
            let Ok(device) = endpoints.Item(index) else {
                continue;
            };
            // An output whose sessions cannot be listed has none to give.
            if let Err(error) = device_sessions(&device, &mut sessions) {
                tracing::debug!(error = %error.message(), "sessions d'une sortie illisibles");
            }
        }
        Ok(sessions)
    }
}

/// The sessions of the capture endpoint `endpoint_id` (a microphone, as
/// `IMMDevice::GetId` names it), expired ones left out. No microphone is
/// opened.
pub fn capture_sessions(endpoint_id: &str) -> Result<Vec<AudioSession>, String> {
    let _com = ComScope::new(COINIT_MULTITHREADED);
    // SAFETY: COM is initialised on this thread for the whole function;
    // every interface is released when dropped.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.message())?;
        let device = enumerator
            .GetDevice(&HSTRING::from(endpoint_id))
            .map_err(|e| e.message())?;
        let mut sessions = Vec::new();
        device_sessions(&device, &mut sessions).map_err(|e| e.message())?;
        Ok(sessions)
    }
}

/// Adds the sessions of `device` to `sessions`, expired ones and the
/// system's (process 0) left out; a session that cannot be read is skipped.
///
/// # Safety
/// COM must be initialised on this thread.
unsafe fn device_sessions(
    device: &IMMDevice,
    sessions: &mut Vec<AudioSession>,
) -> windows::core::Result<()> {
    let manager = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)?;
    let list = manager.GetSessionEnumerator()?;
    let total = list.GetCount()?;
    for position in 0..total {
        let Ok(control) = list.GetSession(position) else {
            continue;
        };
        let Ok(state) = control.GetState() else {
            continue;
        };
        if state == AudioSessionStateExpired {
            continue;
        }
        let Ok(control) = control.cast::<IAudioSessionControl2>() else {
            continue;
        };
        match control.GetProcessId() {
            Ok(pid) if pid != 0 => sessions.push(AudioSession {
                pid,
                active: state == AudioSessionStateActive,
            }),
            _ => {}
        }
    }
    Ok(())
}

/// One running process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    /// Its parent when it started (that process may be gone since, and its
    /// id reused).
    pub parent: u32,
    /// The executable's file name.
    pub exe: String,
}

/// Every running process.
pub fn processes() -> Result<Vec<ProcessEntry>, String> {
    // SAFETY: the snapshot handle is closed once below; the entry is a
    // plain struct sized by `dwSize` as the API requires.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).map_err(|e| e.message())?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut list = Vec::new();
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let name = &entry.szExeFile;
            let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            list.push(ProcessEntry {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                exe: String::from_utf16_lossy(name.get(..len).unwrap_or_default()),
            });
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        drop(CloseHandle(snapshot));
        Ok(list)
    }
}

/// The full path of the executable of process `pid`, when this user may
/// query it (not for protected or elevated processes of other users).
pub fn process_path(pid: u32) -> Option<String> {
    // SAFETY: the process handle is closed once below; the buffer and its
    // length describe the same memory.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let named = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        drop(CloseHandle(handle));
        let path = buffer.get(..len as usize)?;
        named.then(|| String::from_utf16_lossy(path))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use windows::Win32::Media::Audio::{eConsole, IAudioClient, AUDCLNT_SHAREMODE_SHARED};
    use windows::Win32::System::Com::CoTaskMemFree;

    use super::*;

    #[test]
    fn this_process_is_listed_with_its_parent_and_executable() {
        let own = std::process::id();
        let list = processes().unwrap();
        let me = list.iter().find(|p| p.pid == own).expect("this process");
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_string_lossy();
        assert!(me.exe.eq_ignore_ascii_case(&name), "{} vs {name}", me.exe);
        assert_ne!(me.parent, own, "a process is not its own parent");
        assert!(
            list.iter().any(|p| p.pid == me.parent),
            "parent {} missing",
            me.parent
        );
        assert!(list.len() > 5, "{} processes", list.len());
    }

    #[test]
    fn the_path_of_this_process_is_its_executable() {
        let path = process_path(std::process::id()).unwrap();
        let exe = std::env::current_exe().unwrap();
        assert!(
            path.eq_ignore_ascii_case(&exe.to_string_lossy()),
            "{path} vs {}",
            exe.display()
        );
        // The idle process cannot be opened.
        assert_eq!(process_path(0), None);
    }

    /// A started output stream of this process on the default output,
    /// with nothing ever written to it: Windows counts a session for the
    /// process, and nothing is heard.
    struct SilentOutput {
        client: IAudioClient,
        _com: ComScope,
    }

    impl SilentOutput {
        fn open() -> Option<SilentOutput> {
            let com = ComScope::new(COINIT_MULTITHREADED);
            // SAFETY: COM is initialised on this thread while `com` lives;
            // the mix format is freed once, after `Initialize` copied it.
            unsafe {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
                let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
                let client = device.Activate::<IAudioClient>(CLSCTX_ALL, None).ok()?;
                let format = client.GetMixFormat().ok()?;
                let initialized =
                    client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, format, None);
                CoTaskMemFree(Some(format.cast_const().cast()));
                initialized.ok()?;
                client.Start().ok()?;
                Some(SilentOutput { client, _com: com })
            }
        }
    }

    impl Drop for SilentOutput {
        fn drop(&mut self) {
            // SAFETY: the client was started on this thread.
            drop(unsafe { self.client.Stop() });
        }
    }

    #[test]
    fn the_sessions_of_a_microphone_are_listed_without_opening_it() {
        // A made-up ID names no microphone.
        for id in [
            "{0.0.1.00000000}.{00000000-0000-0000-0000-000000000000}",
            "not an endpoint",
        ] {
            assert!(capture_sessions(id).is_err(), "{id}");
        }
        // The default microphone, when there is one: this process never
        // opened it.
        let Some(id) = crate::default_capture_endpoint() else {
            return;
        };
        let own = std::process::id();
        let sessions = capture_sessions(&id).unwrap();
        assert!(
            sessions.iter().all(|s| s.pid != 0 && s.pid != own),
            "{sessions:?}"
        );
    }

    #[test]
    fn this_process_has_a_session_once_it_opens_an_output() {
        // The machine may have no audio output (a CI runner): nothing to
        // check there.
        if active_outputs().unwrap_or(0) == 0 {
            return;
        }
        let _output = crate::one_output_at_a_time();
        let own = std::process::id();
        // Windows keeps the session of a stream another test closed, idle.
        let before = render_sessions().unwrap();
        assert!(before
            .iter()
            .all(|s| s.pid != 0 && !(s.pid == own && s.active)));
        let output = SilentOutput::open().unwrap();
        let mut active = false;
        for _ in 0..50 {
            let sessions = render_sessions().unwrap();
            assert!(sessions.iter().all(|s| s.pid != 0));
            if sessions.iter().any(|s| s.pid == own && s.active) {
                active = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(output);
        assert!(active, "no active session for this process");
    }
}
