//! Helpers shared by the tests of `lc-audio`.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use lc_audio::decode::Clip;

/// A reference file of `tests/fixtures`.
pub fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// One channel of interleaved stereo (0 left, 1 right).
pub fn channel(stereo: &[f32], side: usize) -> Vec<f32> {
    stereo.iter().skip(side).step_by(2).copied().collect()
}

/// Power of `frequency` in `samples` at `rate` (Goertzel), normalised so
/// a full-scale sine reads about 0.25.
pub fn power(samples: &[f32], rate: f64, frequency: f64) -> f64 {
    let omega = std::f64::consts::TAU * frequency / rate;
    let coefficient = 2.0 * omega.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &x in samples {
        let s = f64::from(x) + coefficient * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let n = samples.len().max(1) as f64;
    (s1 * s1 + s2 * s2 - coefficient * s1 * s2) / (n * n)
}

/// Root mean square.
pub fn rms(samples: &[f32]) -> f64 {
    let n = samples.len().max(1) as f64;
    (samples
        .iter()
        .map(|&x| f64::from(x) * f64::from(x))
        .sum::<f64>()
        / n)
        .sqrt()
}

/// The middle half of a signal (away from encoder ramps and resampler
/// edges).
pub fn middle(samples: &[f32]) -> &[f32] {
    let quarter = samples.len() / 4;
    &samples[quarter..samples.len() - quarter]
}

/// A clip of `frames` frames, every sample `value` on both sides.
pub fn constant_clip(frames: usize, value: f32) -> Arc<Clip> {
    Arc::new(Clip::from_stereo(vec![value; frames * 2]))
}

/// A clip whose left and right samples of frame `i` are `f(i)`.
pub fn clip_of(frames: usize, f: impl Fn(usize) -> f32) -> Arc<Clip> {
    let mut samples = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        samples.push(f(i));
        samples.push(f(i));
    }
    Arc::new(Clip::from_stereo(samples))
}

/// A clip whose left and right samples of frame `i` are `left(i)` and
/// `right(i)`.
pub fn stereo_clip_of(
    frames: usize,
    left: impl Fn(usize) -> f32,
    right: impl Fn(usize) -> f32,
) -> Arc<Clip> {
    let mut samples = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        samples.push(left(i));
        samples.push(right(i));
    }
    Arc::new(Clip::from_stereo(samples))
}

/// A two-pole resonator at `frequency` Hz of bandwidth `width` Hz, for
/// samples at `rate` Hz, with unity gain near its peak.
struct Resonator {
    gain: f64,
    c1: f64,
    c2: f64,
    y: [f64; 2],
}

impl Resonator {
    fn new(rate: f64, frequency: f64, width: f64) -> Resonator {
        let r = (-std::f64::consts::PI * width / rate).exp();
        Resonator {
            gain: 1.0 - r,
            c1: 2.0 * r * (std::f64::consts::TAU * frequency / rate).cos(),
            c2: -r * r,
            y: [0.0; 2],
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        let y = self.gain * x + self.c1 * self.y[0] + self.c2 * self.y[1];
        self.y = [y, self.y[0]];
        y
    }
}

/// `seconds` of a synthetic voice at `rate`, in syllables of 250 ms: a
/// 60 ms fricative (hiss), a 150 ms vowel, 40 ms of silence. The vowels
/// change every syllable (their first three formants); their source is a
/// pulse train around `pitch` Hz (an intonation of ±15 % and 1 % of jitter
/// from period to period), or, for `None`, a hiss: a whisper. `seed` picks
/// the vowels and the hiss. Its level is about −25 LUFS, not exactly.
pub fn voice(rate: u32, pitch: Option<f64>, seconds: f64, seed: u32) -> Vec<f32> {
    const VOWELS: [[f64; 3]; 4] = [
        [700.0, 1_200.0, 2_600.0],
        [300.0, 2_300.0, 3_000.0],
        [500.0, 900.0, 2_400.0],
        [400.0, 1_900.0, 2_600.0],
    ];
    let fs = f64::from(rate);
    let mut seed = seed;
    let mut random = move || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(seed) / f64::from(u32::MAX) * 2.0 - 1.0
    };
    let syllable = (fs * 0.25) as usize;
    let (fricative, vowel_end, ramp) = (fs * 0.06, fs * 0.21, fs * 0.02);
    let mut formants: Vec<Resonator> = Vec::new();
    let (mut phase, mut jitter, mut glottis, mut last_hiss) = (0.0f64, 1.0f64, 0.0f64, 0.0f64);
    (0..(fs * seconds) as usize)
        .map(|i| {
            let at = (i % syllable) as f64;
            if i % syllable == 0 {
                let vowel = VOWELS[((random() + 1.0) * 2.0) as usize % VOWELS.len()];
                formants = vec![
                    Resonator::new(fs, vowel[0], 80.0),
                    Resonator::new(fs, vowel[1], 90.0),
                    Resonator::new(fs, vowel[2], 120.0),
                ];
            }
            let hiss = random();
            let source = match pitch {
                Some(pitch) => {
                    let sung =
                        pitch * (1.0 + 0.15 * (std::f64::consts::TAU * 0.7 * i as f64 / fs).sin());
                    phase += sung / fs * jitter;
                    let pulse = if phase >= 1.0 {
                        phase -= 1.0;
                        jitter = 1.0 + 0.01 * random();
                        1.0
                    } else {
                        0.0
                    };
                    glottis = 0.97 * glottis + pulse;
                    glottis + 0.02 * hiss
                }
                None => hiss * 0.3,
            };
            let sample = if at < fricative {
                let high = hiss - last_hiss;
                high * 0.08
            } else if at < vowel_end {
                let envelope =
                    ((at - fricative) / ramp).min(1.0) * ((vowel_end - at) / ramp).min(1.0);
                formants.iter_mut().map(|f| f.process(source)).sum::<f64>() * envelope * 0.5
            } else {
                0.0
            };
            last_hiss = hiss;
            sample as f32
        })
        .collect()
}
