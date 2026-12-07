//! The push-to-talk key, by its physical position: the board records it as
//! a `KeyboardEvent.code` (`"KeyV"`, `"F13"`, `"ControlRight"`…), which
//! names a key by where it sits whatever the layout, as a scan code does.
//! [`scan_code`] gives the scan code (set 1) and whether it is an extended
//! key, as `SendInput` wants it. Every OS: the table is plain data.

/// A key as `SendInput` presses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScanKey {
    /// Scan code (set 1), without the `0xE0` prefix.
    pub scan: u16,
    /// The key is sent with the `0xE0` prefix (right-hand modifiers,
    /// navigation keys, the numeric keypad's Enter and divide).
    pub extended: bool,
}

const fn key(scan: u16) -> ScanKey {
    ScanKey {
        scan,
        extended: false,
    }
}

const fn extended(scan: u16) -> ScanKey {
    ScanKey {
        scan,
        extended: true,
    }
}

/// Every key the push-to-talk accepts, by `KeyboardEvent.code`.
const KEYS: &[(&str, ScanKey)] = &[
    ("Escape", key(0x01)),
    ("Digit1", key(0x02)),
    ("Digit2", key(0x03)),
    ("Digit3", key(0x04)),
    ("Digit4", key(0x05)),
    ("Digit5", key(0x06)),
    ("Digit6", key(0x07)),
    ("Digit7", key(0x08)),
    ("Digit8", key(0x09)),
    ("Digit9", key(0x0A)),
    ("Digit0", key(0x0B)),
    ("Minus", key(0x0C)),
    ("Equal", key(0x0D)),
    ("Backspace", key(0x0E)),
    ("Tab", key(0x0F)),
    ("KeyQ", key(0x10)),
    ("KeyW", key(0x11)),
    ("KeyE", key(0x12)),
    ("KeyR", key(0x13)),
    ("KeyT", key(0x14)),
    ("KeyY", key(0x15)),
    ("KeyU", key(0x16)),
    ("KeyI", key(0x17)),
    ("KeyO", key(0x18)),
    ("KeyP", key(0x19)),
    ("BracketLeft", key(0x1A)),
    ("BracketRight", key(0x1B)),
    ("Enter", key(0x1C)),
    ("ControlLeft", key(0x1D)),
    ("KeyA", key(0x1E)),
    ("KeyS", key(0x1F)),
    ("KeyD", key(0x20)),
    ("KeyF", key(0x21)),
    ("KeyG", key(0x22)),
    ("KeyH", key(0x23)),
    ("KeyJ", key(0x24)),
    ("KeyK", key(0x25)),
    ("KeyL", key(0x26)),
    ("Semicolon", key(0x27)),
    ("Quote", key(0x28)),
    ("Backquote", key(0x29)),
    ("ShiftLeft", key(0x2A)),
    ("Backslash", key(0x2B)),
    ("KeyZ", key(0x2C)),
    ("KeyX", key(0x2D)),
    ("KeyC", key(0x2E)),
    ("KeyV", key(0x2F)),
    ("KeyB", key(0x30)),
    ("KeyN", key(0x31)),
    ("KeyM", key(0x32)),
    ("Comma", key(0x33)),
    ("Period", key(0x34)),
    ("Slash", key(0x35)),
    ("ShiftRight", key(0x36)),
    ("NumpadMultiply", key(0x37)),
    ("AltLeft", key(0x38)),
    ("Space", key(0x39)),
    ("CapsLock", key(0x3A)),
    ("F1", key(0x3B)),
    ("F2", key(0x3C)),
    ("F3", key(0x3D)),
    ("F4", key(0x3E)),
    ("F5", key(0x3F)),
    ("F6", key(0x40)),
    ("F7", key(0x41)),
    ("F8", key(0x42)),
    ("F9", key(0x43)),
    ("F10", key(0x44)),
    ("ScrollLock", key(0x46)),
    ("Numpad7", key(0x47)),
    ("Numpad8", key(0x48)),
    ("Numpad9", key(0x49)),
    ("NumpadSubtract", key(0x4A)),
    ("Numpad4", key(0x4B)),
    ("Numpad5", key(0x4C)),
    ("Numpad6", key(0x4D)),
    ("NumpadAdd", key(0x4E)),
    ("Numpad1", key(0x4F)),
    ("Numpad2", key(0x50)),
    ("Numpad3", key(0x51)),
    ("Numpad0", key(0x52)),
    ("NumpadDecimal", key(0x53)),
    ("IntlBackslash", key(0x56)),
    ("F11", key(0x57)),
    ("F12", key(0x58)),
    ("F13", key(0x64)),
    ("F14", key(0x65)),
    ("F15", key(0x66)),
    ("F16", key(0x67)),
    ("F17", key(0x68)),
    ("F18", key(0x69)),
    ("F19", key(0x6A)),
    ("F20", key(0x6B)),
    ("F21", key(0x6C)),
    ("F22", key(0x6D)),
    ("F23", key(0x6E)),
    ("F24", key(0x76)),
    ("NumpadEnter", extended(0x1C)),
    ("ControlRight", extended(0x1D)),
    ("NumpadDivide", extended(0x35)),
    ("AltRight", extended(0x38)),
    ("Home", extended(0x47)),
    ("ArrowUp", extended(0x48)),
    ("PageUp", extended(0x49)),
    ("ArrowLeft", extended(0x4B)),
    ("ArrowRight", extended(0x4D)),
    ("End", extended(0x4F)),
    ("ArrowDown", extended(0x50)),
    ("PageDown", extended(0x51)),
    ("Insert", extended(0x52)),
    ("Delete", extended(0x53)),
    ("MetaLeft", extended(0x5B)),
    ("MetaRight", extended(0x5C)),
    ("ContextMenu", extended(0x5D)),
];

