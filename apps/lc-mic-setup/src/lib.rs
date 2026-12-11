//! `lc-mic-setup`: installs, repairs and removes the LiveChat microphone APO
//! (`lc-mic-apo`). The overlay runs it elevated (one UAC prompt) when the
//! user sets the soundboard up on a microphone, and the overlay's uninstaller
//! runs it to remove the APO.
//!
//! This library holds the parts every OS builds and tests: the command line
//! and exit codes shared with the overlay ([`cli`]), the output of `status`
//! that the overlay reads back ([`status`]), the registry change on the
//! endpoint as pure data ([`plan`]) and the check that the APO runs on the
//! microphones just equipped ([`check`]). The binary applies them to the Windows
//! registry, copies the DLL and restarts the audio services.
#![forbid(unsafe_code)]

pub mod check;
pub mod cli;
pub mod plan;
pub mod status;
