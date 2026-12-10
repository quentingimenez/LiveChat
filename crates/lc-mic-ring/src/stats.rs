//! Read-only snapshot of the section, for the overlay's diagnostics.

use crate::layout::{
    View, LEASE_CLAIMING, MAX_READERS, READER_TIMEOUT_MS, STATE_PLAYING, TAP_OWNER_FIRST,
};
use crate::reader::sanitize_gain;
use crate::sync::Ordering;

/// Counters of one reader slot.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ReaderStats {
    /// Held and beating within `READER_TIMEOUT_MS`.
    pub live: bool,
    /// A claim in progress: nobody takes the slot until its claimer is
    /// done, or proven dead (`free_dead_claims`).
    pub claiming: bool,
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
    /// Peak of the clean microphone (mono average) in the last block.
    pub peak_in: f32,
    /// Peak of the output in the last block.
    pub peak_out: f32,
    /// How far the producer wrote this slot's ring.
    pub write_pos: u64,
    /// How far the reader read it.
    pub read_pos: u64,
    /// The producer plays into this slot.
    pub playing: bool,
}

/// State of the whole section.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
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
            live: slot.is_live(&now_ms),
            claiming: slot.lease.load(Ordering::Relaxed) & LEASE_CLAIMING != 0,
            rate: slot.rate.load(Ordering::Relaxed),
            channels: slot.channels.load(Ordering::Relaxed),
            process_calls: slot.process_calls.load(Ordering::Relaxed),
            frames: slot.frames.load(Ordering::Relaxed),
            played_frames: slot.played_frames.load(Ordering::Relaxed),
            underrun_frames: slot.underrun_frames.load(Ordering::Relaxed),
            stale_frames: slot.stale_frames.load(Ordering::Relaxed),
            peak_in: f32::from_bits(slot.peak_in_bits.load(Ordering::Relaxed)),
            peak_out: f32::from_bits(slot.peak_out_bits.load(Ordering::Relaxed)),
            write_pos: slot.write_pos.load(Ordering::Relaxed),
            read_pos: slot.read_pos.load(Ordering::Relaxed),
            playing: slot.playing.load(Ordering::Relaxed) & STATE_PLAYING != 0,
        };
    }
    let owner = h.tap_owner.load(Ordering::Relaxed);
    Snapshot {
        voice_muted: h.voice_muted.load(Ordering::Relaxed) != 0,
        gain: sanitize_gain(f32::from_bits(h.gain_bits.load(Ordering::Relaxed))),
        tap_owner: owner
            .checked_sub(TAP_OWNER_FIRST)
            .and_then(|i| usize::try_from(i).ok())
            .filter(|&i| i < MAX_READERS),
        readers,
    }
}

/// What keeps the slots from a new microphone, for the overlay's log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SlotTrouble {
    /// Claims in progress for longer than `READER_TIMEOUT_MS`: a claim
    /// takes microseconds, so their claimer died (the APO frees them when a
    /// stream starts, once it proves it) or is stuck.
    pub stuck_claims: usize,
    /// Every slot is held by a live reader or claimed: one more microphone
    /// gets no soundboard.
    pub full: bool,
}

/// Looks at the slots tick after tick, and tells when their trouble
/// changes (so a log says it once, not at every tick).
#[derive(Debug, Default)]
pub struct SlotWatch {
    /// Each claim in progress seen, and since when.
    claims: [Option<(u64, u64)>; MAX_READERS],
    told: SlotTrouble,
}

impl SlotWatch {
    /// The trouble at `now_ms` if it changed since the last time it was
    /// told (none to begin with).
    pub fn look(&mut self, view: &View<'_>, now_ms: u64) -> Option<SlotTrouble> {
        let mut trouble = SlotTrouble::default();
        let mut taken = 0usize;
        for (seen, slot) in self.claims.iter_mut().zip(&view.header.readers) {
            let lease = slot.lease.load(Ordering::Acquire);
            if lease & LEASE_CLAIMING == 0 {
                *seen = None;
                if slot.is_live(&now_ms) {
                    taken = taken.saturating_add(1);
                }
                continue;
            }
            let since = match *seen {
                Some((claim, since)) if claim == lease => since,
                _ => now_ms,
            };
            *seen = Some((lease, since));
            if now_ms.saturating_sub(since) > READER_TIMEOUT_MS {
                trouble.stuck_claims = trouble.stuck_claims.saturating_add(1);
            }
            taken = taken.saturating_add(1);
        }
        trouble.full = taken == MAX_READERS;
        if trouble == self.told {
            return None;
        }
        self.told = trouble;
        Some(trouble)
    }
}
