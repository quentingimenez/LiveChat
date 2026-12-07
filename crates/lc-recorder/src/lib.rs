//! Replay recorder of the LiveChat soundboard.
//!
//! The overlay keeps the last few seconds (5 to 120) of every sound source
//! in memory; a shortcut saves them as one FLAC file per source, which the
//! board opens in its multitrack editor. This crate holds everything that
//! does not touch the OS, so it runs and is tested on any system:
//!
//! - [`TimelineRing`]: the last seconds of one lane, 16-bit at 48 kHz,
//!   indexed by a position on the recorder's common timeline, so that every
//!   lane of a save lines up;
//! - [`Placer`]: where each captured block goes on that timeline, from its
//!   capture time, without ever overlapping or tearing a source's own sound;
//! - [`LaneAllocator`]: the eight lanes (A1 the clean microphone, A2 the
//!   soundboard, A3 to A8 one per application), the least recently active
//!   application giving its lane up when a new one needs it, once its sound
//!   has left the replay;
//! - [`plan_captures`]: which process trees to capture, one loopback each;
//! - [`Recorder`]: the lanes, their rings and placers together, and the
//!   snapshot a save takes;
//! - [`encode_flac`]: a FLAC encoder (fixed predictors, Rice codes);
//! - [`is_silent`]: tracks with nothing above the noise floor are not saved;
//! - [`Resampler`]: the clean microphone comes at its device's rate.
//!
//! Memory: a stereo lane of 120 s holds 120 × 48 000 × 2 samples of 2
//! bytes, 23 MB; the microphone lane is mono. A lane is allocated the first
//! time it receives sound.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod captures;
mod clock;
mod flac;
mod lanes;
mod placer;
mod recorder;
mod resample;
mod sample;
mod timeline;

pub use captures::{plan_captures, Process};
pub use clock::{qpc_to_ticks, Clock};
pub use flac::{encode_flac, FlacError, BLOCK_SIZE};
pub use lanes::{Assigned, Lane, LaneAllocator, APP_LANES};
pub use placer::{Placement, Placer, RESYNC_FRAMES, TOLERANCE_FRAMES};
pub use recorder::{
    LaneStatus, Recorder, StreamId, Track, EVICTION_MARGIN_MS, MIC_LABEL, SOUNDBOARD_LABEL,
};
pub use resample::Resampler;
pub use sample::{is_silent, peak, to_i16, SILENCE_PEAK};
pub use timeline::TimelineRing;

/// Sample rate of every lane and of the saved files.
pub const SAMPLE_RATE: u32 = 48_000;
/// Shortest replay the settings accept, in seconds.
pub const MIN_SECONDS: u32 = 5;
/// Longest replay the settings accept, in seconds.
pub const MAX_SECONDS: u32 = 120;
/// Replay length of a new installation, in seconds.
pub const DEFAULT_SECONDS: u32 = 30;
/// Lanes of a replay: as many as the montage editor's audio layers.
pub const MAX_LANES: usize = 8;

/// `seconds` brought into `MIN_SECONDS..=MAX_SECONDS`.
pub fn clamp_seconds(seconds: u32) -> u32 {
    seconds.clamp(MIN_SECONDS, MAX_SECONDS)
}

/// Frames of `seconds` at [`SAMPLE_RATE`].
pub fn frames_of(seconds: u32) -> u64 {
    u64::from(seconds) * u64::from(SAMPLE_RATE)
}
