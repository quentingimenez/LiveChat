//! Runs a program as administrator (one UAC prompt) and waits for its exit
//! code. Blocking: the overlay calls it off the main thread.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::path::Path;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
    SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::args;
use crate::com::ComScope;

/// How an elevated run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Elevated {
    /// The program ran; its exit code.
    Exited(i32),
    /// The user refused the UAC prompt.
    Cancelled,
}

/// Runs `exe` with `args` elevated, its console hidden, the UAC prompt
/// owned by the window `parent` (a raw `HWND`, 0 for none), and waits for
/// it to exit.
pub fn run_elevated(exe: &Path, args: &[String], parent: isize) -> Result<Elevated, String> {
    run_with_verb(w!("runas"), exe, args, parent)
}

/// [`run_elevated`] with another shell verb: the tests launch with `open`,
/// which runs the program the same way without a UAC prompt.
fn run_with_verb(
    verb: PCWSTR,
    exe: &Path,
    args: &[String],
    parent: isize,
) -> Result<Elevated, String> {
    // The shell may hand the verb to an extension: it wants an STA.
    let _com = ComScope::new(COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    let file = HSTRING::from(exe.as_os_str());
    let parameters = HSTRING::from(args::join(args));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: u32::try_from(std::mem::size_of::<SHELLEXECUTEINFOW>()).unwrap_or(u32::MAX),
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: HWND(parent as *mut c_void),
        lpVerb: verb,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: `info` and the strings it points to outlive the call.
    if let Err(error) = unsafe { ShellExecuteExW(&mut info) } {
        if error.code() == ERROR_CANCELLED.to_hresult() {
            return Ok(Elevated::Cancelled);
        }
        return Err(error.message());
    }
    let process = info.hProcess;
    if process.is_invalid() {
        return Err("the elevated process gave no handle".to_owned());
    }
    // SAFETY: `process` is a process handle we own (NOCLOSEPROCESS), closed
    // once below.
    unsafe {
        WaitForSingleObject(process, INFINITE);
        let mut code = 0u32;
        let read = GetExitCodeProcess(process, &mut code);
        drop(CloseHandle(process));
        read.map_err(|e| e.message())?;
        Ok(Elevated::Exited(i32::from_ne_bytes(code.to_ne_bytes())))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use windows::core::{w, BOOL};
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
        WM_CLOSE,
    };

    use super::{run_with_verb, Elevated};

    fn cmd() -> PathBuf {
        PathBuf::from(std::env::var("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe")
    }

    fn args(line: &[&str]) -> Vec<String> {
        line.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// Visible top-level windows of this process.
    fn own_windows() -> Vec<HWND> {
        unsafe extern "system" fn each(window: HWND, found: LPARAM) -> BOOL {
            let mut pid = 0u32;
            // SAFETY: `window` comes from EnumWindows; `found` is the Vec
            // below, alive for the whole enumeration.
            unsafe {
                GetWindowThreadProcessId(window, Some(&mut pid as *mut u32));
                if pid == std::process::id() && IsWindowVisible(window).as_bool() {
                    (*(found.0 as *mut Vec<HWND>)).push(window);
                }
            }
            BOOL(1)
        }
        let mut found: Vec<HWND> = Vec::new();
        // SAFETY: the callback only writes to `found` during the call.
        drop(unsafe { EnumWindows(Some(each), LPARAM(&mut found as *mut Vec<HWND> as isize)) });
        found
    }

    /// Runs `run` while closing every window this process shows (an error
    /// box of the shell would wait for a click), and returns their titles.
    fn without_windows<T: Send>(run: impl FnOnce() -> T + Send) -> (T, Vec<String>) {
        let done = AtomicBool::new(false);
        let mut titles = Vec::new();
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let result = run();
                done.store(true, Ordering::Release);
                result
            });
            while !done.load(Ordering::Acquire) {
                for window in own_windows() {
                    let mut text = [0u16; 256];
                    // SAFETY: `window` was listed just above; `text` is ours.
                    let len = unsafe { GetWindowTextW(window, &mut text) };
                    let len = usize::try_from(len).unwrap_or(0).min(text.len());
                    titles.push(String::from_utf16_lossy(&text[..len]));
                    // SAFETY: plain message to a window of this process.
                    drop(unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            worker.join().expect("the run panicked")
        });
        (result, titles)
    }

    #[test]
    fn the_run_waits_for_the_exit_code_with_the_arguments_given() {
        // A script, not `cmd.exe /c`: without its arguments it still ends
        // (exit 0), where a bare `cmd.exe` would wait for input forever.
        struct Script(PathBuf);
        impl Drop for Script {
            fn drop(&mut self) {
                drop(std::fs::remove_file(&self.0));
            }
        }
        let script = Script(
            std::env::temp_dir().join(format!("lc-win-audio-exit-{}.cmd", std::process::id())),
        );
        std::fs::write(&script.0, "@exit %1\r\n").unwrap();
        for code in [7, -2, 0] {
            let result = run_with_verb(w!("open"), &script.0, &args(&[&code.to_string()]), 0);
            assert_eq!(result, Ok(Elevated::Exited(code)));
        }
    }

    #[test]
    fn a_missing_program_is_an_error_shown_to_no_one() {
        let missing = std::env::temp_dir().join("lc-win-audio-no-such-program.exe");
        let (result, windows) = without_windows(|| run_with_verb(w!("open"), &missing, &[], 0));
        assert!(windows.is_empty(), "the shell showed {windows:?}");
        assert!(
            matches!(&result, Err(message) if !message.is_empty()),
            "{result:?}"
        );
    }

    #[test]
    fn the_verb_given_is_the_one_the_shell_runs() {
        // `cmd.exe` has no such verb: were the verb dropped, the default one
        // (open) would run it.
        let (result, windows) = without_windows(|| {
            run_with_verb(w!("lc-no-such-verb"), &cmd(), &args(&["/c", "exit 0"]), 0)
        });
        assert!(windows.is_empty(), "the shell showed {windows:?}");
        assert!(
            matches!(&result, Err(message) if !message.is_empty()),
            "{result:?}"
        );
    }
}
