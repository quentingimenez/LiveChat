//! A copy of the soundboard mix for the replay recorder (track A2).
//!
//! One writer (the mixing thread) and one reader (the recorder), through a
//! ring of [`BLOCK_FRAMES`]-frame blocks of interleaved stereo at
//! [`crate::RATE`], each stamped with the QPC time of its first frame. The
//! writer never waits: a reader that falls a whole ring behind loses the
//! oldest blocks, and counts them ([`MixTap::lost`]). Each block is a
//! seqlock made of atomics: a block overwritten while it is read is
//! detected and counted as lost, never returned torn.

use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use crate::{CHANNELS, RATE};

/// Frames of one block (10 ms).
pub const BLOCK_FRAMES: usize = 480;
const BLOCK_SAMPLES: usize = BLOCK_FRAMES * CHANNELS;

/// One block of the mix.
#[derive(Debug, Clone, PartialEq)]
pub struct TapBlock {
    /// QPC time of the block's first frame.
    pub qpc: u64,
    /// `BLOCK_FRAMES` interleaved stereo frames.
    pub samples: Vec<f32>,
}

/// One block of the ring. `seq` is `2n + 1` while block `n` is written
/// into it and `2n + 2` once it holds block `n` whole.
struct Slot {
    seq: AtomicU64,
    qpc: AtomicU64,
    samples: Box<[AtomicU32]>,
}

struct Shared {
    slots: Box<[Slot]>,
    /// Blocks published so far.
    written: AtomicU64,
    qpc_frequency: u64,
}

/// The mixing thread's end.
pub struct TapWriter {
    shared: Arc<Shared>,
    /// The block being filled, and the stamp of its first frame.
    staging: Vec<f32>,
    staging_qpc: u64,
}

/// The recorder's end.
pub struct MixTap {
    shared: Arc<Shared>,
    /// Next block to read.
    next: u64,
    lost: u64,
}

/// A tap of `blocks` blocks (at least 2); `qpc_frequency` converts frames
/// to QPC ticks for the stamps.
pub fn mix_tap(blocks: usize, qpc_frequency: u64) -> (TapWriter, MixTap) {
    let slots = (0..blocks.max(2))
        .map(|_| Slot {
            seq: AtomicU64::new(0),
            qpc: AtomicU64::new(0),
            samples: (0..BLOCK_SAMPLES).map(|_| AtomicU32::new(0)).collect(),
        })
        .collect();
    let shared = Arc::new(Shared {
        slots,
        written: AtomicU64::new(0),
        qpc_frequency,
    });
    let writer = TapWriter {
        shared: Arc::clone(&shared),
        staging: Vec::with_capacity(BLOCK_SAMPLES),
        staging_qpc: 0,
    };
    let tap = MixTap {
        shared,
        next: 0,
        lost: 0,
    };
    (writer, tap)
}

/// QPC ticks of `frames` frames at [`crate::RATE`].
pub(crate) fn frames_to_qpc(frames: usize, qpc_frequency: u64) -> u64 {
    let ticks = frames as u128 * u128::from(qpc_frequency) / u128::from(RATE);
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

impl TapWriter {
    /// Appends interleaved stereo frames whose first frame is at
    /// `qpc_first_frame`. A partial block waits for the next frames.
    pub fn write(&mut self, qpc_first_frame: u64, stereo: &[f32]) {
        for (frame, chunk) in stereo.as_chunks::<CHANNELS>().0.iter().enumerate() {
            if self.staging.is_empty() {
                self.staging_qpc =
                    qpc_first_frame.saturating_add(frames_to_qpc(frame, self.shared.qpc_frequency));
            }
            self.staging.extend_from_slice(chunk);
            if self.staging.len() == BLOCK_SAMPLES {
                self.publish();
            }
        }
    }

    /// Ends the block being filled with silence and publishes it, so the
    /// next frames start a block of their own (the sound stopped).
    pub fn flush(&mut self) {
        if self.staging.is_empty() {
            return;
        }
        self.staging.resize(BLOCK_SAMPLES, 0.0);
        self.publish();
    }

    fn publish(&mut self) {
        let shared = &*self.shared;
        let n = shared.written.load(Ordering::Relaxed);
        let len = shared.slots.len() as u64;
        if let Some(slot) = n
            .checked_rem(len)
            .and_then(|i| shared.slots.get(i as usize))
        {
            slot.seq.store(2 * n + 1, Ordering::Relaxed);
            fence(Ordering::Release);
            slot.qpc.store(self.staging_qpc, Ordering::Relaxed);
            for (cell, sample) in slot.samples.iter().zip(&self.staging) {
                cell.store(sample.to_bits(), Ordering::Relaxed);
            }
            slot.seq.store(2 * n + 2, Ordering::Release);
        }
        shared.written.store(n + 1, Ordering::Release);
        self.staging.clear();
    }
}

impl MixTap {
    /// The oldest block not read yet, if one is complete.
    pub fn read(&mut self) -> Option<TapBlock> {
        let shared = &*self.shared;
        let len = shared.slots.len() as u64;
        loop {
            let written = shared.written.load(Ordering::Acquire);
            if self.next >= written {
                return None;
            }
            let oldest = written.saturating_sub(len);
            if self.next < oldest {
                self.lost += oldest - self.next;
                self.next = oldest;
            }
            let n = self.next;
            self.next += 1;
            let slot = n
                .checked_rem(len)
                .and_then(|i| shared.slots.get(i as usize))?;
            let seq = slot.seq.load(Ordering::Acquire);
            if seq != 2 * n + 2 {
                // Already overwritten by a newer block.
                self.lost += 1;
                continue;
            }
            let qpc = slot.qpc.load(Ordering::Relaxed);
            let samples: Vec<f32> = slot
                .samples
                .iter()
                .map(|cell| f32::from_bits(cell.load(Ordering::Relaxed)))
                .collect();
            fence(Ordering::Acquire);
            if slot.seq.load(Ordering::Relaxed) != seq {
                // Overwritten while it was read.
                self.lost += 1;
                continue;
            }
            return Some(TapBlock { qpc, samples });
        }
    }

    /// Blocks overwritten before they could be read.
    pub fn lost(&self) -> u64 {
        self.lost
    }

    /// QPC ticks per second of the stamps.
    pub fn qpc_frequency(&self) -> u64 {
        self.shared.qpc_frequency
    }
}
