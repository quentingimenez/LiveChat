//! Settings the setup helper writes under `HKLM\SOFTWARE\LiveChat\MicApo`,
//! read at each stream start (never on the real-time path), and the name of
//! the private section the tests use.

use lc_mic_ring::is_valid_sid;

/// Environment variable naming a private test section. Only a process
/// that loads the DLL itself (the tests) can set it: audiodg runs with the
/// system environment, which only administrators change.
pub const TEST_SECTION_ENV: &str = "LC_MIC_APO_TEST_SECTION";

/// Every test section name starts with this (session namespace, never the
/// global one of the real section).
pub const TEST_SECTION_PREFIX: &str = r"Local\LiveChat.MicRing.test.";

/// Longest accepted test section name.
const MAX_TEST_SECTION_NAME: usize = 128;

/// What the APO reads from the registry.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Config {
    /// Kill switch: the APO passes the microphone through untouched.
    pub disabled: bool,
    /// The user whose overlay may open the section; `None` when missing or
    /// malformed (the SID is pasted into SDDL).
    pub user_sid: Option<String>,
}

impl Config {
    /// From the raw registry values (`None` = value absent).
    pub fn from_values(disabled: Option<u32>, user_sid: Option<&str>) -> Config {
        Config {
            disabled: disabled.is_some_and(|value| value != 0),
            user_sid: user_sid.filter(|sid| is_valid_sid(sid)).map(str::to_owned),
        }
    }
}

/// The test section name from `TEST_SECTION_ENV`, when it is a well-formed
/// private name: the prefix, then 1 or more ASCII letters, digits, `-` or
/// `_`, at most `MAX_TEST_SECTION_NAME` bytes in all.
pub fn test_section_name(value: Option<&str>) -> Option<&str> {
    value.filter(|name| {
        name.len() <= MAX_TEST_SECTION_NAME
            && name.strip_prefix(TEST_SECTION_PREFIX).is_some_and(|rest| {
                !rest.is_empty()
                    && rest
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
    })
}
