//! Where each captured block of one stream goes on the timeline.
//!
//! A stream (the microphone, the soundboard mix, one process loopback)
//! delivers blocks stamped with their capture time. Writing each block at
//! its own stamp would tear the sound: stamps jitter (the microphone's are
//! taken when the recorder polls) and the device clock drifts from the
//! system clock. The placer keeps a stream contiguous and follows its
//! stamps through a smoothed error instead:
//!
//! - a block normally goes right after the previous one;
//! - when the smoothed error passes [`TOLERANCE_FRAMES`], one correction
//!   moves the stream back onto its stamps: a short silence when it ran
//!   early, a few dropped frames when it ran late;
//! - a stamp more than [`RESYNC_FRAMES`] away (a stream that paused, a lost
//!   packet run) re-anchors the stream on it at once.
//!
//! A stream never overlaps its own frames: positions only go forward.

/// Smoothed error beyond which a stream is moved back onto its stamps
/// (5 ms at 48 kHz).
pub const TOLERANCE_FRAMES: u64 = 240;
/// Error beyond which a stream re-anchors on its stamp at once (200 ms).
pub const RESYNC_FRAMES: u64 = 9_600;
/// Weight of a new error in the smoothed one: 1 / `SMOOTHING`.
const SMOOTHING: i128 = 8;
/// Fixed-point scale of the smoothed error.
const SCALE: i128 = 256;

/// Where a block goes: its frames from `skip` on are written from position
/// `at` (the first `skip` frames are dropped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub at: u64,
    pub skip: usize,
}

/// Placement state of one stream.
#[derive(Debug, Clone, Default)]
pub struct Placer {
    /// Position right after the last frame written.
    next: Option<u64>,
    /// Smoothed `stamp - next`, times `SCALE`.
    error: i128,
}

impl Placer {
    pub fn new() -> Placer {
        Placer::default()
    }

    /// Where a block of `frames` frames whose first frame was captured at
    /// timeline position `stamp` goes.
    pub fn place(&mut self, stamp: u64, frames: usize) -> Placement {
        let Some(next) = self.next else {
            return self.anchor(stamp, frames);
        };
        let error = i128::from(stamp) - i128::from(next);
        if error > i128::from(RESYNC_FRAMES) {
            return self.anchor(stamp, frames);
        }
        if error < -i128::from(RESYNC_FRAMES) {
            // Every frame before `next` belongs where the stream already
            // wrote: drop them, keep the rest right after.
            self.error = 0;
            return self.write(next, drop_count(next - stamp, frames), frames);
        }
        self.error += (error * SCALE - self.error) / SMOOTHING;
        let smoothed = self.error / SCALE;
        if smoothed > i128::from(TOLERANCE_FRAMES) {
            // Running early: a short silence brings it back onto its stamps.
            // What is left is the fraction of a frame the silence cannot move.
            self.error %= SCALE;
            let at = next.saturating_add(u64::try_from(smoothed).unwrap_or(0));
            return self.write(at, 0, frames);
        }
        if smoothed < -i128::from(TOLERANCE_FRAMES) {
            // Running late: drop frames (what this block cannot drop, the
            // next ones will).
            let skip = drop_count(u64::try_from(-smoothed).unwrap_or(0), frames);
            self.error += skip as i128 * SCALE;
            return self.write(next, skip, frames);
        }
        self.write(next, 0, frames)
    }

    /// Starts the stream over on `stamp`.
    fn anchor(&mut self, stamp: u64, frames: usize) -> Placement {
        self.error = 0;
        self.write(stamp, 0, frames)
    }

    /// Records where the block went.
    fn write(&mut self, at: u64, skip: usize, frames: usize) -> Placement {
        let written = frames.saturating_sub(skip) as u64;
        self.next = Some(at.saturating_add(written));
        Placement { at, skip }
    }

    /// Forgets the stream: its next block anchors on its own stamp.
    pub fn reset(&mut self) {
        *self = Placer::default();
    }
}

