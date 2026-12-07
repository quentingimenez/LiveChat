//! Streaming linear resampler for the clean microphone.
//!
//! The APO writes the clean microphone at its device's rate (48 kHz on
//! most, 44.1 or 16 kHz on some); the replay lanes run at 48 kHz. Linear
//! interpolation is enough for a voice track that is cut and mixed in the
//! editor afterwards; it has no anti-alias filter, so a device above
//! 48 kHz may fold some content above 24 kHz down.

/// Mono resampler from one rate to another, fed block by block.
#[derive(Debug, Clone)]
pub struct Resampler {
    from: u32,
    to: u32,
    /// Input samples received before the current block.
    consumed: u64,
    /// The last sample of the previous block (index `consumed - 1`).
    previous: f32,
    /// Position of the next output sample in the input, times `to`.
    next: u128,
}

impl Resampler {
    /// Rates of 0 count as 1.
    pub fn new(from: u32, to: u32) -> Resampler {
        Resampler {
            from: from.max(1),
            to: to.max(1),
            consumed: 0,
            previous: 0.0,
            next: 0,
        }
    }

    pub fn input_rate(&self) -> u32 {
        self.from
    }

    /// Appends to `out` every output sample `input` completes.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.from == self.to {
            out.extend_from_slice(input);
            return;
        }
        let to = u128::from(self.to);
        let available = u128::from(self.consumed) + input.len() as u128;
        let sample = |index: u128| -> f32 {
            match index.checked_sub(u128::from(self.consumed)) {
                // Before this block: only the previous block's last sample
                // is ever asked for.
                None => self.previous,
                Some(offset) => usize::try_from(offset)
                    .ok()
                    .and_then(|offset| input.get(offset))
                    .copied()
                    .unwrap_or(0.0),
            }
        };
        loop {
            let index = self.next / to;
            if index + 1 >= available {
                break;
            }
            let fraction = (self.next % to) as f32 / self.to as f32;
            let (a, b) = (sample(index), sample(index + 1));
            out.push(a + (b - a) * fraction);
            self.next += u128::from(self.from);
        }
        if let Some(last) = input.last() {
            self.previous = *last;
        }
        self.consumed = self.consumed.saturating_add(input.len() as u64);
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn run(resampler: &mut Resampler, input: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        resampler.process(input, &mut out);
        out
    }

    #[test]
    fn the_same_rate_passes_samples_through_at_once() {
        let mut resampler = Resampler::new(48_000, 48_000);
        assert_eq!(run(&mut resampler, &[0.1, 0.2, 0.3]), vec![0.1, 0.2, 0.3]);
        assert_eq!(run(&mut resampler, &[0.4]), vec![0.4]);
    }

    #[test]
    fn doubling_the_rate_adds_the_midpoints() {
        let mut resampler = Resampler::new(24_000, 48_000);
        let out = run(&mut resampler, &[0.0, 1.0, 0.0, -1.0]);
        assert_eq!(out, vec![0.0, 0.5, 1.0, 0.5, 0.0, -0.5]);
        // The last midpoint waits for the next sample.
        assert_eq!(run(&mut resampler, &[1.0]), vec![-1.0, 0.0]);
    }

    #[test]
    fn halving_the_rate_keeps_every_other_sample() {
        let mut resampler = Resampler::new(96_000, 48_000);
        let out = run(&mut resampler, &[0.0, 0.1, 0.2, 0.3, 0.4, 0.5]);
        assert_eq!(out, vec![0.0, 0.2, 0.4]);
    }

    #[test]
    fn a_tone_keeps_its_pitch() {
        // 1 kHz at 44.1 kHz becomes 1 kHz at 48 kHz.
        let input: Vec<f32> = (0..44_100)
            .map(|n| (std::f32::consts::TAU * 1_000.0 * n as f32 / 44_100.0).sin())
            .collect();
        let out = run(&mut Resampler::new(44_100, 48_000), &input);
        assert!((out.len() as i64 - 48_000).abs() <= 1, "{}", out.len());
        for (n, sample) in out.iter().enumerate() {
            let expected = (std::f32::consts::TAU * 1_000.0 * n as f32 / 48_000.0).sin();
            assert!(
                (sample - expected).abs() < 0.01,
                "sample {n}: {sample} vs {expected}"
            );
        }
    }

    #[test]
    fn zero_rates_do_not_divide_by_zero() {
        assert_eq!(Resampler::new(16_000, 48_000).input_rate(), 16_000);
        let mut resampler = Resampler::new(0, 0);
        assert_eq!(resampler.input_rate(), 1);
        assert_eq!(run(&mut resampler, &[0.5]), vec![0.5]);
    }

    proptest! {
        /// Cutting the input into blocks never changes the output.
        #[test]
        fn blocks_give_the_same_output_as_one_call(
            from in 8_000u32..=96_000,
            input in prop::collection::vec(-1.0f32..1.0, 0..2_000),
            cuts in prop::collection::vec(0usize..2_000, 0..12),
        ) {
            let whole = run(&mut Resampler::new(from, 48_000), &input);
            let mut cuts: Vec<usize> = cuts.into_iter().map(|cut| cut.min(input.len())).collect();
            cuts.sort_unstable();
            let mut resampler = Resampler::new(from, 48_000);
            let mut pieces = Vec::new();
            let mut start = 0;
            for cut in cuts.into_iter().chain([input.len()]) {
                resampler.process(&input[start..cut], &mut pieces);
                start = cut;
            }
            prop_assert_eq!(pieces, whole);
        }

        /// The output has the length the ratio gives, short of what the
        /// last input sample holds back (it waits for the next one), and
        /// stays within the input's range.
        #[test]
        fn the_output_follows_the_ratio(
            from in 8_000u32..=96_000,
            input in prop::collection::vec(-1.0f32..1.0, 1..4_000),
        ) {
            let out = run(&mut Resampler::new(from, 48_000), &input);
            // One output per output period strictly inside the span of
            // the input received, the last sample still waiting.
            let span = (input.len() - 1) as f64 * 48_000.0 / f64::from(from);
            prop_assert!(out.len() as f64 >= span - 1e-9, "{} vs {span}", out.len());
            prop_assert!(out.len() as f64 <= span + 1.0, "{} vs {span}", out.len());
            let low = input.iter().copied().fold(f32::INFINITY, f32::min);
            let high = input.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            for sample in out {
                prop_assert!(sample >= low - 1e-6 && sample <= high + 1e-6);
            }
        }
    }
}
