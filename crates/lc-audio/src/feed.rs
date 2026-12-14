//! A sound fed while it plays: the decoding thread writes 48 kHz stereo
//! frames as the file arrives, the mixing thread reads them.
//!
//! One writer, one reader, through a ring of a fixed number of frames made
//! of atomics (no lock, no allocation after [`feed`], nothing the mixing
//! thread can wait on). The ring is all the memory a sound takes, however
//! long its file: the writer waits for room ([`FeedWriter::free_frames`])
//! instead of growing it.
//!
//! - The writer says when the sound is whole ([`FeedWriter::finish`]); a
//!   writer dropped without it (a broken stream) ends the sound too, after
//!   what it wrote.
//! - A reader dropped (the sound stopped, cut or forgotten) is seen by the
//!   writer ([`FeedWriter::is_abandoned`]), which stops downloading.
//! - A ring that runs dry before the end ([`Next::Wait`]) is a late network,
//!   not the end: the sound goes on when frames come back.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::decode::sanitize;
use crate::CHANNELS;

/// What the reader gets next.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Next {
    /// One stereo frame.
    Frame([f32; CHANNELS]),
    /// Nothing yet: the writer is behind.
    Wait,
    /// The sound is over: the writer finished (or went) and every frame
    /// it wrote was read.
    End,
}

struct Shared {
    /// Interleaved stereo samples (`f32` bits), `capacity` frames.
    samples: Box<[AtomicU32]>,
    capacity: usize,
    /// Frames written so far (only the writer moves it).
    written: AtomicUsize,
    /// Frames read so far (only the reader moves it).
    read: AtomicUsize,
    /// The writer finished, or was dropped.
    ended: AtomicBool,
    /// The reader was dropped.
    abandoned: AtomicBool,
}

/// The decoding thread's end.
pub struct FeedWriter {
    shared: Arc<Shared>,
}

/// The mixing thread's end.
pub struct FeedReader {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for FeedReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeedReader")
            .field("capacity", &self.shared.capacity)
            .field("available", &self.available_frames())
            .finish()
    }
}

/// A feed of `capacity_frames` frames (at least one).
pub fn feed(capacity_frames: usize) -> (FeedWriter, FeedReader) {
    let capacity = capacity_frames.max(1);
    let shared = Arc::new(Shared {
        samples: (0..capacity * CHANNELS)
            .map(|_| AtomicU32::new(0))
            .collect(),
        capacity,
        written: AtomicUsize::new(0),
        read: AtomicUsize::new(0),
        ended: AtomicBool::new(false),
        abandoned: AtomicBool::new(false),
    });
    (
        FeedWriter {
            shared: Arc::clone(&shared),
        },
        FeedReader { shared },
    )
}

impl FeedWriter {
    /// Frames the ring can take now.
    pub fn free_frames(&self) -> usize {
        let shared = &self.shared;
        let read = shared.read.load(Ordering::Acquire);
        let written = shared.written.load(Ordering::Relaxed);
        shared.capacity - written.wrapping_sub(read)
    }

    /// Frames written and not read yet.
    pub fn buffered_frames(&self) -> usize {
        self.shared.capacity - self.free_frames()
    }

    /// Writes the whole frames of `stereo` (interleaved) that fit; returns
    /// the frames written. Samples are made finite and bounded.
    pub fn push(&mut self, stereo: &[f32]) -> usize {
        let shared = &self.shared;
        let frames = (stereo.len() / CHANNELS).min(self.free_frames());
        let written = shared.written.load(Ordering::Relaxed);
        for (offset, frame) in stereo
            .as_chunks::<CHANNELS>()
            .0
            .iter()
            .take(frames)
            .enumerate()
        {
            let slot = (written.wrapping_add(offset) % shared.capacity) * CHANNELS;
            for (channel, sample) in frame.iter().enumerate() {
                shared.samples[slot + channel]
                    .store(sanitize(*sample).to_bits(), Ordering::Relaxed);
            }
        }
        shared
            .written
            .store(written.wrapping_add(frames), Ordering::Release);
        frames
    }

    /// The sound is whole: once read, it ends.
    pub fn finish(&self) {
        self.shared.ended.store(true, Ordering::Release);
    }

    /// The reader went: nobody will play what comes next.
    pub fn is_abandoned(&self) -> bool {
        self.shared.abandoned.load(Ordering::Acquire)
    }
}

impl Drop for FeedWriter {
    fn drop(&mut self) {
        self.finish();
    }
}

impl FeedReader {
    /// Frames written and not read yet.
    pub fn available_frames(&self) -> usize {
        let shared = &self.shared;
        let written = shared.written.load(Ordering::Acquire);
        written.wrapping_sub(shared.read.load(Ordering::Relaxed))
    }

