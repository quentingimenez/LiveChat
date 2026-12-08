//! Loudness of the user's voice, after ITU-R BS.1770 (the measure the
//! server's `loudnorm` uses on the sounds), on one (mono) channel.
//!
//! The voice is K-weighted ([`KWeighting`]), cut into blocks of 400 ms
//! every 100 ms, and each block's loudness is
//! `−0.691 + 10·log10(mean square)`. [`VoiceLoudness`] keeps the blocks of
//! the last ~3 minutes of speech that pass the absolute gate (−70 LUFS);
//! its estimate applies the relative gate (−10 LU below their mean) and
//! averages what is left, so silences and background noise between
//! phrases do not lower it.

use std::collections::VecDeque;

/// Loudness, read by [`VoiceLoudness`], of a sound normalised by the
/// server (−18 LUFS integrated) as the engine sends it to the microphone.
///
/// Measured by the test `normalized_fixture_reaches_the_mic_at_sound_mic_lufs`
/// (`tests/loudness.rs`): the mono fixture `tone-440-mono-44k1.mp3`,
/// brought to −18 LUFS on its one channel as `loudnorm` measures a mono
/// file, decoded to 48 kHz stereo (both sides equal), then sent through
/// [`crate::stream::MicResampler`] (mono mix `(L + R) / 2`) at 48 kHz, read
/// −18.0 (rounded to 0.1). A stereo file whose two sides are equal is
/// measured by `loudnorm` on both channels, 3 dB above one of them, and
/// would reach the microphone near −21.
pub const SOUND_MIC_LUFS: f32 = -18.0;

/// Offset of the BS.1770 loudness formula.
const LUFS_OFFSET: f64 = -0.691;
/// Blocks quieter than this are not speech.
const ABSOLUTE_GATE_LUFS: f64 = -70.0;
/// Blocks this far below the mean of the window are left out of the
/// estimate.
const RELATIVE_GATE_LU: f64 = -10.0;
/// Step between two blocks.
const HOP_SECONDS: f64 = 0.1;
/// Hops in one block (400 ms).
const BLOCK_HOPS: usize = 4;
/// Blocks kept in the window: 3 minutes of speech.
const WINDOW_BLOCKS: usize = 1800;
/// Speech needed before an estimate is given.
const MIN_SPEECH_SECONDS: f32 = 20.0;

/// Loudness of a mean square of K-weighted samples.
fn lufs(mean_square: f64) -> f64 {
    LUFS_OFFSET + 10.0 * mean_square.log10()
}

/// One second-order section, transposed direct form II.
#[derive(Debug, Clone)]
struct Biquad {
    b: [f64; 3],
    /// `a1`, `a2` (with `a0` = 1).
    a: [f64; 2],
    z: [f64; 2],
}

impl Biquad {
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

/// The K-weighting filter of BS.1770 (a high shelf of about +4 dB above
/// ~1.7 kHz, then a high-pass at ~38 Hz), its coefficients worked out for
/// any sample rate with the formulas of libebur128.
#[derive(Debug, Clone)]
pub struct KWeighting {
    shelf: Biquad,
    high_pass: Biquad,
}

impl KWeighting {
    /// The filter for samples at `rate` Hz.
    pub fn new(rate: u32) -> KWeighting {
        let rate = f64::from(rate.max(1));

        let f0 = 1_681.974_450_955_533;
        let gain_db = 3.999_843_853_973_347;
        let q = 0.707_175_236_955_419_6;
        let k = (std::f64::consts::PI * f0 / rate).tan();
        let vh = 10f64.powf(gain_db / 20.0);
        let vb = vh.powf(0.499_666_774_154_541_6);
        let a0 = 1.0 + k / q + k * k;
        let shelf = Biquad {
            b: [
                (vh + vb * k / q + k * k) / a0,
                2.0 * (k * k - vh) / a0,
                (vh - vb * k / q + k * k) / a0,
            ],
            a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
            z: [0.0; 2],
        };

        let f0 = 38.135_470_876_024_44;
        let q = 0.500_327_037_323_877_3;
        let k = (std::f64::consts::PI * f0 / rate).tan();
        let a0 = 1.0 + k / q + k * k;
        let high_pass = Biquad {
            b: [1.0, -2.0, 1.0],
            a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
            z: [0.0; 2],
        };

        KWeighting { shelf, high_pass }
    }

