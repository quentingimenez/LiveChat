//! LiveChat microphone APO: a Windows audio processing object set in the
//! mode effect (MFX) slot of the user's microphone. audiodg.exe loads it
//! and, for every block the applications capture, mixes in the soundboard
//! samples the overlay writes into the shared ring (`lc-mic-ring`).
//!
//! What the P0 spike (`docs/rust/poc-mic-apo-report.md`) fixed:
//!
//! - **MFX slot**: the endpoint effect slot is never instantiated on the
//!   tested capture endpoint; one MFX instance runs per processing mode,
//!   which suits one reader slot per instance;
//! - **aggregatable COM written by hand** (`com`): audiodg aggregates the
//!   APO, and a refused creation breaks the application's microphone;
//! - **the section handle stays open** for the life of audiodg (`section`);
//! - **transparent by default**: no section, no slot, a dead overlay or the
//!   registry kill switch, and the microphone passes through untouched.
//!
//! The real-time path (`APOProcess`) never allocates, waits, logs or
//! panics; `tests/no_alloc.rs` counts allocations around it. The pure parts
//! (format negotiation, settings parsing, log rotation) build and are tested
//! on every OS; the COM server is Windows-only.
//!
//! Bump `lc_mic_ring::install::APO_VERSION` with every change of the DLL's
//! behaviour: installed PCs get a new DLL only when it changes.
#![cfg_attr(
    not(test),
    deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)
)]

pub mod config;
pub mod format;
pub mod log;

#[cfg(windows)]
mod apo;
#[cfg(windows)]
mod com;
#[cfg(windows)]
mod exports;
#[cfg(windows)]
mod section;

#[cfg(windows)]
pub use exports::{DllCanUnloadNow, DllGetClassObject};
