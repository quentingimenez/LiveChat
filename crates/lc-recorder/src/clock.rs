//! The recorder's timeline: 48 kHz frames since it started, from the
//! system's performance counter in 100 ns units (the unit WASAPI stamps
//! its packets with).

use crate::SAMPLE_RATE;

/// 100 ns ticks per second.
const TICKS_PER_SECOND: u128 = 10_000_000;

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

    proptest! {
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
