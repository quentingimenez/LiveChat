//! Whether the microphone hears a voice: the periodicity of the sound in
//! the pitch range of a voice, after YIN (de Cheveigné and Kawahara, 2002).
//!
//! A voice that speaks or sings is voiced most of the time: its vowels
//! repeat the same glottal pulse every 2.5 to 14 ms (400 to 70 Hz). A noise
//! (a fan, a street, a TV's hiss, rain, a keyboard) does not repeat itself,
//! however its level moves. [`Voicing`] band-passes the sound to
//! 60–1000 Hz, where a voice's lowest harmonics are, keeps about 4 kHz of
//! it, and every 10 ms compares the last 29 ms with themselves shifted by
//! each lag up to 14 ms: the frame is voiced when a lag of the pitch range
//! leaves less than a fifth of the mean difference of the shorter lags
//! (YIN's cumulative mean normalised difference). A voice reads near 0, a
//! noise from about 0.2 (brown noise, rarely) to 1.
//!
//! A pitch over 400 Hz (a child, a high note) is caught at a multiple of
//! its period. A whisper is not voiced.

use std::collections::VecDeque;

use crate::loudness::Biquad;

/// Highest pitch looked for (shortest lag).
const PITCH_MAX_HZ: f64 = 400.0;
/// Lowest pitch looked for (longest lag): a deep voice at the end of a
/// sentence; the mains hum (50 or 60 Hz) stays out.
const PITCH_MIN_HZ: f64 = 70.0;
/// The sound is analysed at this rate or a little more (an integer
/// fraction of the stream's).
const ANALYSIS_RATE: u32 = 4_000;
/// Band kept: under it is rumble, over it the harmonics of a voice no
/// longer repeat exactly.
const HIGH_PASS_HZ: f64 = 60.0;
const LOW_PASS_HZ: f64 = 1_000.0;
/// One frame every 10 ms.
const FRAME_SECONDS: f64 = 0.01;
/// The window compared is this many times the longest lag.
const WINDOW_LAGS: usize = 2;
/// A frame is voiced when a lag of the pitch range leaves less than this
/// share of the mean difference of the shorter lags.
const APERIODICITY_MAX: f64 = 0.2;

/// Butterworth sections: the Q of a 2nd order, and of a 4th order's two.
const Q_2: f64 = std::f64::consts::FRAC_1_SQRT_2;
const Q_4: [f64; 2] = [0.541_196_100_146_197, 1.306_562_964_876_376_7];

/// A low-pass (`high` false) or high-pass section at `cutoff` Hz for
/// samples at `rate` Hz (the audio EQ cookbook's).
fn section(rate: f64, cutoff: f64, q: f64, high: bool) -> Biquad {
    let w0 = std::f64::consts::TAU * cutoff / rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q);
    let a0 = 1.0 + alpha;
    let (b0, b1) = if high {
        ((1.0 + cos) / 2.0, -(1.0 + cos))
    } else {
        ((1.0 - cos) / 2.0, 1.0 - cos)
    };
    Biquad::new(
        [b0 / a0, b1 / a0, b0 / a0],
        [-2.0 * cos / a0, (1.0 - alpha) / a0],
    )
}

/// Periodicity of the sound, one decision every 10 ms. No allocation after
/// [`Voicing::new`].
#[derive(Debug, Clone)]
pub struct Voicing {
    band: [Biquad; 3],
    /// One sample in `factor` is analysed; `skipped` since the last one.
    factor: usize,
    skipped: usize,
    /// Lags of the pitch range, in analysed samples.
    min_lag: usize,
    max_lag: usize,
    /// Samples compared at each lag.
    window: usize,
    /// Analysed samples between two frames, and since the last frame.
    step: usize,
    since: usize,
    /// The last `window + max_lag` analysed samples.
    recent: VecDeque<f64>,
    /// Differences of the frame being analysed, by lag (index 0 unused).
    differences: Vec<f64>,
}

impl Voicing {
    /// A detector for mono samples at `rate` Hz.
    pub fn new(rate: u32) -> Voicing {
        let rate = rate.max(1);
        let factor = (rate / ANALYSIS_RATE).max(1) as usize;
        let input = f64::from(rate);
        let analysed = input / factor as f64;
        let band = [
            section(input, HIGH_PASS_HZ, Q_2, true),
            section(input, LOW_PASS_HZ, Q_4[0], false),
            section(input, LOW_PASS_HZ, Q_4[1], false),
        ];
        let min_lag = ((analysed / PITCH_MAX_HZ).floor() as usize).max(1);
        let max_lag = ((analysed / PITCH_MIN_HZ).ceil() as usize).max(min_lag + 1);
        let window = WINDOW_LAGS * max_lag;
        Voicing {
            band,
            factor,
            skipped: 0,
            min_lag,
            max_lag,
            window,
            step: ((analysed * FRAME_SECONDS).round() as usize).max(1),
            since: 0,
            recent: VecDeque::with_capacity(window + max_lag),
            differences: vec![0.0; max_lag + 1],
        }
    }

