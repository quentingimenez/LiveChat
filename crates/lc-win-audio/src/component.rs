//! The microphone the soundboard's LiveChat component is on, from the
//! record its helper keeps (`HKLM\SOFTWARE\LiveChat\MicApo`, readable
//! without administrator rights): the replay recorder reads that one from
//! the component's copy, without the soundboard's sounds.
#![allow(unsafe_code)]

use lc_mic_ring::install::{REGISTRY_KEY, VALUE_ENDPOINT};
use windows::core::HSTRING;
use windows::Win32::System::Registry::{RegGetValueW, HKEY, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};

/// The capture endpoint ID the component is installed on; `None` when it
/// is not installed, or its record cannot be read.
pub fn soundboard_endpoint() -> Option<String> {
    endpoint_under(HKEY_LOCAL_MACHINE)
}

/// The `Endpoint` value of the component's record under `root`.
fn endpoint_under(root: HKEY) -> Option<String> {
    let key = HSTRING::from(REGISTRY_KEY);
    let value = HSTRING::from(VALUE_ENDPOINT);
    let mut bytes = 0u32;
    // SAFETY: an out-pointer to a local; no buffer: only the size is asked.
    unsafe {
        RegGetValueW(
            root,
            &key,
            &value,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    }
    .ok()
    .ok()?;
    let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
    let mut written = u32::try_from(buffer.len() * 2).ok()?;
    // SAFETY: `buffer` holds `written` bytes, and `RegGetValueW` writes at
    // most that many (it refuses a value grown since).
    unsafe {
        RegGetValueW(
            root,
            &key,
            &value,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut written),
        )
    }
    .ok()
    .ok()?;
    let read = buffer.get(..(written as usize) / 2)?;
    let end = read
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(read.len());
    String::from_utf16(read.get(..end)?)
        .ok()
        .filter(|id| !id.is_empty())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW, HKEY_CURRENT_USER,
        KEY_ALL_ACCESS, REG_DWORD, REG_OPTION_VOLATILE, REG_SZ, REG_VALUE_TYPE,
    };

    use super::*;

    /// A volatile key of the user's own, deleted when dropped: the test
    /// never touches the machine's record.
    struct Root {
        name: HSTRING,
        key: HKEY,
    }

    impl Root {
        fn new(test: &str) -> Root {
            let name = HSTRING::from(format!(
                r"Software\LiveChat-test-{}-{test}",
                std::process::id()
            ));
            Root {
                key: create(HKEY_CURRENT_USER, &name),
                name,
            }
        }

        /// Writes the record's `Endpoint` value as `kind`.
        fn record(&self, kind: REG_VALUE_TYPE, data: &[u8]) {
            let record = create(self.key, &HSTRING::from(REGISTRY_KEY));
            // SAFETY: an open key and a buffer of the size given.
            let set = unsafe {
                RegSetValueExW(
                    record,
                    &HSTRING::from(VALUE_ENDPOINT),
                    None,
                    kind,
                    Some(data),
                )
            };
            close(record);
            set.ok().unwrap();
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            close(self.key);
            // SAFETY: the key this test created, deleted with what it holds.
            let _deleted = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &self.name) };
        }
    }

    /// Closes a key `create` opened, once.
    fn close(key: HKEY) {
        // SAFETY: an open key of this test, closed once.
        let _closed = unsafe { RegCloseKey(key) };
    }

    fn create(parent: HKEY, path: &HSTRING) -> HKEY {
        let mut key = HKEY::default();
        // SAFETY: an open parent key and an out-pointer to a local.
        unsafe {
            RegCreateKeyExW(
                parent,
                path,
                None,
                None,
                REG_OPTION_VOLATILE,
                KEY_ALL_ACCESS,
                None,
                &mut key,
                None,
            )
        }
        .ok()
        .unwrap();
        key
    }

    /// `text` as a `REG_SZ`: UTF-16 with its terminating zero.
    fn sz(text: &str) -> Vec<u8> {
        text.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    /// A microphone as Windows names it (a made-up ID).
    const COMPONENT: &str = "{0.0.1.00000000}.{00000000-0000-4000-8000-0000000000c1}";

    #[test]
    fn the_component_is_found_on_the_microphone_its_record_names() {
        let root = Root::new("found");
        root.record(REG_SZ, &sz(COMPONENT));
        assert_eq!(endpoint_under(root.key).as_deref(), Some(COMPONENT));
    }

    #[test]
    fn without_a_record_the_component_is_on_no_microphone() {
        let root = Root::new("missing");
        assert_eq!(endpoint_under(root.key), None);
        // The key without its value.
        close(create(root.key, &HSTRING::from(REGISTRY_KEY)));
        assert_eq!(endpoint_under(root.key), None);
    }

    #[test]
    fn a_record_that_names_no_microphone_is_ignored() {
        let root = Root::new("empty");
        root.record(REG_SZ, &sz(""));
        assert_eq!(endpoint_under(root.key), None);
        let root = Root::new("dword");
        root.record(REG_DWORD, &7u32.to_le_bytes());
        assert_eq!(endpoint_under(root.key), None);
    }
}
