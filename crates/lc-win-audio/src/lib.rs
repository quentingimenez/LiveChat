//! `lc-win-audio`: the Windows audio calls of the overlay, kept out of the
//! overlay crate so that its only `unsafe` stays in `win32.rs`.
//!
//! - [`args`] (every OS): quoting of a Windows command line, for the
//!   elevated run of the microphone helper.
//! - Windows only: the capture endpoints ([`capture_devices`]) and their
//!   changes ([`CaptureWatch`]), the user's SID ([`current_user_sid`]), an elevated run that waits for the
//!   exit code ([`run_elevated`]) and the progress it leaves in the registry
//!   ([`machine_string`]), and [`MicLink`], the overlay's end of the
//!   microphone APO's shared section (`lc-mic-ring`), with
//!   [`LocalSection`] standing in for the APO's section in tests.
//! - The soundboard's engine: [`keys`] (every OS: the push-to-talk key's
//!   scan code), and on Windows the outputs and a WASAPI stream to the
//!   headphones ([`render_devices`], [`RenderStream`]), the push-to-talk
//!   key pressed by scan code ([`send_key`], [`key_down`]), the QPC clock,
//!   MMCSS and a high-resolution timer for the mixing thread
//!   ([`qpc_now`], [`MmcssScope`], [`HiResTimer`]), and a capture stream
//!   that holds a microphone open for the level meter
//!   ([`capture::CaptureStream`]).
//! - Windows only, for the replay recorder: the audio sessions of the
//!   outputs and the processes behind them ([`render_sessions`],
//!   [`processes`], [`process_path`]), the default microphone
//!   ([`default_capture_endpoint`]), the capture sessions of a microphone
//!   ([`capture_sessions`]), and the captures stamped by the performance
//!   counter: [`ProcessLoopback`], of one process tree, and [`MicCapture`],
//!   of one microphone.

pub mod args;
#[cfg(windows)]
pub mod capture;
mod device_state;
pub mod keys;

#[cfg(windows)]
mod capture_watch;
#[cfg(windows)]
mod com;
#[cfg(windows)]
mod devices;
#[cfg(windows)]
mod elevate;
#[cfg(windows)]
mod link;
#[cfg(windows)]
mod loopback;
#[cfg(windows)]
mod machine_value;
#[cfg(windows)]
mod sessions;
#[cfg(windows)]
mod token;

#[cfg(windows)]
pub use capture_watch::CaptureWatch;
pub use device_state::DeviceState;
#[cfg(windows)]
pub use devices::{capture_devices, default_capture_endpoint, CaptureDevice};
#[cfg(windows)]
pub use elevate::{run_elevated, Elevated};
#[cfg(windows)]
pub use link::{now_ms, LinkError, LocalSection, MicLink};
#[cfg(windows)]
pub use loopback::{
    MicCapture, Packet, ProcessLoopback, CAPTURE_RATE, LOOPBACK_CHANNELS, MIC_CHANNELS,
};
#[cfg(windows)]
pub use machine_value::machine_string;
#[cfg(windows)]
pub use sessions::{
    capture_sessions, process_path, processes, render_sessions, AudioSession, ProcessEntry,
};
#[cfg(windows)]
pub use token::current_user_sid;

#[cfg(windows)]
mod clock;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod render;

#[cfg(windows)]
pub use clock::{qpc_frequency, qpc_now, HiResTimer, MmcssScope};
#[cfg(windows)]
pub use input::{key_down, send_key};
#[cfg(windows)]
pub use render::{render_devices, MtaScope, RenderDevice, RenderError, RenderStream};

/// Tests that open an audio output run one at a time: Windows lists one
/// session per process, so they would see each other's streams.
#[cfg(all(test, windows))]
fn one_output_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static OUTPUTS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    OUTPUTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
