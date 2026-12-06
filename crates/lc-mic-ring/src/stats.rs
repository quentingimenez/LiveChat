//! Read-only snapshot of the section, for the overlay's diagnostics.

use crate::layout::{View, MAX_READERS, STATE_PLAYING};
use crate::reader::sanitize_gain;
use crate::sync::Ordering;

/// Counters of one reader slot.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ReaderStats {
    /// Held and beating within `READER_TIMEOUT_MS`.
    pub live: bool,
    pub rate: u32,
    pub channels: u32,
    pub process_calls: u64,
    /// Frames processed.
    pub frames: u64,
    /// Frames that carried a producer sample.
    pub played_frames: u64,
    /// Frames missing while the producer was playing.
    pub underrun_frames: u64,
    /// Frames passed because the producer had stopped beating.
    pub stale_frames: u64,
    /// Frames passed because the ring runs at another rate.
    pub mismatch_frames: u64,
    /// Peak of the clean microphone (mono average) in the last block.
    pub peak_in: f32,
    /// Peak of the output in the last block.
    pub peak_out: f32,
}

/// State of the whole section.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    pub ring_rate: u32,
    pub write_pos: u64,
    pub producer_playing: bool,
    pub voice_muted: bool,
    pub gain: f32,
    /// Slot whose reader writes the tap.
    pub tap_owner: Option<usize>,
    pub readers: [ReaderStats; MAX_READERS],
}

/// Reads every counter (values as hostile as the section: the gain is
/// sanitised, the rest is reported as found).
pub fn snapshot(view: &View<'_>, now_ms: u64) -> Snapshot {
    let h = view.header;
    let mut readers = [ReaderStats::default(); MAX_READERS];
    for (stats, slot) in readers.iter_mut().zip(&h.readers) {
        *stats = ReaderStats {
            live: slot.is_live(now_ms),
            rate: slot.rate.load(Ordering::Relaxed),
            channels: slot.channels.load(Ordering::Relaxed),
            process_calls: slot.process_calls.load(Ordering::Relaxed),
            frames: slot.frames.load(Ordering::Relaxed),
            played_frames: slot.played_frames.load(Ordering::Relaxed),
            underrun_frames: slot.underrun_frames.load(Ordering::Relaxed),
            stale_frames: slot.stale_frames.load(Ordering::Relaxed),
            mismatch_frames: slot.mismatch_frames.load(Ordering::Relaxed),
            peak_in: f32::from_bits(slot.peak_in_bits.load(Ordering::Relaxed)),
            peak_out: f32::from_bits(slot.peak_out_bits.load(Ordering::Relaxed)),
        };
    }
    let owner = h.tap_owner.load(Ordering::Relaxed);
    Snapshot {
        ring_rate: h.ring_rate.load(Ordering::Relaxed),
        write_pos: h.write_pos.load(Ordering::Relaxed),
        producer_playing: h.producer_state.load(Ordering::Relaxed) == STATE_PLAYING,
        voice_muted: h.voice_muted.load(Ordering::Relaxed) != 0,
        gain: sanitize_gain(f32::from_bits(h.gain_bits.load(Ordering::Relaxed))),
        tap_owner: usize::try_from(owner)
            .ok()
            .and_then(|o| o.checked_sub(1))
            .filter(|&i| i < MAX_READERS),
        readers,
    }
}