    /// Filters one sample (a non-finite sample counts as silence).
    pub fn process(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() { f64::from(x) } else { 0.0 };
        self.high_pass.process(self.shelf.process(x)) as f32
    }
}

/// Loudness of the voice over a sliding window of about 3 minutes of
/// speech.
#[derive(Debug, Clone)]
pub struct VoiceLoudness {
    filter: KWeighting,
    /// Samples in one hop (100 ms).
    hop: usize,
    /// Sum of squares of the hop being filled, its samples so far, and
    /// whether they were all counted.
    sum: f64,
    filled: usize,
    counted: bool,
    /// The last hops: sum of squares and whether all were counted.
    hops: VecDeque<(f64, bool)>,
    /// Mean squares of the counted blocks that passed the absolute gate,
    /// oldest first.
    window: VecDeque<f64>,
}

impl VoiceLoudness {
    /// An empty window for mono samples at `rate` Hz.
    pub fn new(rate: u32) -> VoiceLoudness {
        let hop = ((f64::from(rate) * HOP_SECONDS).round() as usize).max(1);
        VoiceLoudness {
            filter: KWeighting::new(rate),
            hop,
            sum: 0.0,
            filled: 0,
            counted: true,
            hops: VecDeque::with_capacity(BLOCK_HOPS),
            window: VecDeque::with_capacity(WINDOW_BLOCKS),
        }
    }

    /// Filters `mono`. Blocks made only of samples pushed with `counted`
    /// enter the window; the others are filtered (the filter stays
    /// continuous) but left out.
    pub fn push(&mut self, mono: &[f32], counted: bool) {
        for &x in mono {
            let y = f64::from(self.filter.process(x));
            self.sum += y * y;
            self.filled += 1;
            self.counted &= counted;
            if self.filled == self.hop {
                self.end_hop();
            }
        }
    }

    fn end_hop(&mut self) {
        if self.hops.len() == BLOCK_HOPS {
            self.hops.pop_front();
        }
        self.hops.push_back((self.sum, self.counted));
        self.sum = 0.0;
        self.filled = 0;
        self.counted = true;
        if self.hops.len() < BLOCK_HOPS || !self.hops.iter().all(|&(_, counted)| counted) {
            return;
        }
        let sum: f64 = self.hops.iter().map(|&(sum, _)| sum).sum();
        let mean_square = sum / (BLOCK_HOPS * self.hop) as f64;
        if lufs(mean_square) > ABSOLUTE_GATE_LUFS {
            if self.window.len() == WINDOW_BLOCKS {
                self.window.pop_front();
            }
            self.window.push_back(mean_square);
        }
    }

    /// The loudness of the voice in LUFS, `None` before 20 s of speech.
    pub fn estimate(&self) -> Option<f32> {
        if self.speech_seconds() < MIN_SPEECH_SECONDS {
            return None;
        }
        let mean = self.window.iter().sum::<f64>() / self.window.len() as f64;
        let gate = lufs(mean) + RELATIVE_GATE_LU;
        let (sum, count) = self
            .window
            .iter()
            .filter(|&&mean_square| lufs(mean_square) > gate)
            .fold((0.0, 0usize), |(sum, count), &ms| (sum + ms, count + 1));
        (count > 0).then(|| lufs(sum / count as f64) as f32)
    }

    /// Speech in the window, in seconds (one hop per block).
    pub fn speech_seconds(&self) -> f32 {
        (self.window.len() as f64 * HOP_SECONDS) as f32
    }
}
