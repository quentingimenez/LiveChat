//! The promise of the start rule: once it passes, the playback never needs a
//! byte that is not here yet.

use std::time::Duration;

use lc_media::upload_pace::UploadPace;
use proptest::prelude::*;

/// Spacing of the observations, as in the server.
const POLL: f64 = 0.25;

/// One upload that sends `block` bytes at a time.
#[derive(Debug, Clone)]
struct Upload {
    size: f64,
    speed: f64,
    block: f64,
}

impl Upload {
    /// Bytes here after `seconds`: whole blocks, then the end of the file.
    fn received(&self, seconds: f64) -> f64 {
        let sent = (self.speed * seconds).min(self.size);
        if sent >= self.size {
            return self.size;
        }
        (sent / self.block).floor() * self.block
    }
}

/// Uploads of 5 s to 20 min, in blocks of 20 ms to half of the upload.
fn uploads() -> impl Strategy<Value = Upload> {
    (5.0..1_200.0_f64, 0.1e6..60.0e6_f64, 0.0..1.0_f64).prop_map(|(seconds, speed, part)| {
        let size = seconds * speed;
        let block_sec = 0.02 + part.powi(3) * (seconds / 2.0);
        Upload {
            size,
            speed,
            block: speed * block_sec,
        }
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    /// The media may be up to twice as dense as its average at its start, the
    /// player reads up to two seconds ahead, and the upload may slow down by a
    /// quarter just after the start.
    #[test]
    fn a_started_playback_never_waits_for_a_byte(
        upload in uploads(),
        // Media length, as a multiple of the upload time.
        ratio in 0.3..6.0_f64,
        density in 1.0..2.0_f64,
        slow_down in 1.0..1.25_f64,
    ) {
        let duration = ratio * upload.size / upload.speed;
        let mut pace = UploadPace::new(upload.size as u64);
        let mut step = 0_u32;
        let started = loop {
            step += 1;
            let now = f64::from(step) * POLL;
            let received = upload.received(now);
            if received >= upload.size {
                return Ok(());
            }
            pace.observe(received as u64, Duration::from_secs_f64(now));
            if pace.may_start(duration, Duration::from_secs_f64(now)) {
                break now;
            }
            if step > 20_000 {
                return Ok(());
            }
        };
        // From here, time passes `slow_down` times slower for the upload.
        let mut played = 0.0;
        while played < duration {
            let here = upload.received(started + played / slow_down);
            let ahead = played + 2.0;
            let needed = (density * upload.size * ahead / duration).min(upload.size);
            prop_assert!(
                here + 1.0 >= needed,
                "{played} s after a start at {started} s: {here} bytes here, {needed} needed"
            );
            played += (duration / 2_000.0).max(0.05);
        }
    }
}
