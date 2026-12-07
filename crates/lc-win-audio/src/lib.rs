//! `lc-win-audio`: the Windows audio calls of the overlay, kept out of the
//! overlay crate so that its only `unsafe` stays in `win32.rs`.
//!
//! - [`args`] (every OS): quoting of a Windows command line, for the
//!   elevated run of the microphone helper.
//! - Windows only: the active capture endpoints ([`capture_devices`]), the
//!   user's SID ([`current_user_sid`]), an elevated run that waits for the
//!   exit code ([`run_elevated`]), and [`MicLink`], the overlay's end of the
//!   microphone APO's shared section (`lc-mic-ring`), with
//!   [`LocalSection`] standing in for the APO's section in tests.

pub mod args;

#[cfg(windows)]
mod com;
#[cfg(windows)]
mod devices;
#[cfg(windows)]
mod elevate;
#[cfg(windows)]
mod link;
#[cfg(windows)]
mod token;

#[cfg(windows)]
pub use devices::{capture_devices, CaptureDevice};
#[cfg(windows)]
pub use elevate::{run_elevated, Elevated};
#[cfg(windows)]
pub use link::{now_ms, LinkError, LocalSection, MicLink};
#[cfg(windows)]
pub use token::current_user_sid;
