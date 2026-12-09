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
