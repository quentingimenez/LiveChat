//! The SID of the user running the overlay: the microphone helper grants
//! the shared section to it (an elevated helper may run as another account
//! when a standard user types an administrator's password).
#![allow(unsafe_code)]

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `S-1-5-21-…` of the current process's user.
pub fn current_user_sid() -> Result<String, String> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo handle of the current process needs no closing; the
    // token handle is closed below.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|e| e.message())?;
    let sid = user_sid(token);
    // SAFETY: `token` was opened above and is closed once.
    drop(unsafe { CloseHandle(token) });
    sid
}

fn user_sid(token: HANDLE) -> Result<String, String> {
    let mut size = 0u32;
    // SAFETY: a size query; it fails with ERROR_INSUFFICIENT_BUFFER and sets
    // `size`.
    drop(unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut size) });
    if size == 0 {
        return Err("empty token user".to_owned());
    }
    // u64 cells: TOKEN_USER holds a pointer and needs its alignment.
    let cells = usize::try_from(size).unwrap_or(usize::MAX).div_ceil(8);
    let mut buffer = vec![0u64; cells];
    // SAFETY: `buffer` has at least `size` bytes.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        )
    }
    .map_err(|e| e.message())?;
    // SAFETY: the call above filled the buffer with a TOKEN_USER whose SID
    // points into the same buffer, which lives until the end of the function.
    unsafe {
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).map_err(|e| e.message())?;
        let sid = text.to_string().map_err(|e| e.to_string());
        let _freed = LocalFree(Some(HLOCAL(text.0.cast())));
        sid
    }
}
