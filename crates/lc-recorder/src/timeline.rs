//! The last seconds of one lane, on the recorder's common timeline.
//!
//! A position is a frame index on the timeline every lane shares (48 kHz
//! frames since the recorder started). The ring holds the `capacity` frames
//! before its head, the end of the newest frame received; what came earlier
//! is gone, and every position it never received reads as silence. Several
//! streams may feed one lane (two processes of one application): their
//! samples add up, clipping at the 16-bit range.

/// Interleaved 16-bit frames of one lane.
#[derive(Debug, Clone)]
pub struct TimelineRing {
    channels: usize,
    capacity: u64,
    samples: Vec<i16>,
    /// One past the newest position held.
    head: u64,
}

impl TimelineRing {
    /// A silent ring of `capacity` frames of `channels` samples. Both are
    /// raised to at least 1.
    pub fn new(channels: usize, capacity: u64) -> TimelineRing {
        let channels = channels.max(1);
        let capacity = capacity.max(1);
        let len = usize::try_from(capacity)
            .unwrap_or(usize::MAX)
            .saturating_mul(channels);
        TimelineRing {
            channels,
            capacity,
            samples: vec![0; len],
            head: 0,
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// One past the newest position received.
    pub fn head(&self) -> u64 {
        self.head
    }

    /// First position still held.
    pub fn tail(&self) -> u64 {
        self.head.saturating_sub(self.capacity)
    }

    /// Bytes of samples the ring keeps.
    pub fn memory_bytes(&self) -> usize {
        self.samples
            .len()
            .saturating_mul(std::mem::size_of::<i16>())
    }

    /// Adds the interleaved frames of `samples` from position `at` on (a
    /// trailing partial frame is ignored). Positions before the tail are
    /// dropped; positions past the head first move it, silencing every
    /// position it skips.
    pub fn add(&mut self, at: u64, samples: &[i16]) {
        let frames = samples.len() / self.channels;
        // Positions stop at u64::MAX - 1: the head must stay representable.
        let frames = frames.min(usize::try_from(u64::MAX - at).unwrap_or(usize::MAX));
        let end = at.saturating_add(frames as u64);
        if end > self.head {
            // Only the skipped positions still held need silencing.
            let from = self.head.max(end.saturating_sub(self.capacity));
            for position in from..end {
                self.frame_mut(position).fill(0);
            }
            self.head = end;
        }
        let tail = self.tail();
        for (position, frame) in (at..end).zip(samples.chunks_exact(self.channels)) {
            if position < tail {
                continue;
            }
            for (stored, added) in self.frame_mut(position).iter_mut().zip(frame) {
                *stored = stored.saturating_add(*added);
            }
        }
    }

    /// The interleaved frames of positions `from..to`: silence where the
    /// ring holds nothing. What it holds is copied as at most two runs of
    /// the ring (before and after its wrap), never frame by frame: the
    /// recorder reads every lane under the lock the capture threads wait
    /// on.
    pub fn read(&self, from: u64, to: u64) -> Vec<i16> {
        let to = to.max(from);
        let held_from = from.max(self.tail()).min(to);
        let held_to = to.min(self.head).max(held_from);
        let mut out = Vec::with_capacity(self.samples_of(to - from));
        out.resize(self.samples_of(held_from - from), 0);
        let mut position = held_from;
        while position < held_to {
            // Up to the end of the held range or of the ring, whichever
            // comes first.
            let run = (held_to - position).min(self.capacity - position % self.capacity);
            let start = self.start(position);
            let end = start + self.samples_of(run);
            out.extend_from_slice(self.samples.get(start..end).unwrap_or_default());
            position += run;
        }
        out.resize(self.samples_of(to - from), 0);
        out
    }

    /// Samples in `frames` frames.
    fn samples_of(&self, frames: u64) -> usize {
        usize::try_from(frames)
            .unwrap_or(usize::MAX)
            .saturating_mul(self.channels)
    }

    /// Back to silence, head at 0.
    pub fn clear(&mut self) {
        self.samples.fill(0);
        self.head = 0;
    }

    /// Index of the first sample of `position` in `samples`.
    fn start(&self, position: u64) -> usize {
        // Below `capacity`, which indexes `samples`: the cast is lossless.
        (position % self.capacity) as usize * self.channels
    }

    fn frame_mut(&mut self, position: u64) -> &mut [i16] {
        let start = self.start(position);
        let channels = self.channels;
        self.samples
            .get_mut(start..start + channels)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::*;

    #[test]
    fn a_new_ring_is_silent_everywhere() {
        let ring = TimelineRing::new(2, 8);
        assert_eq!(ring.head(), 0);
        assert_eq!(ring.read(0, 4), vec![0; 8]);
        assert_eq!(ring.read(100, 103), vec![0; 6]);
        assert_eq!(ring.memory_bytes(), 8 * 2 * 2);
    }

    #[test]
    fn frames_read_back_where_they_were_written() {
        let mut ring = TimelineRing::new(2, 8);
        ring.add(3, &[1, -1, 2, -2]);
        assert_eq!(ring.head(), 5);
        assert_eq!(ring.read(2, 6), vec![0, 0, 1, -1, 2, -2, 0, 0]);
    }

    #[test]
    fn a_gap_reads_as_silence_even_over_old_wrapped_frames() {
        let mut ring = TimelineRing::new(1, 4);
        ring.add(0, &[1, 2, 3, 4]);
        // Positions 4 and 5 are skipped; their cells held positions 0 and 1.
        ring.add(6, &[7]);
        assert_eq!(ring.head(), 7);
        assert_eq!(ring.tail(), 3);
        assert_eq!(ring.read(3, 7), vec![4, 0, 0, 7]);
    }

    #[test]
    fn only_the_last_capacity_frames_are_kept() {
        let mut ring = TimelineRing::new(1, 4);
        ring.add(0, &[1, 2, 3, 4, 5, 6]);
        assert_eq!(ring.head(), 6);
        assert_eq!(ring.read(0, 6), vec![0, 0, 3, 4, 5, 6]);
        // Too late to be kept: older than the tail.
        ring.add(1, &[9]);
        assert_eq!(ring.read(0, 6), vec![0, 0, 3, 4, 5, 6]);
    }

    #[test]
    fn a_jump_of_more_than_the_capacity_clears_everything() {
        let mut ring = TimelineRing::new(1, 4);
        ring.add(0, &[1, 2, 3, 4]);
        ring.add(1_000, &[5]);
        assert_eq!(ring.read(996, 1_001), vec![0, 0, 0, 0, 5]);
    }

    #[test]
    fn two_streams_on_one_lane_add_up_and_clip() {
        let mut ring = TimelineRing::new(1, 8);
        ring.add(0, &[100, 30_000, -30_000]);
        ring.add(1, &[5_000, -5_000, 7]);
        assert_eq!(ring.read(0, 4), vec![100, i16::MAX, i16::MIN, 7]);
    }

    #[test]
    fn a_trailing_partial_frame_is_ignored() {
        let mut ring = TimelineRing::new(2, 8);
        ring.add(0, &[1, 2, 3]);
        assert_eq!(ring.head(), 1);
        assert_eq!(ring.read(0, 2), vec![1, 2, 0, 0]);
    }

    #[test]
    fn an_empty_or_reversed_read_is_empty() {
        let mut ring = TimelineRing::new(1, 8);
        ring.add(0, &[1, 2, 3]);
        assert!(ring.read(2, 2).is_empty());
        assert!(ring.read(3, 1).is_empty());
    }

    #[test]
    fn clear_forgets_the_head_and_the_samples() {
        let mut ring = TimelineRing::new(1, 4);
        ring.add(10, &[1, 2]);
        ring.clear();
        assert_eq!(ring.head(), 0);
        assert_eq!(ring.read(8, 12), vec![0; 4]);
        ring.add(2, &[3]);
        assert_eq!(ring.read(0, 4), vec![0, 0, 3, 0]);
    }

    #[test]
    fn positions_near_the_end_of_the_timeline_never_overflow() {
        let mut ring = TimelineRing::new(1, 4);
        ring.add(u64::MAX - 2, &[1, 2, 3, 4]);
        assert_eq!(ring.head(), u64::MAX);
        assert_eq!(ring.read(u64::MAX - 3, u64::MAX), vec![0, 1, 2]);
    }

    /// Reference model: every sample ever added, by position, with the
    /// same clipping, and the window the ring is supposed to keep.
    struct Model {
        channels: usize,
        capacity: u64,
        frames: BTreeMap<u64, Vec<i16>>,
        head: u64,
    }

    impl Model {
        fn add(&mut self, at: u64, samples: &[i16]) {
            let count = (samples.len() / self.channels) as u64;
            let end = at + count;
            self.head = self.head.max(end);
            let tail = self.head.saturating_sub(self.capacity);
            for (index, frame) in samples.chunks_exact(self.channels).enumerate() {
                let position = at + index as u64;
                if position < tail {
                    continue;
                }
                let cell = self
                    .frames
                    .entry(position)
                    .or_insert_with(|| vec![0; self.channels]);
                for (stored, added) in cell.iter_mut().zip(frame) {
                    *stored = stored.saturating_add(*added);
                }
            }
            self.frames.retain(|position, _| *position >= tail);
        }

        fn read(&self, from: u64, to: u64) -> Vec<i16> {
            (from..to)
                .flat_map(|position| {
                    self.frames
                        .get(&position)
                        .cloned()
                        .unwrap_or_else(|| vec![0; self.channels])
                })
                .collect()
        }
    }

    #[derive(Debug, Clone)]
    enum Op {
        Add { offset: i64, samples: Vec<i16> },
        Read { offset: i64, len: u64 },
    }

    fn op(channels: usize) -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => (-40i64..40, prop::collection::vec(any::<i16>(), 0..40)).prop_map(
                move |(offset, mut samples)| {
                    samples.truncate(samples.len() / channels * channels);
                    Op::Add { offset, samples }
                }
            ),
            1 => (-40i64..20, 0u64..40).prop_map(|(offset, len)| Op::Read { offset, len }),
        ]
    }

    fn scenario() -> impl Strategy<Value = (usize, u64, Vec<Op>)> {
        (1usize..=2, 1u64..32).prop_flat_map(|(channels, capacity)| {
            (
                Just(channels),
                Just(capacity),
                prop::collection::vec(op(channels), 1..60),
            )
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// Whatever the order, overlap and gaps of the writes, the ring
        /// reads like the model: what it holds, nothing older than
        /// `capacity` frames before the head, silence elsewhere.
        #[test]
        fn the_ring_matches_the_reference_model((channels, capacity, ops) in scenario()) {
            let mut ring = TimelineRing::new(channels, capacity);
            let mut model = Model { channels, capacity, frames: BTreeMap::new(), head: 0 };
            for op in ops {
                match op {
                    Op::Add { offset, samples } => {
                        let at = model.head.saturating_add_signed(offset);
                        ring.add(at, &samples);
                        model.add(at, &samples);
                        prop_assert_eq!(ring.head(), model.head);
                    }
                    Op::Read { offset, len } => {
                        let from = model.head.saturating_add_signed(offset);
                        prop_assert_eq!(ring.read(from, from + len), model.read(from, from + len));
                    }
                }
            }
            let from = model.head.saturating_sub(capacity + 4);
            prop_assert_eq!(ring.read(from, model.head + 4), model.read(from, model.head + 4));
        }

        /// A read always has one frame per position asked for.
        #[test]
        fn a_read_has_one_frame_per_position(
            (channels, capacity, ops) in scenario(),
            from in 0u64..200,
            len in 0u64..100,
        ) {
            let mut ring = TimelineRing::new(channels, capacity);
            for op in ops {
                if let Op::Add { offset, samples } = op {
                    ring.add(ring.head().saturating_add_signed(offset), &samples);
                }
            }
            prop_assert_eq!(ring.read(from, from + len).len(), len as usize * channels);
        }
    }
}