/// `wanted` frames to drop, at most the block's `frames`.
fn drop_count(wanted: u64, frames: usize) -> usize {
    usize::try_from(wanted).unwrap_or(usize::MAX).min(frames)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const BLOCK: usize = 480;
    const TOL: i128 = TOLERANCE_FRAMES as i128;

    #[test]
    fn the_first_block_anchors_on_its_stamp() {
        let mut placer = Placer::new();
        assert_eq!(placer.place(5_000, BLOCK), Placement { at: 5_000, skip: 0 });
    }

    #[test]
    fn exact_stamps_give_back_to_back_blocks() {
        let mut placer = Placer::new();
        for index in 0..100u64 {
            let stamp = 1_000 + index * BLOCK as u64;
            assert_eq!(placer.place(stamp, BLOCK), Placement { at: stamp, skip: 0 });
        }
    }

    #[test]
    fn small_jitter_keeps_the_stream_contiguous() {
        let mut placer = Placer::new();
        let mut next = 0;
        for index in 0..200u64 {
            let jitter: i64 = if index % 2 == 0 { 100 } else { -100 };
            let stamp = (10_000 + index * BLOCK as u64).saturating_add_signed(jitter);
            let placement = placer.place(stamp, BLOCK);
            if index > 0 {
                assert_eq!(placement, Placement { at: next, skip: 0 }, "block {index}");
            }
            next = placement.at + BLOCK as u64;
        }
    }

    #[test]
    fn a_stream_running_early_gets_one_silence_then_follows_again() {
        // Stamps 300 frames later than the blocks' lengths explain: the
        // device lost time (or the poll came late once and for all).
        let mut placer = Placer::new();
        placer.place(0, BLOCK);
        let mut gaps = 0;
        let mut next = BLOCK as u64;
        for index in 1..60u64 {
            let placement = placer.place(index * BLOCK as u64 + 300, BLOCK);
            assert_eq!(placement.skip, 0);
            assert!(placement.at >= next);
            if placement.at > next {
                gaps += 1;
            }
            next = placement.at + BLOCK as u64;
        }
        assert_eq!(gaps, 1);
        assert!(next.abs_diff(60 * BLOCK as u64 + 300) <= TOLERANCE_FRAMES);
    }

    #[test]
    fn a_stream_running_late_drops_frames_once() {
        let mut placer = Placer::new();
        placer.place(10_000, BLOCK);
        let mut dropped = 0;
        let mut next = 10_000 + BLOCK as u64;
        for index in 1..60u64 {
            let placement = placer.place(10_000 + index * BLOCK as u64 - 300, BLOCK);
            assert_eq!(placement.at, next);
            dropped += placement.skip;
            next = placement.at + (BLOCK - placement.skip) as u64;
        }
        assert!(
            dropped > TOLERANCE_FRAMES as usize && dropped <= 300,
            "{dropped}"
        );
    }

    #[test]
    fn a_far_stamp_re_anchors_at_once() {
        let mut placer = Placer::new();
        placer.place(0, BLOCK);
        let far = BLOCK as u64 + RESYNC_FRAMES + 1;
        assert_eq!(placer.place(far, BLOCK), Placement { at: far, skip: 0 });
        // Backwards too: a stream restarted with an older clock.
        assert_eq!(
            placer.place(10, BLOCK),
            Placement {
                at: far + BLOCK as u64,
                skip: BLOCK
            }
        );
    }

    #[test]
    fn a_stamp_just_inside_the_resync_distance_does_not_re_anchor() {
        let mut placer = Placer::new();
        placer.place(0, BLOCK);
        let near = BLOCK as u64 + RESYNC_FRAMES;
        // One smoothed step towards it instead (1/8 of the error).
        assert_eq!(
            placer.place(near, BLOCK).at,
            BLOCK as u64 + RESYNC_FRAMES / 8
        );
    }

    #[test]
    fn a_far_late_block_drops_exactly_what_the_stream_already_wrote() {
        let next = 20_000 + BLOCK as u64;
        let late = RESYNC_FRAMES + 1;
        let mut placer = Placer::new();
        placer.place(20_000, BLOCK);
        assert_eq!(
            placer.place(next - late, 20_000),
            Placement {
                at: next,
                skip: late as usize
            }
        );
        // Right at the resync distance: one smoothed step (1/8 of the error).
        let mut placer = Placer::new();
        placer.place(20_000, BLOCK);
        assert_eq!(
            placer.place(next - RESYNC_FRAMES, 20_000),
            Placement {
                at: next,
                skip: (RESYNC_FRAMES / 8) as usize
            }
        );
    }

    #[test]
    fn a_smoothed_error_of_exactly_the_tolerance_moves_nothing() {
        // One block's error weighs 1/8 in the smoothed one.
        let next = 10_000 + BLOCK as u64;
        let step = 8 * TOLERANCE_FRAMES;
        for (stamp, moved) in [
            (next + step, false),
            (next - step, false),
            (next + step + 8, true),
            (next - step - 8, true),
        ] {
            let mut placer = Placer::new();
            placer.place(10_000, BLOCK);
            let placement = placer.place(stamp, BLOCK);
            assert_eq!(
                placement.at > next || placement.skip > 0,
                moved,
                "{stamp}: {placement:?}"
            );
            assert!(placement.at >= next);
        }
    }

    #[test]
    fn a_correction_uses_up_the_error_it_corrects() {
        // Early by 4000 frames: one silence; a block stamped where the
        // stream now is follows on without a second one.
        let mut placer = Placer::new();
        placer.place(0, BLOCK);
        let first = placer.place(BLOCK as u64 + 4_000, BLOCK);
        assert!(first.at > BLOCK as u64, "{first:?}");
        let next = first.at + BLOCK as u64;
        assert_eq!(placer.place(next, BLOCK), Placement { at: next, skip: 0 });
        // Late by 4000 frames: one drop, then the same.
        let mut placer = Placer::new();
        placer.place(10_000, 1_000);
        let first = placer.place(11_000 - 4_000, 1_000);
        assert!(first.skip > 0 && first.skip < 1_000, "{first:?}");
        let next = first.at + (1_000 - first.skip) as u64;
        assert_eq!(placer.place(next, 1_000), Placement { at: next, skip: 0 });
    }

    #[test]
    fn after_a_correction_the_tolerance_counts_from_zero() {
        // A silence of 1199 frames leaves no error behind (at most a
        // fraction of a frame): a next block at exactly the tolerance, as
        // the smoothing weighs it, still moves nothing.
        let mut placer = Placer::new();
        placer.place(0, BLOCK);
        let first = placer.place(BLOCK as u64 + 8 * 1_199, BLOCK);
        assert_eq!(first.at, BLOCK as u64 + 1_199);
        let next = first.at + BLOCK as u64;
        assert_eq!(
            placer.place(next + 8 * TOLERANCE_FRAMES, BLOCK),
            Placement { at: next, skip: 0 }
        );
    }

    #[test]
    fn reset_anchors_the_next_block_on_its_stamp() {
        let mut placer = Placer::new();
        placer.place(0, BLOCK);
        placer.reset();
        assert_eq!(placer.place(77, BLOCK), Placement { at: 77, skip: 0 });
    }

    #[test]
    fn an_empty_block_writes_nothing_and_keeps_the_position() {
        let mut placer = Placer::new();
        placer.place(0, BLOCK);
        assert_eq!(
            placer.place(BLOCK as u64, 0),
            Placement {
                at: BLOCK as u64,
                skip: 0
            }
        );
        assert_eq!(placer.place(BLOCK as u64, BLOCK).at, BLOCK as u64);
    }

    /// Frames lost before a block, now and then: a stream that paused or
    /// lost a run of packets. Always past the resync distance by more than
    /// the jitter and the tolerance, so the stream re-anchors at once.
    fn step() -> impl Strategy<Value = u64> {
        prop_oneof![
            12 => Just(0u64),
            1 => (RESYNC_FRAMES + 2 * 480 + TOLERANCE_FRAMES + 65)..=10 * RESYNC_FRAMES,
        ]
    }

    /// One stream: block lengths, the jitter of each stamp and the frames
    /// lost before each block, the device's drift (parts per million of the
    /// timeline) and the jitter bound.
    #[allow(clippy::type_complexity)]
    fn stream() -> impl Strategy<Value = (Vec<(usize, i64, u64)>, i64, i64)> {
        (0i64..=480, -1_000i64..=1_000).prop_flat_map(|(jitter, drift)| {
            (
                prop::collection::vec((1usize..=1_024, -jitter..=jitter, step()), 1..400),
                Just(drift),
                Just(jitter),
            )
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// Positions only go forward, a placement never drops more frames
        /// than its block has, and every frame written lands within the
        /// tolerance plus the jitter of where its stamp says it belongs,
        /// frames lost before a block included.
        #[test]
        fn frames_land_near_their_true_position((blocks, drift, jitter) in stream()) {
            let mut placer = Placer::new();
            // Frames since the start, at the device's own clock, and those
            // lost on the way.
            let mut produced: u64 = 0;
            let mut lost: u64 = 0;
            let mut next: Option<u64> = None;
            for (frames, noise, step) in blocks {
                lost += step;
                let truth = 100_000
                    + lost as i128
                    + produced as i128
                    + produced as i128 * drift as i128 / 1_000_000;
                let stamp = (truth + noise as i128) as u64;
                let placement = placer.place(stamp, frames);
                prop_assert!(placement.skip <= frames);
                if let Some(next) = next {
                    prop_assert!(placement.at >= next, "went back: {} < {}", placement.at, next);
                }
                if placement.skip < frames {
                    let error = placement.at as i128 - (truth + placement.skip as i128);
                    prop_assert!(
                        error.abs() <= TOL + jitter as i128 + 32,
                        "error {error} (jitter {jitter}, drift {drift})"
                    );
                }
                next = Some(placement.at + (frames - placement.skip) as u64);
                produced += frames as u64;
            }
        }

        /// Without jitter nor drift the stream is one block after another.
        #[test]
        fn exact_stamps_never_gap_nor_drop(lengths in prop::collection::vec(1usize..=2_048, 1..200)) {
            let mut placer = Placer::new();
            let mut stamp = 7_777u64;
            for frames in lengths {
                prop_assert_eq!(placer.place(stamp, frames), Placement { at: stamp, skip: 0 });
                stamp += frames as u64;
            }
        }
    }
}
