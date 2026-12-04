//! Decides when an upload may start playing before its end.
//!
//! A play that starts too early freezes on every overlay, so the rule only
//! passes when the rest of the file should arrive before the player needs it,
//! even if the upload slows down a little. See [`UploadPace::may_start`].
//!
//! The module is pure: the caller gives the time since the upload was opened
//! and the number of bytes received.

use std::collections::VecDeque;
use std::time::Duration;

/// The start of a media may be this many times denser than its average.
const START_DENSITY: f64 = 2.0;
/// The upload may become this many times slower after the start.
const SLOW_DOWN: f64 = 1.25;
/// Delay of the conversion, plus a first buffer, in seconds.
const MARGIN_SEC: f64 = 3.0;
/// Shortest silence to expect: a proxy that stores each part before passing it
/// on makes one silence per part, and the overlay sends parts of this length.
const MIN_SILENCE_SEC: f64 = 2.0;
/// Span of the recent upload speed.
const RECENT: Duration = Duration::from_secs(10);
/// A started upload with no byte for this long, plus twice its longest silence
/// before the start, is considered lost.
const STALL_FLOOR: Duration = Duration::from_secs(30);

/// Progress of one upload.
#[derive(Debug)]
pub struct UploadPace {
    size: u64,
    received: u64,
    last_progress: Duration,
    longest_silence: Duration,
    /// What was received at each observation, oldest first. The first sample is
    /// the newest one that is at least [`RECENT`] old.
    recent: VecDeque<(Duration, u64)>,
}

impl UploadPace {
    /// A new upload of `size` bytes, opened at time zero.
    #[must_use]
    pub fn new(size: u64) -> Self {
        Self {
            size,
            received: 0,
            last_progress: Duration::ZERO,
            longest_silence: Duration::ZERO,
            recent: VecDeque::from([(Duration::ZERO, 0)]),
        }
    }

    /// Records that `received` bytes are here, `elapsed` after the opening.
    pub fn observe(&mut self, received: u64, elapsed: Duration) {
        if received > self.received {
            self.longest_silence = self.longest_silence(elapsed);
            self.last_progress = elapsed;
            self.received = received;
        }
        self.recent.push_back((elapsed, self.received));
        while self
            .recent
            .get(1)
            .is_some_and(|(at, _)| elapsed.saturating_sub(*at) >= RECENT)
        {
            self.recent.pop_front();
        }
    }

    /// Longest time without any byte, the current one included.
    #[must_use]
    pub fn longest_silence(&self, elapsed: Duration) -> Duration {
        self.longest_silence
            .max(elapsed.saturating_sub(self.last_progress))
    }

    /// Whether a media of `duration_sec` seconds may start playing now.
    ///
    /// With `rest` the time the missing bytes need and `silence` the longest
    /// silence, both stretched by [`SLOW_DOWN`], the play starts when:
    ///
    /// - `rest + silence + margin <= duration / 2`: the last byte is here before
    ///   the player can need it, even if the start is twice as dense;
    /// - `silence + margin <= received share x duration / 2`: what is here
    ///   covers the next silence.
    #[must_use]
    pub fn may_start(&self, duration_sec: f64, elapsed: Duration) -> bool {
        // An infinite duration would pass; NaN and a zero speed never do.
        if !duration_sec.is_finite() {
            return false;
        }
        let covered = duration_sec / START_DENSITY;
        let silence = self
            .longest_silence(elapsed)
            .as_secs_f64()
            .max(MIN_SILENCE_SEC);
        let rest = self.size.saturating_sub(self.received) as f64 / self.rate(elapsed);
        let here = self.received as f64 / self.size as f64;
        (rest + silence) * SLOW_DOWN + MARGIN_SEC <= covered
            && silence * SLOW_DOWN + MARGIN_SEC <= here * covered
    }

    /// Whether a play started after `silence_before_start` lost its upload.
    #[must_use]
    pub fn stalled(&self, silence_before_start: Duration, elapsed: Duration) -> bool {
        elapsed.saturating_sub(self.last_progress) > STALL_FLOOR + silence_before_start * 2
    }

    /// Upload speed in bytes per second: the lower of the average since the
    /// opening and the recent one, so a burst never looks like a fast upload.
    fn rate(&self, elapsed: Duration) -> f64 {
        let Some((recent_at, recent_bytes)) = self.recent.front() else {
            return 0.0;
        };
        let average = speed(self.received, elapsed);
        let recent = speed(
            self.received.saturating_sub(*recent_bytes),
            elapsed.saturating_sub(*recent_at),
        );
        average.min(recent)
    }
}