    /// The next frame, or why there is none.
    pub fn pull(&mut self) -> Next {
        let shared = &self.shared;
        // `ended` first: a frame written before the end is still read.
        let ended = shared.ended.load(Ordering::Acquire);
        let read = shared.read.load(Ordering::Relaxed);
        let written = shared.written.load(Ordering::Acquire);
        if written == read {
            return if ended { Next::End } else { Next::Wait };
        }
        let slot = (read % shared.capacity) * CHANNELS;
        let frame = [
            f32::from_bits(shared.samples[slot].load(Ordering::Relaxed)),
            f32::from_bits(shared.samples[slot + 1].load(Ordering::Relaxed)),
        ];
        shared.read.store(read.wrapping_add(1), Ordering::Release);
        Next::Frame(frame)
    }

    /// The writer finished and every frame was read.
    pub fn is_over(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire) && self.available_frames() == 0
    }
}

impl Drop for FeedReader {
    fn drop(&mut self) {
        self.shared.abandoned.store(true, Ordering::Release);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn drain(reader: &mut FeedReader) -> Vec<f32> {
        let mut out = Vec::new();
        while let Next::Frame(frame) = reader.pull() {
            out.extend_from_slice(&frame);
        }
        out
    }

    #[test]
    fn frames_come_out_in_order_across_the_wrap() {
        let (mut writer, mut reader) = feed(3);
        assert_eq!(writer.push(&[0.1, 0.2, 0.3, 0.4]), 2);
        assert_eq!(drain(&mut reader), vec![0.1, 0.2, 0.3, 0.4]);
        // The next frames wrap around the end of the ring.
        assert_eq!(writer.push(&[0.5, 0.6, 0.7, 0.8, 0.9, 1.0]), 3);
        assert_eq!(drain(&mut reader), vec![0.5, 0.6, 0.7, 0.8, 0.9, 1.0]);
    }

    #[test]
    fn the_writer_never_overwrites_what_was_not_read() {
        let (mut writer, mut reader) = feed(2);
        assert_eq!(writer.push(&[0.1; 8]), 2);
        assert_eq!(writer.free_frames(), 0);
        assert_eq!(writer.push(&[0.9; 2]), 0);
        assert_eq!(reader.pull(), Next::Frame([0.1, 0.1]));
        assert_eq!(writer.free_frames(), 1);
        assert_eq!(writer.push(&[0.9; 4]), 1);
        assert_eq!(drain(&mut reader), vec![0.1, 0.1, 0.9, 0.9]);
    }

    #[test]
    fn a_dry_ring_waits_until_the_writer_finishes() {
        let (mut writer, mut reader) = feed(4);
        assert_eq!(reader.pull(), Next::Wait);
        writer.push(&[0.5, -0.5]);
        writer.finish();
        // What was written before the end is still played.
        assert_eq!(reader.pull(), Next::Frame([0.5, -0.5]));
        assert_eq!(reader.pull(), Next::End);
        assert!(reader.is_over());
    }

    #[test]
    fn a_writer_dropped_ends_the_sound_after_its_frames() {
        let (mut writer, mut reader) = feed(4);
        writer.push(&[0.25, 0.25]);
        drop(writer);
        assert_eq!(reader.pull(), Next::Frame([0.25, 0.25]));
        assert_eq!(reader.pull(), Next::End);
    }

    #[test]
    fn the_writer_sees_the_reader_go() {
        let (writer, reader) = feed(4);
        assert!(!writer.is_abandoned());
        drop(reader);
        assert!(writer.is_abandoned());
    }

    #[test]
    fn samples_are_made_finite_and_bounded() {
        let (mut writer, mut reader) = feed(4);
        writer.push(&[f32::NAN, 3.0, -7.0, f32::INFINITY]);
        assert_eq!(reader.pull(), Next::Frame([0.0, 1.0]));
        assert_eq!(reader.pull(), Next::Frame([-1.0, 0.0]));
    }

    #[test]
    fn an_odd_trailing_sample_is_not_written() {
        let (mut writer, reader) = feed(4);
        assert_eq!(writer.push(&[0.1, 0.2, 0.3]), 1);
        assert_eq!(reader.available_frames(), 1);
    }

    #[test]
    fn a_zero_capacity_still_holds_one_frame() {
        let (mut writer, mut reader) = feed(0);
        assert_eq!(writer.push(&[0.1, 0.2, 0.3, 0.4]), 1);
        assert_eq!(reader.pull(), Next::Frame([0.1, 0.2]));
    }
}
