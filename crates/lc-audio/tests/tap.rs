//! The recorder's tap on the mix.
//!
//! Protects: blocks come out whole, in order, with the QPC stamp of their
//! first frame (also across writes that split a block); a partial block
//! waits; a reader a whole ring behind loses the oldest blocks and counts
//! them exactly; with a writer and a reader on two threads, every block
//! read is whole (never torn) and in order, and read plus lost is what was
//! written; a flushed block ends in silence and the next frames start a
//! block with their own stamp.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_audio::tap::{mix_tap, BLOCK_FRAMES};

const QPC: u64 = 10_000_000;

/// Frame `k` of a recognisable signal: left `k`, right `-k` (scaled).
fn frames(from: usize, count: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(count * 2);
    for k in from..from + count {
        let x = (k % 100_000) as f32 / 100_000.0;
        out.push(x);
        out.push(-x);
    }
    out
}

#[test]
fn blocks_come_out_whole_in_order_and_stamped() {
    let (mut writer, mut tap) = mix_tap(8, QPC);
    assert_eq!(tap.qpc_frequency(), QPC);
    assert_eq!(tap.read(), None);
    // 1.5 blocks, then 1.5 blocks: the middle block spans both writes.
    let half = BLOCK_FRAMES / 2;
    writer.write(1_000, &frames(0, BLOCK_FRAMES + half));
    let first = tap.read().unwrap();
    assert_eq!(first.qpc, 1_000);
    assert_eq!(first.samples, frames(0, BLOCK_FRAMES));
    assert_eq!(tap.read(), None, "half a block waits");
    let second_qpc = 1_000 + (BLOCK_FRAMES + half) as u64 * QPC / 48_000;
    writer.write(
        second_qpc,
        &frames(BLOCK_FRAMES + half, BLOCK_FRAMES + half),
    );
    let second = tap.read().unwrap();
    assert_eq!(second.qpc, 1_000 + BLOCK_FRAMES as u64 * QPC / 48_000);
    assert_eq!(second.samples, frames(BLOCK_FRAMES, BLOCK_FRAMES));
    let third = tap.read().unwrap();
    assert_eq!(third.samples, frames(2 * BLOCK_FRAMES, BLOCK_FRAMES));
    assert_eq!(tap.read(), None);
    assert_eq!(tap.lost(), 0);
}

#[test]
fn a_reader_a_ring_behind_loses_the_oldest_blocks() {
    let (mut writer, mut tap) = mix_tap(4, QPC);
    for block in 0..10 {
        writer.write(block as u64, &frames(block * BLOCK_FRAMES, BLOCK_FRAMES));
    }
    let mut read = Vec::new();
    while let Some(block) = tap.read() {
        read.push(block.qpc);
    }
    assert_eq!(read, [6, 7, 8, 9]);
    assert_eq!(tap.lost(), 6);
    writer.write(10, &frames(10 * BLOCK_FRAMES, BLOCK_FRAMES));
    assert_eq!(tap.read().unwrap().qpc, 10);
    assert_eq!(tap.lost(), 6);
    // Behind again after reading: only the blocks it missed since count.
    for block in 11..21 {
        writer.write(block as u64, &frames(block * BLOCK_FRAMES, BLOCK_FRAMES));
    }
    let mut read = Vec::new();
    while let Some(block) = tap.read() {
        read.push(block.qpc);
    }
    assert_eq!(read, [17, 18, 19, 20]);
    assert_eq!(tap.lost(), 6 + 6);
}

#[test]
fn a_concurrent_reader_never_sees_a_torn_block() {
    let (mut writer, mut tap) = mix_tap(4, QPC);
    let total = 4_000usize;
    let producer = std::thread::spawn(move || {
        for block in 0..total {
            // Every sample of block `n` carries `n`: a torn block mixes two.
            let samples = vec![block as f32; BLOCK_FRAMES * 2];
            writer.write(block as u64, &samples);
            if block.is_multiple_of(7) {
                std::thread::yield_now();
            }
        }
    });
    let mut read = 0u64;
    let mut last: Option<u64> = None;
    loop {
        if let Some(block) = tap.read() {
            let n = block.qpc;
            assert!(
                block.samples.iter().all(|&x| x == n as f32),
                "torn block {n}"
            );
            if let Some(last) = last {
                assert!(n > last, "{n} after {last}");
            }
            last = Some(n);
            read += 1;
        } else if producer.is_finished() {
            while let Some(block) = tap.read() {
                assert!(block.samples.iter().all(|&x| x == block.qpc as f32));
                read += 1;
            }
            break;
        }
    }
    producer.join().unwrap();
    assert_eq!(read + tap.lost(), total as u64);
}

#[test]
fn a_flushed_block_ends_in_silence_and_the_next_starts_afresh() {
    let (mut writer, mut tap) = mix_tap(8, QPC);
    writer.flush();
    assert_eq!(tap.read(), None, "nothing to flush");
    writer.write(5_000, &frames(0, 100));
    assert_eq!(tap.read(), None);
    writer.flush();
    let ended = tap.read().unwrap();
    assert_eq!(ended.qpc, 5_000);
    assert_eq!(&ended.samples[..200], &frames(0, 100)[..]);
    assert!(ended.samples[200..].iter().all(|&x| x == 0.0));
    assert_eq!(ended.samples.len(), BLOCK_FRAMES * 2);
    // Frames from much later: a block of their own, stamped by them.
    writer.write(900_000, &frames(100, BLOCK_FRAMES));
    let next = tap.read().unwrap();
    assert_eq!(next.qpc, 900_000);
    assert_eq!(next.samples, frames(100, BLOCK_FRAMES));
    assert_eq!(tap.read(), None);
}
