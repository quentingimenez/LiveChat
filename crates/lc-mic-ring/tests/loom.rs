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
//! - Two readers running at once: only one writes the clean-microphone tap;
//!   two readers of the microphone the overlay chose, taking it from a live
//!   reader of another one: only one of them writes it.
//! - A new reader claiming a slot while the producer beats or writes for
//!   the former one: it is listed only with its own rate and fresh start,
//!   and never hears nor gets "playing" from what was made for the former.
//! - A new reader claiming a slot while the former one, stalled past its
//!   timeout, ends a block: the former's read position never sets the new
//!   reader back over the former's samples, nor its heartbeat the new
//!   reader's slot back to stale (a third instance would take it).
//! - A claimer stalled past the timeout after reading the clock, racing a
//!   fresh claim: its old time never makes the fresh slot look stale.
//! - A claimer stalled anywhere in its claim, for any time, racing a fresh
//!   claim of another format (the review's model): the fresh claim keeps
//!   its slot and its own rate and channels, and every claim ends.
//! - A claim left in progress by an APO that died, freed by two APOs while
//!   a third claims: it is freed once, and neither frees the live claim in
//!   progress nor the slot claimed since.
//! - The APO initialising a fresh section while the overlay checks it: an
//!   overlay that sees the magic sees the version and the fingerprint too.
#![cfg(loom)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use loom::sync::atomic::{AtomicU64, Ordering};
use loom::sync::Arc;
use loom::thread;

use lc_mic_ring::{
    beat, endpoint_key, free_dead_claims, process_block, produce, read_tap, set_tap_endpoint,
    snapshot, Block, LayoutError, OwnedRing, Reader, View, MAX_READERS, READER_TIMEOUT_MS,
};

const RATE: u32 = 48_000;
/// The claiming process (a live one: nothing here frees its claims).
const PID: u32 = 4_242;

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

/// A claim as made: its reader, if it got a slot, its rate and channels.
type Made = (Option<Reader>, u32, u32);

/// Each claim that still holds its slot finds its own format there: the
/// rate the producer lists it with (if live at `now`) and the rate and
/// channels the slot reports. Every claimer is done: no slot is left
/// claiming.
fn assert_own_formats(view: &View<'_>, now: u64, made: &[Made]) {
    let listed = beat(view, now);
    let stats = snapshot(view, now);
    assert!(
        stats.readers.iter().all(|slot| !slot.claiming),
        "a claim was left in progress"
    );
    for (reader, rate, channels) in made {
        let Some(reader) = reader.as_ref().filter(|reader| reader.owns(view)) else {
            continue;
        };
        let slot = reader.slot();
        if let Some(live) = listed[slot] {
            assert_eq!(
                live.rate, *rate,
                "a {rate} Hz claim's slot is listed at another rate"
            );
        }
        assert_eq!(
            stats.readers[slot].rate, *rate,
            "a {rate} Hz claim's slot has another rate"
        );
        assert_eq!(
            stats.readers[slot].channels, *channels,
            "a {channels}-channel claim's slot has other channels"
        );
    }
}