fn speed(bytes: u64, time: Duration) -> f64 {
    let seconds = time.as_secs_f64();
    if seconds > 0.0 {
        bytes as f64 / seconds
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// Upload of 60 MB, seen every 250 ms at 1 MB/s, for `seconds`.
    fn steady(seconds: u64) -> (UploadPace, Duration) {
        let mut pace = UploadPace::new(60_000_000);
        for step in 1..=seconds * 4 {
            pace.observe(step * 250_000, Duration::from_millis(step * 250));
        }
        (pace, Duration::from_secs(seconds))
    }

    #[test]
    fn starts_when_the_rest_arrives_in_half_the_media() {
        // (60 - t + 2) x 1.25 + 3 <= 100 / 2 as soon as t >= 24.4 s.
        let (early, now) = steady(24);
        assert!(!early.may_start(100.0, now));
        let (late, now) = steady(25);
        assert!(late.may_start(100.0, now));
    }

    #[test]
    fn waits_when_the_rest_is_too_slow() {
        let (pace, now) = steady(50);
        assert!(!pace.may_start(20.0, now));
    }

    #[test]
    fn waits_until_what_is_here_covers_the_longest_silence() {
        // The rest would arrive in time from the first second, but what is here
        // only covers (B / S) x D / 2: 2 x 1.25 + 3 = 5.5 s need 1.65 MB.
        let mut pace = UploadPace::new(60_000_000);
        pace.observe(1_600_000, Duration::from_millis(250));
        assert!(!pace.may_start(400.0, Duration::from_millis(250)));
        pace.observe(1_700_000, Duration::from_millis(500));
        assert!(pace.may_start(400.0, Duration::from_millis(500)));
    }

    #[test]
    fn a_current_silence_counts() {
        let (pace, now) = steady(25);
        assert!(pace.may_start(100.0, now));
        let later = now + Duration::from_secs(8);
        assert_eq!(pace.longest_silence(later), Duration::from_secs(8));
        assert!(!pace.may_start(100.0, later));
    }

    #[test]
    fn the_wait_before_the_first_byte_is_a_silence() {
        let mut pace = UploadPace::new(60_000_000);
        pace.observe(0, Duration::from_secs(4));
        pace.observe(40_000_000, Duration::from_secs(5));
        assert_eq!(
            pace.longest_silence(Duration::from_secs(5)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn a_past_silence_is_remembered() {
        let mut pace = UploadPace::new(60_000_000);
        pace.observe(1_000_000, Duration::from_secs(1));
        pace.observe(2_000_000, Duration::from_secs(9));
        pace.observe(3_000_000, Duration::from_secs(10));
        assert_eq!(
            pace.longest_silence(Duration::from_secs(10)),
            Duration::from_secs(8)
        );
    }

    #[test]
    fn a_recent_slow_down_blocks_the_start() {
        // 40 MB in 20 s, then 1 MB in 12 s: the average still looks fast.
        let mut pace = UploadPace::new(60_000_000);
        for step in 1..=80_u64 {
            pace.observe(step * 500_000, Duration::from_millis(step * 250));
        }
        assert!(pace.may_start(100.0, Duration::from_secs(20)));
        for step in 1..=48_u64 {
            pace.observe(
                40_000_000 + step * 20_833,
                Duration::from_millis(20_000 + step * 250),
            );
        }
        assert!(!pace.may_start(100.0, Duration::from_secs(32)));
    }

    #[test]
    fn a_recent_speed_up_is_not_trusted_alone() {
        // 1 MB in 30 s, then 10 MB/s for 3 s: the average stays the lower one.
        let mut pace = UploadPace::new(60_000_000);
        for step in 1..=120_u64 {
            pace.observe(step * 8_333, Duration::from_millis(step * 250));
        }
        for step in 1..=12_u64 {
            pace.observe(
                1_000_000 + step * 2_500_000,
                Duration::from_millis(30_000 + step * 250),
            );
        }
        // 29 MB left at 31 MB / 33 s need about 31 s, at 3 MB/s only 10 s.
        assert!(!pace.may_start(60.0, Duration::from_secs(33)));
        assert!(pace.may_start(100.0, Duration::from_secs(33)));
    }

    #[test]
    fn a_burst_does_not_look_like_a_fast_upload() {
        // One block of 20 MB after 20 s of silence, seen at once.
        let mut pace = UploadPace::new(60_000_000);
        for step in 1..80_u64 {
            pace.observe(0, Duration::from_millis(step * 250));
        }
        pace.observe(20_000_000, Duration::from_secs(20));
        // The next block is 20 s away and the end 40 s away.
        assert!(!pace.may_start(120.0, Duration::from_secs(20)));
        // A long enough media may start: 60 x 1.25 + 3 = 78 s.
        assert!(pace.may_start(170.0, Duration::from_secs(20)));
    }

    #[test]
    fn an_unknown_or_zero_duration_never_starts() {
        let (pace, now) = steady(59);
        for duration in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(!pace.may_start(duration, now), "{duration}");
        }
    }

    /// What is here at the opening says nothing about the speed.
    #[test]
    fn nothing_starts_at_the_opening() {
        let mut pace = UploadPace::new(60_000_000);
        pace.observe(30_000_000, Duration::ZERO);
        assert!(!pace.may_start(1_000_000.0, Duration::ZERO));
    }

    #[test]
    fn nothing_received_never_starts() {
        let pace = UploadPace::new(60_000_000);
        assert!(!pace.may_start(100_000.0, Duration::ZERO));
        assert!(!pace.may_start(100_000.0, Duration::from_secs(1)));
        let mut empty = UploadPace::new(0);
        empty.observe(0, Duration::from_secs(1));
        assert!(!empty.may_start(100_000.0, Duration::from_secs(1)));
    }

    #[test]
    fn a_stall_is_longer_than_the_silences_already_seen() {
        let (pace, now) = steady(25);
        let before = Duration::from_secs(20);
        assert!(!pace.stalled(before, now + Duration::from_secs(70)));
        assert!(pace.stalled(before, now + Duration::from_millis(70_001)));
        assert!(!pace.stalled(Duration::ZERO, now + Duration::from_secs(30)));
        assert!(pace.stalled(Duration::ZERO, now + Duration::from_millis(30_001)));
    }

    #[test]
    fn only_the_current_silence_is_a_stall() {
        let mut pace = UploadPace::new(60_000_000);
        pace.observe(1_000_000, Duration::from_secs(1));
        pace.observe(2_000_000, Duration::from_secs(100));
        assert!(!pace.stalled(Duration::ZERO, Duration::from_secs(101)));
    }
}
