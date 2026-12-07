//! Keeps the microphone ring about [`BASE_LEAD_MS`] ahead of the APO.
//!
//! The APO consumes the ring at the microphone's clock; the overlay's mixing
//! thread only tops the ring up to a target lead on each tick
//! (`lc_mic_ring::produce`), so what it writes is what the APO consumed
//! since the last tick: the microphone's clock sets the pace and no clock
//! drift can build up. The target grows with the largest consumption seen
//! between two ticks (a late tick, a large APO period), up to
//! [`MAX_LEAD_MS`], and shrinks back slowly.

use lc_mic_ring::{produce, View};

/// Lead kept ahead of the APO when ticks are regular.
pub const BASE_LEAD_MS: u32 = 30;
/// Margin kept above the largest consumption seen between two ticks.
pub const MARGIN_MS: u32 = 20;
/// Highest lead (a larger one would delay the sounds audibly).
pub const MAX_LEAD_MS: u32 = 120;
/// Decay of the largest consumption per playing tick (a half-life of about
/// 1400 ticks, several seconds).
const PEAK_DECAY: f64 = 0.9995;

/// What one tick did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FillReport {
    /// Samples written this tick.
    pub written: u64,
    /// The ring's sample rate, when a reader is live.
    pub rate: Option<u32>,
    /// Lead aimed at, in samples.
    pub target: u64,
    /// The ring was empty while playing: the APO probably ran dry.
    pub starved: bool,
}

/// Lead of the microphone ring.
#[derive(Debug, Clone)]
pub struct FillController {
    /// The ring's rate at the last tick.
    rate: Option<u32>,
    /// Largest consumption between two ticks, decaying, in milliseconds.
    peak_ms: f64,
    /// Lead aimed at, in milliseconds.
    target_ms: f64,
    /// Target of the last tick, in samples, when it was playing at `rate`.
    last_target: Option<u64>,
}

impl Default for FillController {
    fn default() -> FillController {
        FillController::new()
    }
}

fn ms_to_samples(ms: f64, rate: u32) -> u64 {
    (ms * f64::from(rate) / 1000.0).ceil() as u64
}

impl FillController {
    pub fn new() -> FillController {
        FillController {
            rate: None,
            peak_ms: 0.0,
            target_ms: f64::from(BASE_LEAD_MS),
            last_target: None,
        }
    }

    /// One tick: beats, then while `playing` tops the ring up with `next()`.
    pub fn tick(
        &mut self,
        view: &View<'_>,
        now_ms: u64,
        playing: bool,
        mut next: impl FnMut() -> f32,
    ) -> FillReport {
        let lead_ms = self.lead_ms();
        let rate = match self.rate {
            Some(rate) => Some(rate),
            // Learn the rate without writing, so the first samples are
            // made for it.
            None => produce(view, now_ms, 0, false, || 0.0).rate,
        };
        let Some(rate) = rate else {
            self.forget_rate();
            return FillReport::default();
        };
        let mut target = ms_to_samples(lead_ms, rate);
        let mut produced = produce(view, now_ms, target, playing, &mut next);
        if produced.rate != Some(rate) {
            // The ring changed rate (a reader left or came): its target
            // differs, and the past consumption says nothing about it.
            self.forget_rate();
            match produced.rate {
                Some(new_rate) => {
                    target = ms_to_samples(lead_ms, new_rate);
                    produced = produce(view, now_ms, target, playing, &mut next);
                    self.rate = Some(new_rate);
                }
                None => return FillReport::default(),
            }
        } else {
            self.rate = Some(rate);
        }
        let rate = self.rate.unwrap_or(rate);
        let mut starved = false;
        if playing {
            if let Some(last_target) = self.last_target {
                // Queued before this tick: `last_target − consumed`; topped up
                // to `target`: `written = target − last_target + consumed`.
                let consumed = (produced.written + last_target).saturating_sub(target);
                starved = produced.written >= target;
                let consumed_ms = consumed as f64 * 1000.0 / f64::from(rate);
                self.peak_ms = if starved {
                    // It drained at least the whole lead: aim higher.
                    self.peak_ms.max(consumed_ms).max(lead_ms)
                } else {
                    (self.peak_ms * PEAK_DECAY).max(consumed_ms)
                };
            }
            self.last_target = Some(target);
        } else {
            self.last_target = None;
        }
        // The lead the next tick aims at.
        self.target_ms = ms_to_samples(self.lead_ms(), rate) as f64 * 1000.0 / f64::from(rate);
        FillReport {
            written: produced.written,
            rate: Some(rate),
            target,
            starved,
        }
    }

    /// The lead to aim at: the largest consumption plus the margin, bounded.
    fn lead_ms(&self) -> f64 {
        (self.peak_ms + f64::from(MARGIN_MS)).clamp(f64::from(BASE_LEAD_MS), f64::from(MAX_LEAD_MS))
    }

    fn forget_rate(&mut self) {
        self.rate = None;
        self.last_target = None;
    }

    /// The ring's rate at the last tick.
    pub fn rate(&self) -> Option<u32> {
        self.rate
    }

    /// The lead the next tick aims at, in milliseconds.
    pub fn target_ms(&self) -> f64 {
        self.target_ms
    }
}
