//! A string value of `HKEY_LOCAL_MACHINE`, read without elevation: the
//! overlay follows the progress the elevated microphone helper leaves there.
#![allow(unsafe_code)]

use windows::core::HSTRING;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};

/// The `REG_SZ` value `name` of `HKLM\path`; `None` when the key or the
/// value is missing, of another type, or changed size between the two reads.
pub fn machine_string(path: &str, name: &str) -> Option<String> {
    let (path, name) = (HSTRING::from(path), HSTRING::from(name));
    let mut bytes = 0u32;
    // SAFETY: a size query: no buffer, `bytes` receives the size.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &path,
            &name,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    }
    .ok()
    .ok()?;
    let mut buffer = vec![0u16; usize::try_from(bytes).ok()?.div_ceil(2)];
    // SAFETY: `buffer` holds `bytes` bytes, and `bytes` says so.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &path,
            &name,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    }
    .ok()
    .ok()?;
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16(&buffer[..end]).ok()
}

#[cfg(test)]
mod tests {
    use super::machine_string;

    const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

    #[test]
    fn a_string_of_the_machine_is_read_and_a_missing_one_is_none() {
        let name = machine_string(CURRENT_VERSION, "ProductName");
        assert!(
            name.as_deref()
                .is_some_and(|name| name.starts_with("Windows")),
            "{name:?}"
        );
        assert_eq!(machine_string(CURRENT_VERSION, "LiveChat.missing"), None);
        assert_eq!(machine_string(r"SOFTWARE\LiveChat.missing", "x"), None);
        // A DWORD is not a string.
        assert_eq!(
            machine_string(CURRENT_VERSION, "CurrentMajorVersionNumber"),
            None
        );
    }
}
