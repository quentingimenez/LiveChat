//! Loom models of the races between the APO instances and the overlay.
//!
//! Run with `RUSTFLAGS="--cfg loom" cargo test -p lc-mic-ring --test loom
//! --release` (the `loom` CI job and `cargo xtask verify` stage).
//!
//! - Two APO instances claiming the last slot (free or stale): exactly one
//!   wins, and no slot is ever held twice.
//! - The producer publishing while a reader mixes: the reader gets either
//!   nothing or the whole published block, in order, and never counts an
//!   underrun for samples it could not see yet.
//! - Two readers running at once: only one writes the clean-microphone tap.
#![cfg(loom)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use loom::sync::Arc;
use loom::thread;

use lc_mic_ring::{
    process_block, produce, read_tap, snapshot, Block, OwnedRing, Reader, MAX_READERS,
};

const RATE: u32 = 48_000;

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(2);
    builder.check(f);
}

fn ring() -> Arc<OwnedRing> {
    let owned = Arc::new(OwnedRing::with_sizes(4, 4));
    owned.view().reset();
    owned
}

#[test]
fn two_instances_never_share_the_last_free_slot() {
    model(|| {
        let owned = ring();
        let view = owned.view();
        let held: Vec<Reader> = (1..MAX_READERS)
            .map(|_| Reader::claim(&view, 1, RATE, 1).unwrap())
            .collect();
        let racers: Vec<_> = (0..2)
            .map(|_| {
                let owned = owned.clone();
                thread::spawn(move || Reader::claim(&owned.view(), 1, RATE, 1))
            })
            .collect();
        let won: Vec<Reader> = racers
            .into_iter()
            .filter_map(|racer| racer.join().unwrap())
            .collect();
        assert_eq!(
            won.len(),
            1,
            "the last slot went to {} instances",
            won.len()
        );
        let mut slots: Vec<usize> = held.iter().chain(&won).map(Reader::slot).collect();
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(slots.len(), MAX_READERS);
        assert!(held.iter().chain(&won).all(|reader| reader.owns(&view)));
    });
}

#[test]
fn two_instances_never_share_a_stale_slot() {
    model(|| {
        let owned = ring();
        let view = owned.view();
        // Every slot is claimed at 1 ms, then all but slot 0 beat at
        // 4000 ms: at 4500 ms only slot 0 is stale.
        let stale = Reader::claim(&view, 1, RATE, 1).unwrap();
        let mut live: Vec<Reader> = (1..MAX_READERS)
            .map(|_| Reader::claim(&view, 1, RATE, 1).unwrap())
            .collect();
        for reader in &mut live {
            process_block(&view, reader, 4000, &mut []);
        }
        let racers: Vec<_> = (0..2)
            .map(|_| {
                let owned = owned.clone();
                thread::spawn(move || Reader::claim(&owned.view(), 4500, RATE, 1))
            })
            .collect();
        let won: Vec<Reader> = racers
            .into_iter()
            .filter_map(|racer| racer.join().unwrap())
            .collect();
        assert_eq!(
            won.len(),
            1,
            "the stale slot went to {} instances",
            won.len()
        );
        assert_eq!(won[0].slot(), stale.slot());
        assert!(!stale.owns(&view));
        assert!(won[0].owns(&view));
        assert!(live.iter().all(|reader| reader.owns(&view)));
    });
}

#[test]
fn a_reader_sees_a_published_block_whole_or_not_at_all() {
    model(|| {
        let owned = ring();
        let mut reader = Reader::claim(&owned.view(), 1, RATE, 1).unwrap();
        let producer = {
            let owned = owned.clone();
            thread::spawn(move || {
                let mut next = 0.0f32;
                produce(&owned.view(), 2, 2, true, || {
                    next += 1.0;
                    next
                })
            })
        };
        let view = owned.view();
        let mut buf = [0.0f32; 2];
        let block = process_block(&view, &mut reader, 2, &mut buf);
        let produced = producer.join().unwrap();
        assert_eq!(produced.written, 2);
        match block {
            Block::Mixed { injected: 2 } => assert_eq!(buf, [1.0, 2.0]),
            Block::Mixed { injected: 0 } | Block::Pass | Block::Mismatch => {
                assert_eq!(buf, [0.0, 0.0]);
            }
            other => panic!("unexpected {other:?}"),
        }
        // "Playing" is published after the samples: a reader that saw it
        // also saw them.
        let stats = snapshot(&view, 2).readers[reader.slot()];
        assert_eq!(stats.underrun_frames, 0);
    });
}

#[test]
fn only_one_reader_writes_the_tap() {
    model(|| {
        let owned = ring();
        let view = owned.view();
        let readers: Vec<Reader> = (0..2)
            .map(|_| Reader::claim(&view, 1, RATE, 1).unwrap())
            .collect();
        let handles: Vec<_> = readers
            .into_iter()
            .zip([0.25f32, 0.5])
            .map(|(mut reader, level)| {
                let owned = owned.clone();
                thread::spawn(move || {
                    let mut buf = [level; 2];
                    process_block(&owned.view(), &mut reader, 2, &mut buf);
                    reader
                })
            })
            .collect();
        let readers: Vec<Reader> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let mut tap = Vec::new();
        let read = read_tap(&view, 0, &mut tap);
        assert_eq!(read.next, 2, "the tap advanced by {}", read.next);
        assert!(
            tap == [0.25, 0.25] || tap == [0.5, 0.5],
            "two writers interleaved: {tap:?}"
        );
        let owner = snapshot(&view, 2).tap_owner.unwrap();
        assert!(readers.iter().any(|reader| reader.slot() == owner));
    });
}