/// The scan code of a `KeyboardEvent.code`; `None` for a key the
/// push-to-talk does not take (a media key, a mouse button, a typo).
pub fn scan_code(code: &str) -> Option<ScanKey> {
    KEYS.iter()
        .find(|(name, _)| *name == code)
        .map(|&(_, key)| key)
}

/// Every `KeyboardEvent.code` the push-to-talk takes.
pub fn known_codes() -> impl Iterator<Item = &'static str> {
    KEYS.iter().map(|&(name, _)| name)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn letters_and_digits_sit_where_the_keyboard_has_them() {
        // The first letter row, and the row of digits.
        let row: Vec<u16> = ["KeyQ", "KeyW", "KeyE", "KeyR", "KeyT", "KeyY"]
            .iter()
            .map(|code| scan_code(code).map(|key| key.scan).unwrap_or(0))
            .collect();
        assert_eq!(row, [0x10, 0x11, 0x12, 0x13, 0x14, 0x15]);
        assert_eq!(scan_code("Digit1"), Some(key(0x02)));
        assert_eq!(scan_code("Digit0"), Some(key(0x0B)));
        assert_eq!(scan_code("KeyV"), Some(key(0x2F)));
        assert_eq!(scan_code("F12"), Some(key(0x58)));
        assert_eq!(scan_code("F24"), Some(key(0x76)));
    }

    #[test]
    fn right_hand_modifiers_and_navigation_keys_are_extended() {
        assert_eq!(scan_code("ControlLeft"), Some(key(0x1D)));
        assert_eq!(scan_code("ControlRight"), Some(extended(0x1D)));
        assert_eq!(scan_code("AltRight"), Some(extended(0x38)));
        assert_eq!(scan_code("NumpadEnter"), Some(extended(0x1C)));
        assert_eq!(scan_code("Enter"), Some(key(0x1C)));
        assert_eq!(scan_code("ArrowUp"), Some(extended(0x48)));
        assert_eq!(scan_code("Numpad8"), Some(key(0x48)));
    }

    #[test]
    fn unknown_codes_are_refused() {
        for code in ["", "keyv", "MediaPlayPause", "Mouse4", "KeyV "] {
            assert_eq!(scan_code(code), None, "{code:?}");
        }
    }

    #[test]
    fn every_key_is_listed_once_with_its_own_scan_code() {
        let names: HashSet<&str> = known_codes().collect();
        assert_eq!(names.len(), KEYS.len(), "a code listed twice");
        let keys: HashSet<ScanKey> = KEYS.iter().map(|&(_, key)| key).collect();
        assert_eq!(keys.len(), KEYS.len(), "two codes share a scan code");
        assert!(KEYS.iter().all(|(_, key)| key.scan > 0 && key.scan < 0x80));
    }
}
