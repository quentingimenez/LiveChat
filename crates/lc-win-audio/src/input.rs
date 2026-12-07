//! The push-to-talk key, pressed and released with `SendInput` by scan
//! code (games and voice applications read scan codes, not virtual keys),
//! and read with `GetAsyncKeyState`.
//!
//! Limits, which the settings tell the user: a window run as administrator
//! ignores keys simulated from a standard process (UIPI), and some
//! anti-cheats ignore simulated keys altogether.
#![allow(unsafe_code)]

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    MAPVK_VSC_TO_VK_EX, VIRTUAL_KEY,
};

use crate::keys::ScanKey;

/// The `INPUT` that presses or releases `key`.
pub(crate) fn keyboard_input(key: ScanKey, down: bool) -> INPUT {
    let mut flags: KEYBD_EVENT_FLAGS = KEYEVENTF_SCANCODE;
    if key.extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: key.scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Presses (`down`) or releases `key` for the window in the foreground.
pub fn send_key(key: ScanKey, down: bool) -> Result<(), String> {
    let inputs = [keyboard_input(key, down)];
    // SAFETY: one well-formed keyboard input, its size given.
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 1 {
        Ok(())
    } else {
        Err(windows::core::Error::from_thread().message())
    }
}

/// The virtual key of `key` on the current layout (0 when none).
fn virtual_key(key: ScanKey) -> u32 {
    let scan = u32::from(key.scan) | if key.extended { 0xE000 } else { 0 };
    // SAFETY: plain call.
    unsafe { MapVirtualKeyW(scan, MAPVK_VSC_TO_VK_EX) }
}

/// `key` reads down now (whoever pressed it).
pub fn key_down(key: ScanKey) -> bool {
    // SAFETY: plain call.
    reads_down(virtual_key(key), |vk| unsafe { GetAsyncKeyState(vk) })
}

/// The virtual key `vk` is down now by `state` (`GetAsyncKeyState`: the
/// high bit; the low one only says it was pressed since the last call). A
/// key with no virtual key on the layout (0) never reads down.
fn reads_down(vk: u32, state: impl FnOnce(i32) -> i16) -> bool {
    match i32::try_from(vk) {
        Ok(0) | Err(_) => false,
        Ok(vk) => state(vk) < 0,
    }
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;

    // `send_key` is never called here: it would type on the user's
    // desktop. Only the input it would send is checked.

    fn flags(input: &INPUT) -> KEYBD_EVENT_FLAGS {
        // SAFETY: built as a keyboard input by `keyboard_input`.
        unsafe { input.Anonymous.ki.dwFlags }
    }

    fn scan(input: &INPUT) -> u16 {
        // SAFETY: as above.
        unsafe { input.Anonymous.ki.wScan }
    }

    #[test]
    fn a_key_goes_down_then_up_by_its_scan_code() {
        let v = ScanKey {
            scan: 0x2F,
            extended: false,
        };
        let down = keyboard_input(v, true);
        let up = keyboard_input(v, false);
        assert_eq!(down.r#type, INPUT_KEYBOARD);
        assert_eq!(scan(&down), 0x2F);
        assert_eq!(flags(&down), KEYEVENTF_SCANCODE);
        assert_eq!(flags(&up), KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
        // SAFETY: as above.
        assert_eq!(unsafe { down.Anonymous.ki.wVk }, VIRTUAL_KEY(0));
    }

    #[test]
    fn an_extended_key_carries_its_prefix_both_ways() {
        let right_control = ScanKey {
            scan: 0x1D,
            extended: true,
        };
        let both = KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY;
        assert_eq!(flags(&keyboard_input(right_control, true)), both);
        assert_eq!(
            flags(&keyboard_input(right_control, false)),
            both | KEYEVENTF_KEYUP
        );
    }

    #[test]
    fn a_key_reads_down_by_the_high_bit_of_its_state() {
        let state = |value: i16| {
            move |vk: i32| {
                assert_eq!(vk, 0x87);
                value
            }
        };
        assert!(reads_down(0x87, state(i16::MIN)));
        assert!(reads_down(0x87, state(-1)));
        // Pressed since the last call only, or up.
        assert!(!reads_down(0x87, state(1)));
        assert!(!reads_down(0x87, state(0)));
        // No virtual key: the state is not even read.
        let unread = |_: i32| -> i16 { panic!("read the state of no key") };
        assert!(!reads_down(0, unread));
        assert!(!reads_down(u32::MAX, unread));
    }

    #[test]
    fn keys_map_to_their_virtual_key() {
        // F24 exists on every layout and nobody holds it.
        let f24 = crate::keys::scan_code("F24").map(virtual_key);
        assert_eq!(f24, Some(0x87));
        assert!(!crate::keys::scan_code("F24").is_some_and(key_down));
        assert_eq!(
            virtual_key(ScanKey {
                scan: 0x7F,
                extended: true
            }),
            0
        );
    }
}
