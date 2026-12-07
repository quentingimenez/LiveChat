//! The recorder's timeline: 48 kHz frames since it started, from the
//! system's performance counter in 100 ns units (the unit WASAPI stamps
//! its packets with).

use crate::SAMPLE_RATE;

/// 100 ns ticks per second.
const TICKS_PER_SECOND: u128 = 10_000_000;

/// Time `qpc` of a performance counter running at `frequency` ticks per
/// second, in the clock's 100 ns units, rounded down (0 for a frequency of
/// 0, saturating at the end of the clock).
pub fn qpc_to_ticks(qpc: u64, frequency: u64) -> u64 {
    let ticks = (u128::from(qpc) * TICKS_PER_SECOND)
        .checked_div(u128::from(frequency))
        .unwrap_or(0);
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

/// Converts performance-counter times to timeline positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    origin: u64,
}

impl Clock {
    /// A timeline starting at `origin` (100 ns ticks).
    pub fn new(origin: u64) -> Clock {
        Clock { origin }
    }

    /// The position of time `ticks`, rounded down; a time before the
    /// origin is position 0.
    pub fn frame(self, ticks: u64) -> u64 {
        let elapsed = u128::from(ticks.saturating_sub(self.origin));
        // At most u64::MAX × 48 000 / 10⁷: fits.
        u64::try_from(elapsed * u128::from(SAMPLE_RATE) / TICKS_PER_SECOND).unwrap_or(u64::MAX)
    }

    /// The earliest time of position `frame` (so that
    /// `frame(ticks(f)) == f`), saturating at the end of the clock.
    pub fn ticks(self, frame: u64) -> u64 {
        let rate = u128::from(SAMPLE_RATE);
        let elapsed = (u128::from(frame) * TICKS_PER_SECOND).div_ceil(rate);
        u64::try_from(elapsed)
            .unwrap_or(u64::MAX)
            .saturating_add(self.origin)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn one_second_is_48000_frames() {
        let clock = Clock::new(5_000);
        assert_eq!(clock.frame(5_000), 0);
        assert_eq!(clock.frame(5_000 + 10_000_000), 48_000);
        // 1 frame = 208.33 ticks: rounded down.
        assert_eq!(clock.frame(5_000 + 208), 0);
        assert_eq!(clock.frame(5_000 + 209), 1);
        assert_eq!(clock.ticks(48_000), 5_000 + 10_000_000);
    }

    #[test]
    fn a_time_before_the_origin_is_the_start() {
        assert_eq!(Clock::new(1_000).frame(10), 0);
    }

    #[test]
    fn far_times_never_overflow() {
        let clock = Clock::new(0);
        assert_eq!(
            clock.frame(u64::MAX),
            (u128::from(u64::MAX) * 48_000 / 10_000_000) as u64
        );
        assert_eq!(Clock::new(u64::MAX).ticks(u64::MAX), u64::MAX);
    }

    #[test]
    fn a_counter_time_converts_to_100_ns_units() {
        assert_eq!(qpc_to_ticks(10_000_000, 10_000_000), 10_000_000);
        assert_eq!(qpc_to_ticks(3_000_000, 3_000_000), 10_000_000);
        assert_eq!(qpc_to_ticks(24_000_000, 24_000_000), 10_000_000);
        // 1 tick of a 3 MHz counter: 3.33 units, rounded down; 2 ticks 6.67.
        assert_eq!(qpc_to_ticks(1, 3_000_000), 3);
        assert_eq!(qpc_to_ticks(2, 3_000_000), 6);
        // 1 tick of a 3 579 545 Hz counter (the ACPI timer's).
        assert_eq!(qpc_to_ticks(3_579_545 * 7 + 1, 3_579_545), 70_000_002);
    }

    #[test]
    fn a_counter_without_a_frequency_or_far_away_never_fails() {
        assert_eq!(qpc_to_ticks(7, 0), 0);
        assert_eq!(qpc_to_ticks(u64::MAX, 1), u64::MAX);
        assert_eq!(qpc_to_ticks(u64::MAX, u64::MAX), 10_000_000);
        // Just past the end of the clock at 1 MHz.
        assert_eq!(qpc_to_ticks(u64::MAX / 10 + 1, 1_000_000), u64::MAX);
        assert_eq!(qpc_to_ticks(u64::MAX / 10, 1_000_000), u64::MAX / 10 * 10);
    }

    proptest! {
        /// Converting a counter time gives the exact time, rounded down.
        #[test]
        fn a_counter_time_is_exact_to_the_unit(
            qpc in 0u64..1 << 56,
            frequency in prop::sample::select(vec![1_000_000u64, 3_000_000, 3_579_545, 10_000_000, 14_318_180, 24_000_000]),
        ) {
            let ticks = u128::from(qpc_to_ticks(qpc, frequency));
            let exact = u128::from(qpc) * 10_000_000;
            prop_assert!(ticks * u128::from(frequency) <= exact);
            prop_assert!((ticks + 1) * u128::from(frequency) > exact);
        }

        #[test]
        fn frame_and_ticks_round_trip(origin in 0u64..1 << 60, frame in 0u64..1 << 40) {
            let clock = Clock::new(origin);
            prop_assert_eq!(clock.frame(clock.ticks(frame)), frame);
        }

        #[test]
        fn later_times_never_give_earlier_frames(origin in 0u64..1 << 60, a in 0u64..1 << 62, b in 0u64..1 << 62) {
            let clock = Clock::new(origin);
            let (early, late) = if a <= b { (a, b) } else { (b, a) };
            prop_assert!(clock.frame(early) <= clock.frame(late));
        }
    }
}
