//! Drift correction of the monitoring in the headphones.
//!
//! When the microphone sets the pace, the mix reaches the monitor buffer at
//! the microphone's clock and leaves it at the headphones' clock: a few
//! hundred ppm apart, enough to run the buffer dry or fill it within
//! minutes. The [`DriftController`] reads the buffer's level on every tick
//! and returns a small relative correction of the monitor resampler (input
//! consumed per output frame × `1 + c`), a PI controller on the smoothed
//! level error, bounded to ±[`MAX_CORRECTION`].
//!
//! The level is smoothed over [`SMOOTHING_S`] (it jumps by whole device
//! periods and mixing chunks); the loop itself is critically damped with a
//! time constant of about 20 s: a 500 ppm drift moves the level by less
//! than 4 ms before the correction catches up, and the correction changes
//! far too slowly to be heard as a pitch change.

use crate::RATE;

/// Largest correction (2000 ppm, inaudible as a pitch change).
pub const MAX_CORRECTION: f64 = 0.002;
/// Time constant of the level's smoothing.
pub const SMOOTHING_S: f64 = 0.5;
/// Natural frequency of the loop (rad/s).
const OMEGA: f64 = 0.05;
/// Proportional gain: correction per second of level error.
const KP: f64 = 2.0 * OMEGA;
/// Integral gain: correction per second of level error, per second.
const KI: f64 = OMEGA * OMEGA;

/// Correction of the monitor resampler.
#[derive(Debug, Clone)]
pub struct DriftController {
    target: f64,
    /// Smoothed level error, in seconds; `None` before the first update.
    error_s: Option<f64>,
    /// Integral term, already in correction units.
    integral: f64,
    correction: f64,
}

impl DriftController {
    /// `target_frames`: the level the buffer is kept at.
    pub fn new(target_frames: f64) -> DriftController {
        DriftController {
            target: target_frames,
            error_s: None,
            integral: 0.0,
            correction: 0.0,
        }
    }

    pub fn target(&self) -> f64 {
        self.target
    }

    /// One tick, `dt_s` seconds after the previous one, with the buffer at
    /// `level_frames`; returns the correction to apply.
    pub fn update(&mut self, level_frames: f64, dt_s: f64) -> f64 {
        if !level_frames.is_finite() || !dt_s.is_finite() || dt_s <= 0.0 {
            return self.correction;
        }
        let error = (level_frames - self.target) / f64::from(RATE);
        let smoothed = match self.error_s {
            None => error,
            Some(previous) => {
                let alpha = 1.0 - (-dt_s / SMOOTHING_S).exp();
                previous + (error - previous) * alpha
            }
        };
        self.error_s = Some(smoothed);
        self.integral =
            (self.integral + KI * smoothed * dt_s).clamp(-MAX_CORRECTION, MAX_CORRECTION);
        self.correction = (KP * smoothed + self.integral).clamp(-MAX_CORRECTION, MAX_CORRECTION);
        self.correction
    }

    /// The correction of the last update.
    pub fn correction(&self) -> f64 {
        self.correction
    }

    /// Forgets the past (the buffer was emptied or refilled from scratch).
    pub fn reset(&mut self) {
        self.error_s = None;
        self.integral = 0.0;
        self.correction = 0.0;
    }
}
