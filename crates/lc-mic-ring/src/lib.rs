//! Shared-memory ring between the LiveChat overlay and its microphone APO.
//!
//! The soundboard plays its sounds through the user's real microphone: a
//! Windows audio effect (APO, mode effect slot) inside `audiodg.exe` mixes
//! the samples the overlay writes into this ring with the voice. This crate
//! holds everything both sides share, with no `unsafe` and no OS code:
//!
//! - the `#[repr(C)]` layout of the section ([`Header`], [`View`]), version
//!   [`LAYOUT_VERSION`] and fingerprint [`LAYOUT_HASH`], made only of atomics;
//! - the reader side run by the APO for each audio block: [`Reader`] (one
//!   slot per APO instance) and [`process_block`], which never panics, never
//!   allocates and leaves the microphone untouched when the ring is empty or
//!   the producer is dead;
//! - the producer side run by the overlay: [`beat`], which lists the live
//!   readers, [`produce`], which feeds one of them its own ring at its own
//!   sample rate, [`set_voice_muted`], [`set_gain`], [`set_tap_endpoint`],
//!   which names the microphone the tap carries ([`endpoint_key`],
//!   [`tap_endpoint`]), and
//!   [`read_tap`], which reads that clean microphone (before any injection)
//!   for the recorder and the voice's loudness;
//! - the name and security descriptor of the section ([`SECTION_NAME`],
//!   [`section_sddl`]);
//! - the names the APO, its setup helper and the overlay share about the
//!   installation ([`install`]).
//!
//! Findings of the P0 spike (`docs/rust/poc-mic-apo-report.md`) that shape
//! it: one MFX instance per processing mode reads the ring, so a slot per
//! reader with its own ring and position; counters that tell real underruns from
//! silence and from a dead producer; a transparent default.
#![cfg_attr(
    not(test),
    deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)
)]

pub mod install;
mod layout;
mod producer;
mod reader;
mod security;
mod stats;
mod sync;

/// The atomic types of the layout (std's, or loom's under `--cfg loom`).
pub mod atomic {
    pub use crate::sync::{AtomicU32, AtomicU64};
}

pub use layout::{
    endpoint_key, Clock, Field, Header, LayoutError, OwnedRing, ReaderSlot, View, BEAT_AHEAD_MS,
    CLOCK_UNITS_PER_MS, HEADER_BYTES, LAYOUT_HASH, LAYOUT_VERSION, MAGIC, MAX_CHANNELS, MAX_GAIN,
    MAX_RATE, MAX_READERS, MAX_SAMPLE, MIN_RATE, PRODUCER_TIMEOUT_MS, RAMP_MS, READER_TIMEOUT_MS,
    RINGS_SAMPLES, RING_OFFSET, RING_SAMPLES, SECTION_BYTES, TAP_OFFSET, TAP_SAMPLES,
};
#[cfg(not(loom))]
pub use layout::{header_layout, header_size};
pub use producer::{
    beat, live_readers, produce, read_tap, set_gain, set_tap_endpoint, set_voice_muted,
    tap_endpoint, LiveSlot, LiveSlots, TapRead,
};
pub use reader::{free_dead_claims, process_block, Block, Reader};
pub use security::{is_valid_sid, section_sddl, SECTION_NAME};
pub use stats::{snapshot, ReaderStats, SlotTrouble, SlotWatch, Snapshot};
