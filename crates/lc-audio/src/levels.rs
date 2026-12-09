//! Levels of short blocks, for the live meter: the RMS of a block in dBFS
//! (of the microphone's mono mix for the sounds) and a cell that hands the latest one from the mixing thread to a reader
//! without a lock.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::CHANNELS;

/// Below this, a block is silence and has no level.
const FLOOR_DBFS: f64 = -90.0;

/// RMS level of `samples` in dBFS (a full-scale square reads 0); `None`
/// when empty or below −90 dBFS.
pub fn rms_dbfs(samples: &[f32]) -> Option<f32> {
    let sum: f64 = samples.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    dbfs(sum, samples.len())
}

/// RMS level in dBFS of the mono mix the microphone gets of `a + b`, two
/// mixes of the same interleaved stereo frames (the shorter one followed by
/// silence): `(left + right) / 2` per frame, as [`crate::stream`] sends it.
/// `None` when both are empty or below −90 dBFS. No allocation.
pub fn mic_rms_dbfs(a: &[f32], b: &[f32]) -> Option<f32> {
    let frames = a.len().max(b.len()) / CHANNELS;
    let at = |samples: &[f32], i: usize| samples.get(i).map_or(0.0, |&x| f64::from(x));
    let sum: f64 = (0..frames)
        .map(|frame| {
            let (left, right) = (frame * CHANNELS, frame * CHANNELS + 1);
            let mono = ((at(a, left) + at(b, left)) + (at(a, right) + at(b, right))) * 0.5;
            mono * mono
        })
        .sum();
    dbfs(sum, frames)
}

/// Level of `count` values whose squares sum to `sum`.
fn dbfs(sum: f64, count: usize) -> Option<f32> {
    if count == 0 {
        return None;
    }
    let dbfs = 10.0 * (sum / count as f64).log10();
    (dbfs.is_finite() && dbfs >= FLOOR_DBFS).then_some(dbfs as f32)
}

/// The latest level, written by one thread and read by others: an
/// `f32` in an [`AtomicU32`], NaN for no level.
#[derive(Debug)]
pub struct LevelCell(AtomicU32);

impl Default for LevelCell {
    /// No level yet.
    fn default() -> LevelCell {
        LevelCell(AtomicU32::new(f32::NAN.to_bits()))
    }
}

impl LevelCell {
    /// Replaces the level (`None`: no level).
    pub fn store(&self, dbfs: Option<f32>) {
        let value = dbfs.unwrap_or(f32::NAN);
        self.0.store(value.to_bits(), Ordering::Relaxed);
    }

    /// The latest level, `None` when there is none.
    pub fn load(&self) -> Option<f32> {
        let value = f32::from_bits(self.0.load(Ordering::Relaxed));
        (!value.is_nan()).then_some(value)
    }
}
