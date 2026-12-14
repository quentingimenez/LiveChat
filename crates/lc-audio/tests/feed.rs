//! The feed a streamed sound is played through, between the decoding
//! thread (the writer) and the mixing thread (the reader).
//!
//! Protects: on two threads, through a ring far smaller than the sound and
//! batches larger than the ring, every frame comes out once, in order and
//! untouched, and the sound ends after its last frame and not before; a
//! reader dropped on its thread is seen by a writer waiting for room, which
//! never gets more than a ring ahead of what was read. The bounded-queue
//! model of the feed (any sequence of pushes, reads and ends) is in
//! `properties.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::thread;
use std::time::{Duration, Instant};

use lc_audio::feed::{feed, Next};

/// Left sample of frame `k`, exact in `f32` and within `[0, 1)` below
/// 2^24 frames; the right one is its negative.
fn sample(k: usize) -> f32 {
    k as f32 / 16_777_216.0
}

/// When a side that waits for the other gives up: the test fails instead
/// of hanging.
fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

#[test]
fn every_frame_crosses_the_threads_once_and_in_order() {
    const TOTAL: usize = 300_000;
    // Small, and not a power of two: the index wraps often and unevenly.
    const CAPACITY: usize = 61;
    let (mut writer, mut reader) = feed(CAPACITY);
    let producer = thread::spawn(move || {
        let until = deadline();
        let mut next = 0usize;
        let mut batch = 0usize;
        let mut frames = Vec::new();
        while next < TOTAL {
            // Batches of 1 to 97 frames, some larger than the ring.
            batch = batch % 97 + 1;
            frames.clear();
            for k in next..(next + batch).min(TOTAL) {
                frames.push(sample(k));
                frames.push(-sample(k));
            }
            let mut rest = &frames[..];
            while !rest.is_empty() {
                assert!(
                    Instant::now() < until,
                    "the writer waited for room forever at frame {next}"
                );
                assert!(!writer.is_abandoned(), "the reader is still there");
                let written = writer.push(rest);
                assert!(written <= CAPACITY);
                rest = &rest[written * 2..];
                next += written;
                if written == 0 {
                    thread::yield_now();
                }
            }
        }
        writer.finish();
    });

    let until = deadline();
    let mut expected = 0usize;
    loop {
        match reader.pull() {
            Next::Frame([left, right]) => {
                assert!(expected < TOTAL, "a frame after the last one");
                assert_eq!(
                    (left, right),
                    (sample(expected), -sample(expected)),
                    "frame {expected}"
                );
                expected += 1;
            }
            Next::Wait => {
                assert!(
                    Instant::now() < until,
                    "the reader waited forever after {expected} frames"
                );
                thread::yield_now();
            }
            Next::End => break,
        }
    }
    producer.join().unwrap();
    assert_eq!(expected, TOTAL, "frames read before the end");
    assert!(reader.is_over());
    assert_eq!(reader.pull(), Next::End, "the end stays the end");
}

#[test]
fn a_reader_dropped_on_its_thread_stops_a_writer_waiting_for_room() {
    const CAPACITY: usize = 32;
    const READ: usize = 1_000;
    let (mut writer, mut reader) = feed(CAPACITY);
    let producer = thread::spawn(move || {
        let until = deadline();
        let mut written = 0usize;
        while !writer.is_abandoned() {
            assert!(
                Instant::now() < until,
                "the writer never saw the reader go ({written} frames written)"
            );
            let pushed = writer.push(&[0.5; 2 * 8]);
            written += pushed;
            if pushed == 0 {
                thread::yield_now();
            }
        }
        written
    });
    let until = deadline();
    let mut read = 0;
    while read < READ {
        match reader.pull() {
            Next::Frame(frame) => {
                assert_eq!(frame, [0.5, 0.5]);
                read += 1;
            }
            Next::Wait => {
                assert!(
                    Instant::now() < until,
                    "the writer stalled at {read} frames"
                );
                thread::yield_now();
            }
            Next::End => panic!("the sound ended while its writer still wrote"),
        }
    }
    drop(reader);
    let written = producer.join().unwrap();
    // It never wrote more than a ring ahead of what was read.
    assert!(
        (READ..=READ + CAPACITY).contains(&written),
        "{written} frames written for {READ} read"
    );
}