#[test]
fn two_instances_never_share_the_last_free_slot() {
    model(|| {
        let owned = ring();
        let view = owned.view();
        let held: Vec<Reader> = (1..MAX_READERS)
            .map(|_| Reader::claim(&view, 1, PID, RATE, 1).unwrap())
            .collect();
        let racers: Vec<_> = (0..2)
            .map(|_| {
                let owned = owned.clone();
                thread::spawn(move || Reader::claim(&owned.view(), 1, PID, RATE, 1))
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
        let stale = Reader::claim(&view, 1, PID, RATE, 1).unwrap();
        let mut live: Vec<Reader> = (1..MAX_READERS)
            .map(|_| Reader::claim(&view, 1, PID, RATE, 1).unwrap())
            .collect();
        for reader in &mut live {
            process_block(&view, reader, 4000, &mut []);
        }
        let racers: Vec<_> = (0..2)
            .map(|_| {
                let owned = owned.clone();
                thread::spawn(move || Reader::claim(&owned.view(), 4500, PID, RATE, 1))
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
fn a_beat_lists_a_new_reader_only_with_its_own_rate_and_a_fresh_start() {
    model(|| {
        let owned = ring();
        let view = owned.view();
        let former = Reader::claim(&view, 1, PID, RATE, 1).unwrap();
        let index = former.slot();
        let slot = beat(&view, 1)[index].unwrap();
        assert_eq!(produce(&view, slot, 2, true, || 0.5), 2);
        former.release(&view);
        let claimer = {
            let owned = owned.clone();
            thread::spawn(move || Reader::claim(&owned.view(), 1, PID, 16_000, 1).unwrap())
        };
        // The former reader is gone: whatever the beat lists in its slot is
        // the new one, already as it claimed it.
        let producer = {
            let owned = owned.clone();
            thread::spawn(move || {
                let view = owned.view();
                let listed = beat(&view, 1)[index];
                (listed, snapshot(&view, 1).readers[index].playing)
            })
        };
        let (listed, playing) = producer.join().unwrap();
        let reader = claimer.join().unwrap();
        assert_eq!(reader.slot(), index);
        if let Some(listed) = listed {
            assert_eq!(listed.rate, 16_000, "listed with its former reader's rate");
            assert!(!playing, "listed before its fresh start");
        }
    });
}

#[test]
fn a_new_reader_gets_nothing_a_late_producer_made_for_the_former_one() {
    model(|| {
        let owned = ring();
        let view = owned.view();
        let former = Reader::claim(&view, 1, PID, RATE, 1).unwrap();
        let index = former.slot();
        let slot = beat(&view, 1)[index].unwrap();
        // The producer tops the former reader's ring up while it leaves and
        // a new reader takes its slot.
        let producer = {
            let owned = owned.clone();
            thread::spawn(move || produce(&owned.view(), slot, 2, true, || -0.5))
        };
        let claimer = {
            let owned = owned.clone();
            thread::spawn(move || {
                let view = owned.view();
                former.release(&view);
                Reader::claim(&view, 1, PID, 16_000, 1).unwrap()
            })
        };
        producer.join().unwrap();
        let mut reader = claimer.join().unwrap();
        assert_eq!(reader.slot(), index);
        assert!(
            !snapshot(&view, 1).readers[index].playing,
            "playing for the new reader"
        );
        // The producer then tops the new reader up: it hears that whole, and
        // nothing made for the former one (negative samples).
        let mine = beat(&view, 1)[index].unwrap();
        assert_eq!(mine.rate, 16_000);
        assert_eq!(produce(&view, mine, 2, true, || 0.25), 2);
        let mut buf = [0.0f32; 2];
        let block = process_block(&view, &mut reader, 1, &mut buf);
        assert_eq!(
            block,
            Block::Mixed { injected: 2 },
            "the new reader's own samples"
        );
        assert!(
            buf.iter().all(|&s| s >= 0.0),
            "the former reader's samples: {buf:?}"
        );
    });
}

#[test]
fn a_former_reader_ending_a_block_late_never_sets_the_new_one_back() {
    model(|| {
        let owned = ring();
        let view = owned.view();
        let mut former = Reader::claim(&view, 1, PID, RATE, 1).unwrap();
        let index = former.slot();
        // The former reader heard everything made for it...
        let slot = beat(&view, 1)[index].unwrap();
        assert_eq!(produce(&view, slot, 2, true, || -0.5), 2);
        let mut buf = [0.0f32; 2];
        assert_eq!(
            process_block(&view, &mut former, 1, &mut buf),
            Block::Mixed { injected: 2 }
        );
        // ...then stalls past its timeout in its next block, while another
        // reader takes its slot.
        let now = 2 + READER_TIMEOUT_MS;
        let late = {
            let owned = owned.clone();
            thread::spawn(move || {
                let mut buf = [0.0f32; 1];
                process_block(&owned.view(), &mut former, 1, &mut buf);
            })
        };
        let claimer = {
            let owned = owned.clone();
            thread::spawn(move || Reader::claim(&owned.view(), now, PID, 16_000, 1).unwrap())
        };
        late.join().unwrap();
        let mut reader = claimer.join().unwrap();
        assert_eq!(reader.slot(), index);
        // The late block never dates the new reader's slot back: the slot
        // stays live, and a third instance takes another one.
        assert!(
            beat(&view, now)[index].is_some(),
            "the new reader's slot looks stale"
        );
        let third = Reader::claim(&view, now, PID, RATE, 1).unwrap();
        assert_ne!(
            third.slot(),
            index,
            "a third instance took the new reader's slot"
        );
        // Nothing was made for the new reader yet: it hears nothing.
        let mut buf = [0.0f32; 2];
        assert_eq!(
            process_block(&view, &mut reader, now, &mut buf),
            Block::Mixed { injected: 0 },
            "the former reader's ring: {buf:?}"
        );
        // Then it hears what the producer makes for it, whole.
        let mine = beat(&view, now)[index].unwrap();
        assert_eq!(produce(&view, mine, 2, true, || 0.25), 2);
        let mut buf = [0.0f32; 2];
        assert_eq!(
            process_block(&view, &mut reader, now, &mut buf),
            Block::Mixed { injected: 2 }
        );
        assert!(buf.iter().all(|&s| s > 0.0), "{buf:?}");
    });
}

#[test]
fn a_claimer_stalled_past_the_timeout_never_dates_a_fresh_claim_back() {
    model(|| {
        let owned = ring();
        let view = owned.view();
        let now = 2 + READER_TIMEOUT_MS;
        // Every slot but the last two is held, live at `now`.
        let _held: Vec<Reader> = (2..MAX_READERS)
            .map(|_| Reader::claim(&view, now, PID, RATE, 1).unwrap())
            .collect();
        // One claimer read the clock at 1 and stalled; the other claims at
        // `now`, in another format.
        let stalled = {
            let owned = owned.clone();
            thread::spawn(move || Reader::claim(&owned.view(), 1, PID, RATE, 2))
        };
        let fresh = {
            let owned = owned.clone();
            thread::spawn(move || Reader::claim(&owned.view(), now, PID, 16_000, 1))
        };
        let made = [
            (stalled.join().unwrap(), RATE, 2),
            (fresh.join().unwrap(), 16_000, 1),
        ];
        let fresh_reader = made[1].0.as_ref().expect("the fresh claim found no slot");
        assert!(
            fresh_reader.owns(&view),
            "the stalled claimer took the fresh claim over"
        );
        assert_own_formats(&view, now, &made);
        let fresh = fresh_reader.slot();
        assert!(
            beat(&view, now)[fresh].is_some(),
            "the fresh claim looks stale"
        );
        // The stalled claimer's slot may be live too (the fresh one beat it
        // before losing it): a third instance then finds none.
        if let Some(third) = Reader::claim(&view, now, PID, RATE, 1) {
            assert_ne!(
                third.slot(),
                fresh,
                "a third instance took the fresh claim's slot"
            );
        }
    });
}

/// The review's model: six slots held at `held_at`; a claimer that read the
/// clock at `stalled_now` (48 kHz, stereo) races a fresh one at `fresh_now`
/// (16 kHz, mono). The fresh claim keeps its slot (the stalled one may lose
/// its own, stale by the fresh clock), every claim that keeps a slot finds
/// its own format there, and every claim ends.
///
/// Each thread's clock stays where it read it: a stricter adversary than
/// the system's, valid as long as the stall keeps the fresh beats within
/// `BEAT_AHEAD_MS` of the stalled clock (further, they are corrupt values).
fn race_on_stopped_clocks(stalled_now: u64, fresh_now: u64, held_at: u64) {
    model(move || {
        let owned = ring();
        let view = owned.view();
        let _held: Vec<Reader> = (2..MAX_READERS)
            .map(|_| Reader::claim(&view, held_at, PID, 48_000, 1).unwrap())
            .collect();
        let stalled = {
            let owned = owned.clone();
            thread::spawn(move || Reader::claim(&owned.view(), stalled_now, PID, 48_000, 2))
        };
        let fresh = {
            let owned = owned.clone();
            thread::spawn(move || Reader::claim(&owned.view(), fresh_now, PID, 16_000, 1))
        };
        let made = [
            (stalled.join().unwrap(), 48_000, 2),
            (fresh.join().unwrap(), 16_000, 1),
        ];
        if let Some(fresh) = &made[1].0 {
            assert!(fresh.owns(&view), "the fresh claim lost its slot");
        }
        assert_own_formats(&view, fresh_now, &made);
    });
}

#[test]
fn a_claimer_stalled_a_second_never_writes_on_a_fresh_claim() {
    // A 1 001 ms stall: past READER_TIMEOUT_MS. The stalled claim in
    // progress is never taken over; done, it may be, being stale.
    race_on_stopped_clocks(1, 1_002, 1_002);
}

/// The review's model on the system's clock, which every thread reads: the
/// stalled claimer reads 1 until the fresh one moves the clock `stall` on
/// and claims. The stall may fall anywhere in the stalled claim, and the
/// claimers read the clock after each beat they judge, so its length
/// changes nothing past `READER_TIMEOUT_MS`.
///
/// Every slot is free: slots held at 1 would be stale for the fresh claim,
/// which would take one over and never meet the stalled claim; both start
/// on slot 0 instead, the fresh one finding the stalled claim there in
/// progress or done.
fn race_on_one_clock(stall: u64) {
    model(move || {
        let owned = ring();
        let view = owned.view();
        let clock = Arc::new(AtomicU64::new(1));
        let stalled = {
            let owned = owned.clone();
            let clock = clock.clone();
            thread::spawn(move || {
                Reader::claim(
                    &owned.view(),
                    || clock.load(Ordering::SeqCst),
                    PID,
                    48_000,
                    2,
                )
            })
        };
        let fresh = {
            let owned = owned.clone();
            thread::spawn(move || {
                clock.store(1 + stall, Ordering::SeqCst);
                Reader::claim(
                    &owned.view(),
                    || clock.load(Ordering::SeqCst),
                    PID,
                    16_000,
                    1,
                )
            })
        };
        let made = [
            (stalled.join().unwrap(), 48_000, 2),
            (fresh.join().unwrap(), 16_000, 1),
        ];
        let now = 1 + stall;
        let fresh = made[1].0.as_ref().expect("the fresh claim found no slot");
        assert!(fresh.owns(&view), "the fresh claim lost its slot");
        assert!(
            beat(&view, now)[fresh.slot()].is_some(),
            "the fresh claim looks stale"
        );
        assert_own_formats(&view, now, &made);
    });
}

#[test]
fn a_claimer_stalled_any_time_never_writes_on_a_fresh_claim() {
    // Past the bound of the stopped clocks above, and far past it.
    race_on_one_clock(60_001);
    race_on_one_clock(1 << 40);
}

#[test]
fn a_reader_sees_a_published_block_whole_or_not_at_all() {
    model(|| {
        let owned = ring();
        let mut reader = Reader::claim(&owned.view(), 1, PID, RATE, 1).unwrap();
        let slot = beat(&owned.view(), 2)[reader.slot()].unwrap();
        let producer = {
            let owned = owned.clone();
            thread::spawn(move || {
                let mut next = 0.0f32;
                produce(&owned.view(), slot, 2, true, || {
                    next += 1.0;
                    next
                })
            })
        };
        let view = owned.view();
        let mut buf = [0.0f32; 2];
        let block = process_block(&view, &mut reader, 2, &mut buf);
        let written = producer.join().unwrap();
        assert_eq!(written, 2);
        match block {
            Block::Mixed { injected: 2 } => assert_eq!(buf, [1.0, 2.0]),
            Block::Mixed { injected: 0 } | Block::Pass => {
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
            .map(|_| Reader::claim(&view, 1, PID, RATE, 1).unwrap())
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

#[test]
fn one_reader_of_the_chosen_microphone_takes_the_tap_from_another_ones() {
    model(|| {
        let owned = ring();
        let view = owned.view();
        // The webcam's reader holds the tap and beats; then the headset
        // (two processing modes, two readers) becomes the chosen one.
        let mut webcam = Reader::claim_for(&view, 1, PID, endpoint_key("webcam"), RATE, 1).unwrap();
        process_block(&view, &mut webcam, 1, &mut [0.75f32; 2]);
        let headset = endpoint_key("headset");
        set_tap_endpoint(&view, headset);
        let readers: Vec<Reader> = (0..2)
            .map(|_| Reader::claim_for(&view, 1, PID, headset, RATE, 1).unwrap())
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
        let read = read_tap(&view, 2, &mut tap);
        assert_eq!(read.next, 4, "the tap advanced by {}", read.next - 2);
        assert!(
            tap == [0.25, 0.25] || tap == [0.5, 0.5],
            "two writers interleaved: {tap:?}"
        );
        let owner = snapshot(&view, 2).tap_owner.unwrap();
        assert!(readers.iter().any(|reader| reader.slot() == owner));
    });
}

/// The header's own fields, before slot 0's lease, in `View::fields`.
const HEADER_FIELDS: usize = 11;
/// A process found dead.
const DEAD: u32 = 0xdead;

#[test]
fn freeing_a_dead_claim_never_frees_a_live_or_newer_one() {
    model(|| {
        let owned = ring();
        let view = owned.view();
        // An APO died in the middle of its claim of slot 0; slots 1 to 6
        // are held, the last one is free.
        view.fields()[HEADER_FIELDS].store(u64::from(DEAD) << 32 | 1 << 31 | 77);
        let held: Vec<Reader> = (1..MAX_READERS - 1)
            .map(|_| Reader::claim(&view, 1, PID, RATE, 1).unwrap())
            .collect();
        let freeing: Vec<_> = (0..2)
            .map(|_| {
                let owned = owned.clone();
                thread::spawn(move || free_dead_claims(&owned.view(), |pid| pid == DEAD))
            })
            .collect();
        let claiming = {
            let owned = owned.clone();
            thread::spawn(move || Reader::claim(&owned.view(), 1, PID, 16_000, 1))
        };
        let freed: usize = freeing.into_iter().map(|t| t.join().unwrap()).sum();
        let made = [(claiming.join().unwrap(), 16_000, 1)];
        assert_eq!(freed, 1, "the dead claim was freed {freed} times");
        let claim = made[0].0.as_ref().expect("the claim found no slot");
        assert!(claim.owns(&view), "the claim lost its slot");
        assert!(held.iter().all(|reader| reader.owns(&view)));
        assert_own_formats(&view, 1, &made);
    });
}

#[test]
fn an_overlay_that_sees_the_magic_sees_the_whole_header() {
    model(|| {
        // A fresh section: nothing written yet.
        let owned = Arc::new(OwnedRing::with_sizes(4, 4));
        let apo = {
            let owned = owned.clone();
            thread::spawn(move || owned.view().reset())
        };
        let seen = owned.view().check();
        apo.join().unwrap();
        assert!(
            matches!(seen, Ok(()) | Err(LayoutError::BadMagic(0))),
            "the overlay saw {seen:?}"
        );
        assert_eq!(owned.view().check(), Ok(()));
    });
}