    /// Takes one sample (a non-finite one counts as silence); `Some` when a
    /// frame ends with it: whether it was voiced. The frames before the
    /// first whole one are not.
    pub fn push(&mut self, x: f32) -> Option<bool> {
        let x = if x.is_finite() { f64::from(x) } else { 0.0 };
        let y = self
            .band
            .iter_mut()
            .fold(x, |y, section| section.process(y));
        self.skipped += 1;
        if self.skipped < self.factor {
            return None;
        }
        self.skipped = 0;
        let span = self.window + self.max_lag;
        if self.recent.len() == span {
            self.recent.pop_front();
        }
        self.recent.push_back(y);
        self.since += 1;
        if self.since < self.step {
            return None;
        }
        self.since = 0;
        Some(self.recent.len() == span && self.aperiodicity() < APERIODICITY_MAX)
    }

    /// YIN's cumulative mean normalised difference of the frame, at its
    /// lowest over the pitch range: near 0 for a periodic sound, near 1 for
    /// a noise; 1 for silence.
    fn aperiodicity(&mut self) -> f64 {
        let frame = self.recent.make_contiguous();
        let head = &frame[..self.window];
        for (lag, difference) in self.differences.iter_mut().enumerate().skip(1) {
            let shifted = &frame[lag..lag + self.window];
            let mut sum = 0.0;
            for (a, b) in head.iter().zip(shifted) {
                sum += (a - b) * (a - b);
            }
            *difference = sum;
        }
        let mut cumulative = 0.0;
        let mut lowest = 1.0f64;
        for (lag, &difference) in self.differences.iter().enumerate().skip(1) {
            cumulative += difference;
            // Over silence, 0 / 0 is NaN, which `min` leaves out.
            if lag >= self.min_lag {
                lowest = lowest.min(difference * lag as f64 / cumulative);
            }
        }
        lowest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Steady gain in dB of the detector's band at `frequency` Hz, for
    /// samples at `rate` Hz.
    fn band_gain_db(rate: u32, frequency: f64) -> f64 {
        let mut band = Voicing::new(rate).band;
        let frames = rate as usize * 2;
        let (mut input, mut output) = (0.0f64, 0.0f64);
        for i in 0..frames {
            let x = (std::f64::consts::TAU * frequency * i as f64 / f64::from(rate)).sin();
            let y = band.iter_mut().fold(x, |y, section| section.process(y));
            if i >= frames / 2 {
                input += x * x;
                output += y * y;
            }
        }
        10.0 * (output / input).log10()
    }

    #[test]
    fn one_frame_every_10_ms_at_any_rate() {
        // A block of 400 ms holds 40 frames, whatever the stream's rate.
        for rate in [
            8_000, 11_025, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 96_000, 192_000, 384_000,
        ] {
            let mut voicing = Voicing::new(rate);
            let frames = (0..rate).filter(|_| voicing.push(0.0).is_some()).count();
            assert!(
                (99..=101).contains(&frames),
                "{frames} frames in a second at {rate} Hz"
            );
        }
    }

    #[test]
    fn the_band_keeps_a_voices_pitch_and_first_harmonics() {
        // A 2nd order Butterworth high-pass at 60 Hz and a 4th order
        // low-pass at 1 kHz: −3 dB at each cutoff, flat between, 12 dB an
        // octave below and 24 dB an octave above.
        for rate in [8_000, 16_000, 44_100, 48_000, 96_000] {
            let gain = |frequency| band_gain_db(rate, frequency);
            for (frequency, expected) in [(60.0, -3.0), (250.0, 0.0), (1_000.0, -3.0)] {
                let measured = gain(frequency);
                assert!(
                    (measured - expected).abs() < 0.25,
                    "{rate} Hz: {measured} dB at {frequency} Hz, not {expected}"
                );
            }
            let rumble = gain(15.0);
            assert!(rumble < -20.0, "{rate} Hz: {rumble} dB at 15 Hz");
            let hiss = gain(3_000.0);
            assert!(hiss < -35.0, "{rate} Hz: {hiss} dB at 3 kHz");
        }
    }
}
