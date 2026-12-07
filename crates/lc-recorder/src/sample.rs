//! Sample conversion and the silence test.

/// Peak (in 16-bit units) at or below which a track counts as silent:
/// about −60 dBFS, under the noise floor of a microphone in use but above
/// the dither some applications output while they play nothing.
pub const SILENCE_PEAK: u16 = 33;

/// A float sample (full scale ±1.0) as a 16-bit one, rounded; out-of-range
/// values clip and a non-finite value is silence.
pub fn to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    // In range after the clamp: the cast cannot saturate.
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
}

/// Largest magnitude of `samples`, in 16-bit units (`i16::MIN` gives 32768).
pub fn peak(samples: &[i16]) -> u16 {
    samples
        .iter()
        .map(|sample| sample.unsigned_abs())
        .max()
        .unwrap_or(0)
}

/// Nothing in `samples` rises above [`SILENCE_PEAK`].
pub fn is_silent(samples: &[i16]) -> bool {
    peak(samples) <= SILENCE_PEAK
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn full_scale_maps_to_the_ends_of_the_range() {
        assert_eq!(to_i16(1.0), i16::MAX);
        assert_eq!(to_i16(-1.0), -i16::MAX);
        assert_eq!(to_i16(0.0), 0);
        assert_eq!(to_i16(0.5), 16_384);
        assert_eq!(to_i16(-0.5), -16_384);
    }

    #[test]
    fn out_of_range_and_non_finite_samples_never_wrap() {
        assert_eq!(to_i16(3.0), i16::MAX);
        assert_eq!(to_i16(-3.0), -i16::MAX);
        assert_eq!(to_i16(f32::INFINITY), 0);
        assert_eq!(to_i16(f32::NEG_INFINITY), 0);
        assert_eq!(to_i16(f32::NAN), 0);
    }

    #[test]
    fn the_silence_threshold_is_inclusive() {
        let limit = SILENCE_PEAK as i16;
        assert!(is_silent(&[]));
        assert!(is_silent(&[0, limit, -limit, 3]));
        assert!(!is_silent(&[0, limit + 1]));
        assert!(!is_silent(&[-(limit + 1), 0]));
        assert_eq!(peak(&[i16::MIN]), 32_768);
        assert!(!is_silent(&[i16::MIN]));
    }

    proptest! {
        #[test]
        fn conversion_is_monotonic(a in -2.0f32..2.0, b in -2.0f32..2.0) {
            let (low, high) = if a <= b { (a, b) } else { (b, a) };
            prop_assert!(to_i16(low) <= to_i16(high));
        }

        #[test]
        fn a_sample_inside_full_scale_converts_within_half_a_step(sample in -1.0f32..=1.0) {
            let error = (f32::from(to_i16(sample)) - sample * 32_767.0).abs();
            prop_assert!(error <= 0.5 + 1e-3, "{sample} -> {}", to_i16(sample));
        }

        #[test]
        fn the_peak_is_the_largest_magnitude(samples in prop::collection::vec(any::<i16>(), 0..64)) {
            let expected = samples.iter().map(|s| i32::from(*s).abs()).max().unwrap_or(0);
            prop_assert_eq!(i32::from(peak(&samples)), expected);
        }
    }
}
