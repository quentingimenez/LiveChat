//! Behaviour of the mic ring as seen by its two sides: the APO readers
//! (`Reader`, `process_block`) inside audiodg and the overlay producer
//! (`beat`, `produce`, `read_tap`). Protects the guarantees the microphone
//! relies on: an empty or dead ring never alters the voice, every reader gets
//! the samples made for it, at its own rate, in order and exactly once,
//! whatever the other readers run at and whatever order they came in; a new
//! reader never hears what was made for the former one; counters tell real
//! underruns from silence, slots and the tap have a single owner, and the
//! layout shared by two binaries of different versions stays pinned.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::{Cell, RefCell};

use lc_mic_ring::{
    beat, endpoint_key, free_dead_claims, header_layout, is_valid_sid, live_readers, process_block,
    produce, read_tap, section_sddl, set_gain, set_tap_endpoint, set_voice_muted, snapshot,
    tap_endpoint, Block, Field, LayoutError, LiveSlot, OwnedRing, Reader, SlotTrouble, SlotWatch,
    View, LAYOUT_HASH, LAYOUT_VERSION, MAX_READERS, PRODUCER_TIMEOUT_MS, RAMP_MS,
    READER_TIMEOUT_MS, SECTION_NAME,
};

const RATE: u32 = 48_000;
/// The claiming process (a live one: nothing here frees its claims).
const PID: u32 = 4_242;

/// A fresh section, reset as the APO does when it creates it.
fn ring(ring_samples: usize, tap_samples: usize) -> OwnedRing {
    let owned = OwnedRing::with_sizes(ring_samples, tap_samples);
    owned.view().reset();
    owned
}

/// Producer output: 0.01, 0.02, 0.03… so order and duplicates are visible.
fn counter() -> impl FnMut() -> f32 {
    let mut k = 0u32;
    move || {
        k += 1;
        k as f32 / 100.0
    }
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-6
}

/// Beats, then tops every live reader's ring up with `next()`, slot after
/// slot; returns the samples written in all.
fn feed(
    view: &View<'_>,
    now_ms: u64,
    target: u64,
    playing: bool,
    mut next: impl FnMut() -> f32,
) -> u64 {
    beat(view, now_ms)
        .into_iter()
        .flatten()
        .map(|slot| produce(view, slot, target, playing, &mut next))
        .sum()
}

/// The live slot `beat` finds for `reader`.
fn live(view: &View<'_>, now_ms: u64, reader: &Reader) -> LiveSlot {
    beat(view, now_ms)[reader.slot()].expect("the reader is live")
}

/// Samples written for `slot`'s reader and not read yet.
fn queued(view: &View<'_>, slot: usize) -> u64 {
    let stats = snapshot(view, 0).readers[slot];
    stats.write_pos - stats.read_pos
}

/// The atomic named `name` in the header (`slot: None`) or in a reader
/// slot, as another process would find it in the section.
fn field<'a>(view: &View<'a>, name: &str, slot: Option<usize>) -> Field<'a> {
    let layout = header_layout();
    let first_slot = layout.iter().position(|(n, _)| *n == "lease").unwrap();
    let per_slot = (layout.len() - first_slot) / MAX_READERS;
    let index = match slot {
        None => layout[..first_slot].iter().position(|(n, _)| *n == name),
        Some(slot) => layout[first_slot..first_slot + per_slot]
            .iter()
            .position(|(n, _)| *n == name)
            .map(|i| first_slot + slot * per_slot + i),
    };
    view.fields()[index.unwrap_or_else(|| panic!("no field {name}"))]
}

#[test]
fn empty_ring_passes_the_microphone_bit_for_bit() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 2).unwrap();
    let input = [0.25f32, -0.0, f32::MIN_POSITIVE / 2.0, -3.5, 1.0e-30, 0.0];
    let mut buf = input;
    // No producer at all.
    assert_eq!(
        process_block(&view, &mut reader, 1_000, &mut buf),
        Block::Pass
    );
    assert_eq!(buf.map(f32::to_bits), input.map(f32::to_bits));
    // A live producer with nothing queued and an unmuted voice.
    feed(&view, 1_001, 0, false, counter());
    let mut buf = input;
    assert_eq!(
        process_block(&view, &mut reader, 1_002, &mut buf),
        Block::Mixed { injected: 0 }
    );
    assert_eq!(buf.map(f32::to_bits), input.map(f32::to_bits));
}

#[test]
fn non_finite_microphone_samples_become_silence() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let mut buf = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5];
    process_block(&view, &mut reader, 1_000, &mut buf);
    assert_eq!(buf, [0.0, 0.0, 0.0, 0.5]);
}

#[test]
fn injected_samples_follow_the_producer_in_order_on_every_channel() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 2).unwrap();
    let slot = live(&view, 1_000, &reader);
    assert_eq!(slot.rate, RATE);
    assert_eq!(produce(&view, slot, 5, true, counter()), 5);
    let mut buf = [0.5f32; 6];
    assert_eq!(
        process_block(&view, &mut reader, 1_001, &mut buf),
        Block::Mixed { injected: 3 }
    );
    for (frame, want) in buf.chunks(2).zip([0.51, 0.52, 0.53]) {
        assert!(frame.iter().all(|&x| close(x, want)), "{buf:?}");
    }
    let mut buf = [0.0f32; 6];
    assert_eq!(
        process_block(&view, &mut reader, 1_002, &mut buf),
        Block::Mixed { injected: 2 }
    );
    assert!(
        close(buf[0], 0.04) && close(buf[2], 0.05) && buf[4] == 0.0,
        "{buf:?}"
    );
}

#[test]
fn producer_keeps_the_target_ahead_of_the_lead_reader_and_no_further() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    assert_eq!(feed(&view, 1_000, 8, true, counter()), 8);
    // Already 8 ahead: nothing more.
    assert_eq!(feed(&view, 1_001, 8, true, counter()), 0);
    let mut buf = [0.0f32; 3];
    process_block(&view, &mut reader, 1_002, &mut buf);
    assert_eq!(feed(&view, 1_003, 8, true, counter()), 3);
}

#[test]
fn producer_never_queues_more_than_half_the_ring() {
    let owned = ring(64, 64);
    let view = owned.view();
    let reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    assert_eq!(feed(&view, 1_000, 1_000, true, counter()), 32);
    assert_eq!(queued(&view, reader.slot()), 32);
}

#[test]
fn a_slot_being_claimed_or_at_a_hostile_rate_is_not_listed() {
    let owned = ring(64, 64);
    let view = owned.view();
    let reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let slot = reader.slot();
    let lease = field(&view, "lease", Some(slot)).load();
    assert!(beat(&view, 1_000)[slot].is_some());
    // Bit 31 of the lease: a reader still filling its slot in.
    field(&view, "lease", Some(slot)).store(lease | 1 << 31);
    assert_eq!(beat(&view, 1_000)[slot], None, "listed while being claimed");
    field(&view, "lease", Some(slot)).store(lease);
    for hostile in [0, 7_999, 384_001, u64::from(u32::MAX)] {
        field(&view, "rate", Some(slot)).store(hostile);
        assert_eq!(beat(&view, 1_000)[slot], None, "listed at {hostile} Hz");
    }
    field(&view, "rate", Some(slot)).store(u64::from(RATE));
    assert_eq!(beat(&view, 1_000)[slot].map(|live| live.rate), Some(RATE));
}

#[test]
fn a_reader_claimed_as_the_lease_count_wraps_is_listed() {
    // Leases keep bit 31 clear whatever the counter says: a reader never
    // looks as if it were still claiming its slot.
    let owned = ring(64, 64);
    let view = owned.view();
    for next in [0x7FFF_FFFE, 0x7FFF_FFFF, 0xFFFF_FFFE, u64::from(u32::MAX)] {
        field(&view, "next_lease", None).store(next);
        let reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
        assert!(
            beat(&view, 1_000)[reader.slot()].is_some(),
            "a lease counted from {next:#x} is never listed"
        );
        reader.release(&view);
    }
}

#[test]
fn producer_without_a_live_reader_writes_nothing() {
    let owned = ring(64, 64);
    let view = owned.view();
    assert_eq!(beat(&view, 1_000), [None; MAX_READERS]);
    assert_eq!(feed(&view, 1_000, 8, true, counter()), 0);
    let _reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    // The reader stopped beating long ago.
    let later = 1_000 + READER_TIMEOUT_MS + 1;
    assert_eq!(beat(&view, later), [None; MAX_READERS]);
    assert_eq!(feed(&view, later, 8, true, counter()), 0);
}

#[test]
fn idle_producer_lets_queued_samples_play_out_without_underruns() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    feed(&view, 1_000, 2, true, counter());
    feed(&view, 1_001, 2, false, counter());
    let mut buf = [0.0f32; 4];
    assert_eq!(
        process_block(&view, &mut reader, 1_002, &mut buf),
        Block::Mixed { injected: 2 }
    );
    assert!(close(buf[0], 0.01) && close(buf[1], 0.02) && buf[2] == 0.0);
    let stats = snapshot(&view, 1_002).readers[reader.slot()];
    assert_eq!((stats.played_frames, stats.underrun_frames), (2, 0));
}

#[test]
fn underruns_count_missing_frames_only_while_playing() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    feed(&view, 1_000, 3, true, counter());
    let mut buf = [0.0f32; 5];
    process_block(&view, &mut reader, 1_001, &mut buf);
    let stats = snapshot(&view, 1_001).readers[reader.slot()];
    assert_eq!(
        (stats.played_frames, stats.underrun_frames, stats.frames),
        (3, 2, 5)
    );
}

#[test]
fn a_producer_that_never_beat_is_silence_not_staleness() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let mut buf = [0.1f32; 4];
    assert_eq!(
        process_block(&view, &mut reader, 1_000, &mut buf),
        Block::Pass
    );
    assert_eq!(
        snapshot(&view, 1_000).readers[reader.slot()].stale_frames,
        0
    );
}

#[test]
fn dead_producer_passes_the_voice_and_counts_stale_frames() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    feed(&view, 1_000, 8, true, || 0.9);
    let dead = 1_000 + PRODUCER_TIMEOUT_MS + 1;
    let mut buf = [0.1f32; 4];
    assert_eq!(
        process_block(&view, &mut reader, dead, &mut buf),
        Block::Stale
    );
    assert_eq!(buf, [0.1; 4]);
    let stats = snapshot(&view, dead).readers[reader.slot()];
    assert_eq!((stats.stale_frames, stats.played_frames), (4, 0));
    // Exactly at the timeout the producer still counts as alive.
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    feed(&view, 1_000, 1, true, || 0.9);
    let mut buf = [0.0f32; 1];
    assert_eq!(
        process_block(&view, &mut reader, 1_000 + PRODUCER_TIMEOUT_MS, &mut buf),
        Block::Mixed { injected: 1 }
    );
}

#[test]
fn muted_voice_comes_back_after_the_producer_dies() {
    let owned = ring(4096, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    set_voice_muted(&view, true);
    let ramp = (RATE * RAMP_MS / 1000) as usize;
    // Long enough to finish the ramp down while the producer is alive.
    let mut now = 1_000;
    for _ in 0..4 {
        feed(&view, now, 0, false, counter());
        let mut buf = vec![0.5f32; ramp];
        process_block(&view, &mut reader, now, &mut buf);
        now += 10;
    }
    let mut buf = vec![0.5f32; 8];
    process_block(&view, &mut reader, now, &mut buf);
    assert!(
        buf.iter().all(|&x| x == 0.0),
        "voice still audible: {buf:?}"
    );
    // The producer stops beating: after the timeout the voice ramps back up
    // within one ramp length and then passes untouched.
    let dead = now + PRODUCER_TIMEOUT_MS + 1;
    let mut buf = vec![0.5f32; ramp];
    assert_eq!(
        process_block(&view, &mut reader, dead, &mut buf),
        Block::Stale
    );
    assert!(
        buf.windows(2).all(|w| w[0] <= w[1]),
        "ramp up not monotonic"
    );
    assert!(
        close(buf[ramp - 1], 0.5),
        "ramp too slow: {}",
        buf[ramp - 1]
    );
    let mut buf = [0.5f32; 4];
    process_block(&view, &mut reader, dead + 1, &mut buf);
    assert_eq!(buf, [0.5; 4]);
}

#[test]
fn voice_mute_ramps_down_monotonically_over_the_ramp_length() {
    let owned = ring(4096, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    feed(&view, 1_000, 0, false, counter());
    set_voice_muted(&view, true);
    let ramp = (RATE * RAMP_MS / 1000) as usize;
    let mut buf = vec![1.0f32; ramp + 4];
    process_block(&view, &mut reader, 1_001, &mut buf);
    assert!(buf[0] < 1.0 && buf[0] > 0.9, "first frame {}", buf[0]);
    assert!(
        buf.windows(2).all(|w| w[0] >= w[1]),
        "ramp down not monotonic"
    );
    assert_eq!(buf[ramp - 1], 0.0);
    assert!(buf[ramp - 2] > 0.0, "ramp shorter than RAMP_MS");
}

#[test]
fn gain_scales_the_injection_and_is_bounded() {
    let owned = ring(4096, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    set_gain(&view, 0.5);
    // A gain change ramps like the voice; let it settle first.
    let ramp = (RATE * RAMP_MS / 1000) as usize;
    feed(&view, 1_000, ramp as u64 + 4, true, || 0.0);
    let mut settle = vec![0.0f32; ramp + 4];
    process_block(&view, &mut reader, 1_001, &mut settle);
    feed(&view, 1_002, 2, true, || 0.8);
    let mut buf = [0.0f32; 2];
    process_block(&view, &mut reader, 1_003, &mut buf);
    assert!(close(buf[0], 0.4) && close(buf[1], 0.4), "{buf:?}");
    set_gain(&view, f32::NAN);
    assert_eq!(snapshot(&view, 1_003).gain, 0.0);
    set_gain(&view, 1e9);
    assert_eq!(snapshot(&view, 1_003).gain, lc_mic_ring::MAX_GAIN);
    set_gain(&view, -2.0);
    assert_eq!(snapshot(&view, 1_003).gain, 0.0);
}

#[test]
fn hostile_ring_samples_are_bounded_before_the_gain() {
    // The ring is written by another process: a sample it left there is made
    // finite and bounded before the gain, so a NaN is silence while the
    // voice goes on, and a huge sample never outgrows `MAX_SAMPLE * gain`.
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    set_gain(&view, 0.25);
    feed(&view, 1_000, 0, false, counter());
    let ramp = (RATE * RAMP_MS / 1000) as usize;
    let mut settle = vec![0.0f32; ramp];
    process_block(&view, &mut reader, 1_001, &mut settle);
    let start = snapshot(&view, 1_001).readers[reader.slot()].write_pos;
    feed(&view, 1_002, 5, true, || 0.0);
    let hostile = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 10.0, -10.0];
    let ring = view.ring(reader.slot());
    for (offset, sample) in hostile.iter().enumerate() {
        let index = (start as usize + offset) % ring.len();
        ring[index].store(sample.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }
    let mut buf = [0.5f32; 5];
    assert_eq!(
        process_block(&view, &mut reader, 1_003, &mut buf),
        Block::Mixed { injected: 5 }
    );
    let want = [0.5, 0.5, 0.5, 0.5 + 4.0 * 0.25, 0.5 - 4.0 * 0.25];
    assert!(buf.iter().zip(want).all(|(x, w)| close(*x, w)), "{buf:?}");
}

/// Producer output for the reader at `rate`: its samples tell which ring
/// they came from (positive at 48 kHz, negative otherwise) and their order
/// (exact in `f32`, never 0, within `MAX_SAMPLE`).
fn tagged(rate: u32) -> impl FnMut() -> f32 {
    let sign = if rate == RATE { 1.0 } else { -1.0 };
    let mut k = 0u32;
    move || {
        k += 1;
        sign * ((k % 2_000) + 1) as f32 / 1024.0
    }
}

/// The first sample where `heard` differs from `want`, if any.
fn first_difference(heard: &[f32], want: &[f32]) -> Option<(usize, f32, f32)> {
    let differs = heard
        .iter()
        .zip(want)
        .position(|(a, b)| a.to_bits() != b.to_bits());
    differs.map(|i| (i, heard[i], want[i]))
}

#[test]
fn readers_at_different_rates_each_get_their_whole_stream_in_both_orders() {
    // A 48 kHz stream and a 16 kHz one, claimed in either order, each
    // consuming 10 ms blocks of its own size: each gets every sample made
    // for it, in order, once, and nothing made for the other.
    for rates in [[48_000u32, 16_000], [16_000, 48_000]] {
        let owned = ring(4096, 64);
        let view = owned.view();
        let mut readers: Vec<Reader> = rates
            .iter()
            .map(|&rate| Reader::claim(&view, 1_000, PID, rate, 1).unwrap())
            .collect();
        let mut sources: Vec<_> = rates.iter().map(|&rate| tagged(rate)).collect();
        let mut made = [0u64; 2];
        let mut heard: [Vec<f32>; 2] = [Vec::new(), Vec::new()];
        for step in 0..50u64 {
            let now = 1_000 + step * 10;
            let slots = beat(&view, now);
            for (i, reader) in readers.iter().enumerate() {
                let slot = slots[reader.slot()].unwrap();
                assert_eq!(slot.rate, rates[i]);
                // 30 ms ahead at the reader's own rate.
                let target = u64::from(rates[i]) * 30 / 1000;
                made[i] += produce(&view, slot, target, true, &mut sources[i]);
            }
            for (i, reader) in readers.iter_mut().enumerate() {
                let mut buf = vec![0.0f32; rates[i] as usize / 100];
                assert!(matches!(
                    process_block(&view, reader, now + 5, &mut buf),
                    Block::Mixed { .. }
                ));
                heard[i].extend_from_slice(&buf);
            }
        }
        for (i, reader) in readers.iter().enumerate() {
            let mut source = tagged(rates[i]);
            let want: Vec<f32> = (0..heard[i].len()).map(|_| source()).collect();
            assert_eq!(
                first_difference(&heard[i], &want),
                None,
                "{rates:?}: reader at {} Hz (index, heard, made)",
                rates[i]
            );
            // All made but what is still queued: the lead less the last block.
            let queued = u64::from(rates[i]) * 20 / 1000;
            assert_eq!(made[i], heard[i].len() as u64 + queued, "{rates:?}");
            let stats = snapshot(&view, 1_500).readers[reader.slot()];
            assert_eq!(stats.underrun_frames, 0, "{rates:?}");
            assert_eq!(stats.played_frames, heard[i].len() as u64);
        }
    }
}

#[test]
fn two_readers_each_receive_every_sample() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut a = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let mut b = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    assert_ne!(a.slot(), b.slot());
    for slot in beat(&view, 1_000).into_iter().flatten() {
        assert_eq!(produce(&view, slot, 4, true, counter()), 4);
    }
    let mut ba = [0.0f32; 4];
    let mut bb = [0.0f32; 4];
    process_block(&view, &mut a, 1_001, &mut ba);
    process_block(&view, &mut b, 1_001, &mut bb);
    assert_eq!(ba, bb);
    assert!(close(ba[3], 0.04));
}

#[test]
fn a_slow_reader_never_holds_back_a_fast_one() {
    // One reader stops reading: its ring fills up to half and stops there,
    // while the other keeps getting all it asks for.
    let owned = ring(16, 64);
    let view = owned.view();
    let mut fast = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let mut stuck = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let mut src = counter();
    for t in 0..10 {
        let now = 1_000 + t;
        let slots = beat(&view, now);
        produce(&view, slots[stuck.slot()].unwrap(), 8, true, || 0.5);
        produce(&view, slots[fast.slot()].unwrap(), 8, true, &mut src);
        let mut buf = [0.0f32; 8];
        assert_eq!(
            process_block(&view, &mut fast, now, &mut buf),
            Block::Mixed { injected: 8 }
        );
        let want: Vec<f32> = (1..=8).map(|k| (t * 8 + k) as f32 / 100.0).collect();
        assert_eq!(buf.to_vec(), want);
    }
    assert_eq!(queued(&view, stuck.slot()), 8);
    let mut buf = [0.0f32; 8];
    assert_eq!(
        process_block(&view, &mut stuck, 1_010, &mut buf),
        Block::Mixed { injected: 8 }
    );
    assert_eq!(buf, [0.5; 8]);
}

#[test]
fn a_read_position_more_than_a_ring_behind_skips_to_live() {
    // Only a hostile section (or a producer of another layout) can put a
    // reader that far behind: its samples are overwritten, never replayed.
    let owned = ring(16, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    feed(&view, 1_000, 8, true, counter());
    let start = snapshot(&view, 1_000).readers[reader.slot()].read_pos;
    field(&view, "write_pos", Some(reader.slot())).store(start + 17);
    let mut buf = [0.0f32; 8];
    assert_eq!(
        process_block(&view, &mut reader, 1_001, &mut buf),
        Block::Mixed { injected: 0 }
    );
    assert_eq!(buf, [0.0; 8], "stale samples replayed");
}

#[test]
fn a_reader_exactly_one_ring_behind_still_gets_every_sample() {
    // Its oldest sample is the next one the producer would overwrite: still
    // there, so nothing is skipped.
    let owned = ring(16, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let slot = live(&view, 1_000, &reader);
    let start = snapshot(&view, 1_000).readers[reader.slot()].read_pos;
    let mut src = counter();
    produce(&view, slot, 8, true, &mut src);
    // Written up to 16 ahead, as a producer with a longer ring would.
    let ring = view.ring(reader.slot());
    for k in 8..16 {
        let cell = &ring[((start + k) % 16) as usize];
        cell.store(
            ((k + 1) as f32 / 100.0).to_bits(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    field(&view, "write_pos", Some(reader.slot())).store(start + 16);
    let mut buf = [0.0f32; 16];
    assert_eq!(
        process_block(&view, &mut reader, 1_002, &mut buf),
        Block::Mixed { injected: 16 }
    );
    let want: Vec<f32> = (1..=16).map(|k| k as f32 / 100.0).collect();
    assert_eq!(buf.to_vec(), want);
}

#[test]
fn a_read_position_from_the_future_skips_to_live() {
    // Garbage ahead of the producer must not mute the ring until the
    // producer catches up with it: the reader drops to the live position
    // at once (what was queued meanwhile counts as past) and plays on.
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    field(&view, "read_pos", Some(reader.slot())).store(1_000_000);
    let mut src = counter();
    feed(&view, 1_000, 4, true, &mut src);
    let mut buf = [0.0f32; 4];
    assert_eq!(
        process_block(&view, &mut reader, 1_001, &mut buf),
        Block::Mixed { injected: 0 }
    );
    feed(&view, 1_002, 4, true, &mut src);
    let mut buf = [0.0f32; 4];
    assert_eq!(
        process_block(&view, &mut reader, 1_003, &mut buf),
        Block::Mixed { injected: 4 }
    );
    assert_eq!(buf, [0.05, 0.06, 0.07, 0.08]);
}

#[test]
fn a_tap_owner_outside_the_slots_is_reported_as_none() {
    let owned = ring(64, 64);
    let view = owned.view();
    let owner = field(&view, "tap_owner", None);
    owner.store(MAX_READERS as u64);
    assert_eq!(snapshot(&view, 1_000).tap_owner, Some(MAX_READERS - 1));
    owner.store(MAX_READERS as u64 + 1);
    assert_eq!(snapshot(&view, 1_000).tap_owner, None);
}

#[test]
fn a_new_reader_never_hears_what_was_made_for_the_former_one() {
    // The first stream leaves with 4 samples still queued in its slot; the
    // next one takes the same slot at another rate: it starts at the live
    // position, and the producer idle there (no underrun counted).
    let owned = ring(64, 64);
    let view = owned.view();
    let mut first = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    feed(&view, 1_000, 6, true, counter());
    let mut buf = [0.0f32; 2];
    process_block(&view, &mut first, 1_001, &mut buf);
    first.release(&view);
    let mut second = Reader::claim(&view, 1_002, PID, 16_000, 1).unwrap();
    assert_eq!(second.slot(), first.slot());
    let mut buf = [0.0f32; 6];
    assert_eq!(
        process_block(&view, &mut second, 1_002, &mut buf),
        Block::Mixed { injected: 0 }
    );
    assert_eq!(buf, [0.0; 6]);
    let stats = snapshot(&view, 1_002).readers[second.slot()];
    assert!(!stats.playing);
    assert_eq!(stats.underrun_frames, 0);
}

#[test]
fn a_slot_taken_over_gets_nothing_made_for_its_former_reader() {
    let owned = ring(64, 64);
    let view = owned.view();
    let first = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let former = live(&view, 1_000, &first);
    first.release(&view);
    let second = Reader::claim(&view, 1_000, PID, 16_000, 1).unwrap();
    assert_eq!(second.slot(), former.index);
    // Before the producer starts writing.
    assert_eq!(produce(&view, former, 8, true, || 0.9), 0);
    // While it writes: the samples are never published.
    let taken = RefCell::new(None);
    let mut calls = 0;
    let third_rate = 44_100;
    let current = live(&view, 1_000, &second);
    let written = produce(&view, current, 8, true, || {
        calls += 1;
        if calls == 1 {
            second.release(&view);
            *taken.borrow_mut() = Reader::claim(&view, 1_000, PID, third_rate, 1);
        }
        0.9
    });
    assert_eq!((written, calls), (0, 8));
    let mut third = taken.into_inner().unwrap();
    assert_eq!(third.slot(), former.index);
    let mut buf = [0.0f32; 8];
    assert_eq!(
        process_block(&view, &mut third, 1_001, &mut buf),
        Block::Mixed { injected: 0 }
    );
    assert_eq!(buf, [0.0; 8]);
    let stats = snapshot(&view, 1_001).readers[third.slot()];
    assert_eq!(
        (stats.write_pos - stats.read_pos, stats.playing),
        (0, false)
    );
}

#[test]
fn a_producer_holding_a_former_lease_leaves_the_new_reader_alone() {
    let owned = ring(64, 64);
    let view = owned.view();
    let first = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let former = live(&view, 1_000, &first);
    first.release(&view);
    let second = Reader::claim(&view, 1_000, PID, 16_000, 1).unwrap();
    let current = live(&view, 1_000, &second);
    assert_eq!(current.index, former.index);
    assert_eq!(produce(&view, current, 8, true, || 0.5), 8);
    // The former reader's producer, late: it neither stops the new
    // reader's sound nor writes into its ring.
    assert_eq!(produce(&view, former, 8, false, || 0.9), 0);
    assert_eq!(produce(&view, former, 16, true, || 0.9), 0);
    let stats = snapshot(&view, 1_000).readers[second.slot()];
    assert_eq!((stats.write_pos - stats.read_pos, stats.playing), (8, true));
    let ring = view.ring(second.slot());
    let at = (stats.write_pos % 64) as usize;
    let past = ring[at..at + 8]
        .iter()
        .map(|cell| f32::from_bits(cell.load(std::sync::atomic::Ordering::Relaxed)));
    assert!(
        past.clone().all(|s| s == 0.0),
        "{:?}",
        past.collect::<Vec<_>>()
    );
}

#[test]
fn claim_rejects_formats_outside_the_supported_range() {
    let owned = ring(64, 64);
    let view = owned.view();
    assert!(Reader::claim(&view, 1, PID, 7_999, 2).is_none());
    assert!(Reader::claim(&view, 1, PID, 384_001, 2).is_none());
    assert!(Reader::claim(&view, 1, PID, RATE, 0).is_none());
    assert!(Reader::claim(&view, 1, PID, RATE, 33).is_none());
    assert!(Reader::claim(&view, 1, PID, 8_000, 1).is_some());
    assert!(Reader::claim(&view, 1, PID, 384_000, 32).is_some());
}

#[test]
fn slots_are_exclusive_until_released_or_stale() {
    let owned = ring(64, 64);
    let view = owned.view();
    let readers: Vec<Reader> = (0..MAX_READERS)
        .map(|_| Reader::claim(&view, 1_000, PID, RATE, 1).unwrap())
        .collect();
    let mut slots: Vec<usize> = readers.iter().map(Reader::slot).collect();
    slots.sort_unstable();
    assert_eq!(slots, (0..MAX_READERS).collect::<Vec<_>>());
    assert!(Reader::claim(&view, 1_000 + READER_TIMEOUT_MS, PID, RATE, 1).is_none());
    readers[2].release(&view);
    assert_eq!(Reader::claim(&view, 1_001, PID, RATE, 1).unwrap().slot(), 2);
    // Every slot stopped beating: the oldest becomes claimable again.
    let later = 1_001 + READER_TIMEOUT_MS + 1;
    assert_eq!(Reader::claim(&view, later, PID, RATE, 1).unwrap().slot(), 0);
    assert!(!readers[0].owns(&view));
    assert!(readers[1].owns(&view));
}

/// A slot's heartbeat, as another process would find it in the section.
fn heartbeat(view: &View<'_>, slot: usize) -> u64 {
    field(view, "heartbeat_ms", Some(slot)).load()
}

#[test]
fn a_heartbeat_from_the_far_future_keeps_neither_a_dead_slot_nor_the_tap() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut readers: Vec<Reader> = (0..MAX_READERS)
        .map(|_| Reader::claim(&view, 1_000, PID, RATE, 1).unwrap())
        .collect();
    let mut buf = [0.0f32; 1];
    process_block(&view, &mut readers[3], 1_000, &mut buf);
    let gone = readers[3].slot();
    assert_eq!(snapshot(&view, 1_000).tap_owner, Some(gone));
    // A corrupt or hostile section dates the slot's heartbeat far ahead of
    // the clock, and its owner goes; every other reader beats on.
    field(&view, "heartbeat_ms", Some(gone)).store(u64::MAX);
    let now = 1_500;
    assert_eq!(beat(&view, now)[gone], None, "a dead slot is listed");
    assert!(!snapshot(&view, now).readers[gone].live);
    process_block(&view, &mut readers[0], now, &mut buf);
    assert_eq!(
        snapshot(&view, now).tap_owner,
        Some(readers[0].slot()),
        "the dead owner keeps the tap"
    );
    // A newcomer takes the slot over and dates it back to its own clock.
    let mut newcomer = Reader::claim(&view, now, PID, RATE, 1).expect("the slot stays lost");
    assert_eq!(newcomer.slot(), gone);
    assert_eq!(heartbeat(&view, gone), now);
    assert!(beat(&view, now)[gone].is_some(), "the newcomer looks dead");
    assert!(
        Reader::claim(&view, now, PID, RATE, 1).is_none(),
        "a third instance took the newcomer's slot"
    );
    // Written again after the claim, the owner's next block dates it back.
    field(&view, "heartbeat_ms", Some(gone)).store(u64::MAX);
    process_block(&view, &mut newcomer, now + 10, &mut buf);
    assert_eq!(heartbeat(&view, gone), now + 10);
    assert!(
        beat(&view, now + 10)[gone].is_some(),
        "the owner looks dead"
    );
}

#[test]
fn a_beat_up_to_ten_seconds_ahead_of_a_stopped_clock_is_a_beat() {
    let owned = ring(64, 64);
    let view = owned.view();
    // Fresh claims, made at `fresh`, hold every slot.
    let fresh = 2 + 10_000;
    let mut readers: Vec<Reader> = (0..MAX_READERS)
        .map(|_| Reader::claim(&view, fresh, PID, RATE, 1).unwrap())
        .collect();
    let first = readers[0].slot();
    // A clock stopped at 2 (read once per tick, as the producer does) sees
    // those beats ten seconds ahead (`BEAT_AHEAD_MS`): still beats, live,
    // never taken over nor dated back.
    assert!(snapshot(&view, 2).readers[first].live);
    assert!(
        Reader::claim(&view, 2, PID, RATE, 1).is_none(),
        "a stalled claimer took a fresh claim"
    );
    let mut buf = [0.0f32; 1];
    process_block(&view, &mut readers[0], 2, &mut buf);
    assert_eq!(
        heartbeat(&view, first),
        fresh,
        "a stalled block dated it back"
    );
    // One millisecond further, the beat is not a beat any more.
    assert!(!snapshot(&view, 1).readers[first].live);
    let taker = Reader::claim(&view, 1, PID, RATE, 1).expect("a corrupt beat keeps its slot");
    assert_eq!(taker.slot(), first);
    assert_eq!(heartbeat(&view, first), 1);
}

#[test]
fn a_claim_in_progress_is_never_taken_over() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut readers: Vec<Reader> = (0..MAX_READERS)
        .map(|_| Reader::claim(&view, 1_000, PID, RATE, 1).unwrap())
        .collect();
    assert!(!snapshot(&view, 1_000).readers[0].claiming);
    // The first claimer stalls in the middle of its claim, after its beat
    // at 1 000: its lease still says it is claiming (`LEASE_CLAIMING`).
    let lease = field(&view, "lease", Some(0));
    let claiming = lease.load() | 1 << 31;
    lease.store(claiming);
    // Every other reader beats on; a newcomer claims at `now`.
    let mut claim_at = |now: u64| {
        let mut buf = [0.0f32; 1];
        for reader in &mut readers[1..] {
            process_block(&view, reader, now, &mut buf);
        }
        Reader::claim(&view, now, PID, RATE, 1).map(|r| r.slot())
    };
    // Its claimer, however long it stalls, still writes the slot: taken
    // over, it would finish its claim over the newcomer's.
    for now in [1_000 + READER_TIMEOUT_MS + 1, 1 << 40] {
        assert_eq!(
            claim_at(now),
            None,
            "a stalled claim was taken over at {now}"
        );
        assert_eq!(lease.load(), claiming, "a stalled claim was written");
        assert_eq!(beat(&view, now)[0], None, "a claim in progress is listed");
    }
    // Only its claimer's death, proven, frees it (see below); meanwhile
    // the diagnostics show it.
    assert!(snapshot(&view, 1 << 40).readers[0].claiming);
}

#[test]
fn a_beat_written_after_a_claimer_read_the_clock_is_no_corrupt_one() {
    let owned = ring(64, 64);
    let view = owned.view();
    let readers: Vec<Reader> = (0..MAX_READERS)
        .map(|_| Reader::claim(&view, 1_000, PID, RATE, 1).unwrap())
        .collect();
    // A claimer reads the clock at 1 000 and stalls a minute, while every
    // reader beats on: it reads the clock again after each beat it judges,
    // so none is a minute ahead of its clock (a corrupt beat).
    let reads = Cell::new(0u32);
    let clock = || {
        reads.set(reads.get() + 1);
        if reads.get() > 1 {
            return 61_000;
        }
        for slot in 0..MAX_READERS {
            field(&view, "heartbeat_ms", Some(slot)).store(61_000);
        }
        1_000
    };
    assert_eq!(
        Reader::claim(&view, clock, PID, RATE, 1).map(|r| r.slot()),
        None,
        "a stalled claimer took a fresh beat for a corrupt one"
    );
    assert!(readers.iter().all(|reader| reader.owns(&view)));
}

#[test]
fn a_claim_leaves_a_slot_whose_owner_beat_since_it_was_judged() {
    let owned = ring(64, 64);
    let view = owned.view();
    let readers: Vec<Reader> = (0..MAX_READERS)
        .map(|_| Reader::claim(&view, 1_000, PID, RATE, 1).unwrap())
        .collect();
    // Every slot is stale at 5 000; the owner of slot 0 beats again right
    // after the claimer read the clock to judge it.
    let first = Cell::new(true);
    let clock = || {
        if first.replace(false) {
            field(&view, "heartbeat_ms", Some(0)).store(5_000);
        }
        5_000
    };
    let taker = Reader::claim(&view, clock, PID, RATE, 1).expect("every slot is stale");
    assert_eq!(taker.slot(), 1, "the claim took a slot its owner beat");
    assert!(readers[0].owns(&view));
}

#[test]
fn a_producer_beat_from_beyond_ten_seconds_ahead_mutes_no_voice() {
    let voice = |ahead: u64| {
        let owned = ring(64, 64);
        let view = owned.view();
        let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
        set_voice_muted(&view, true);
        field(&view, "producer_heartbeat_ms", None).store(1_000 + ahead);
        let mut buf = [0.5f32; 4];
        let block = process_block(&view, &mut reader, 1_000, &mut buf);
        (block, buf)
    };
    // Up to `BEAT_AHEAD_MS` ahead, a beat: the producer lives, the voice
    // ramps down.
    let (block, buf) = voice(10_000);
    assert_eq!(block, Block::Mixed { injected: 0 });
    assert!(buf[3] < 0.5, "a live producer's mute is ignored: {buf:?}");
    // Further, a corrupt value: no producer, the voice passes bit for bit.
    let (block, buf) = voice(10_001);
    assert_eq!(
        block,
        Block::Stale,
        "a corrupt beat keeps the producer alive"
    );
    assert_eq!(buf, [0.5; 4]);
}

/// The process another APO's claim names, found dead or alive by the tests.
const DEAD: u32 = 0xdead;
const ALIVE: u32 = 0xa11e;

/// Slot 0 claimed by `pid`, the claim still in progress (as its claimer
/// left it if it died there); every other slot held by a live reader.
fn claim_left_in_progress(view: &View<'_>, pid: u32) -> (u64, Vec<Reader>) {
    let readers: Vec<Reader> = (0..MAX_READERS)
        .map(|_| Reader::claim(view, 1_000, PID, RATE, 1).unwrap())
        .collect();
    let claim = u64::from(pid) << 32 | 1 << 31 | 77;
    field(view, "lease", Some(0)).store(claim);
    (claim, readers.into_iter().skip(1).collect())
}

#[test]
fn a_claim_names_its_process_and_a_reclaim_keeps_it() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, 0x1234_5678, RATE, 1).unwrap();
    let lease = field(&view, "lease", Some(reader.slot()));
    assert_eq!(lease.load() >> 32, 0x1234_5678);
    assert_eq!(lease.load() & 1 << 31, 0, "the claim never ended");
    reader.release(&view);
    let mut buf = [0.0f32; 1];
    process_block(&view, &mut reader, 1_001, &mut buf);
    let lease = field(&view, "lease", Some(reader.slot()));
    assert_eq!(
        lease.load() >> 32,
        0x1234_5678,
        "a reclaim lost its process"
    );
}

#[test]
fn a_claim_whose_process_died_is_freed_and_claimed_again() {
    let owned = ring(64, 64);
    let view = owned.view();
    let (_, readers) = claim_left_in_progress(&view, DEAD);
    assert!(Reader::claim(&view, 1_000, PID, RATE, 1).is_none());
    let mut asked = Vec::new();
    let freed = free_dead_claims(&view, |pid| {
        asked.push(pid);
        pid == DEAD
    });
    assert_eq!(freed, 1);
    // Only a claim in progress is asked about: a reader's ended claim is
    // taken over by its timeout, never freed.
    assert_eq!(asked, [DEAD], "asked about other claims than the one left");
    assert_eq!(field(&view, "lease", Some(0)).load(), 0);
    assert!(!snapshot(&view, 1_000).readers[0].claiming);
    let taker = Reader::claim(&view, 1_000, PID, RATE, 1).expect("the freed slot");
    assert_eq!(taker.slot(), 0);
    assert!(readers.iter().all(|reader| reader.owns(&view)));
}

#[test]
fn a_claim_whose_process_lives_is_kept_and_an_ended_claim_never_freed() {
    let owned = ring(64, 64);
    let view = owned.view();
    let (claim, readers) = claim_left_in_progress(&view, ALIVE);
    // Its claimer may only be stalled: it still writes the slot.
    assert_eq!(free_dead_claims(&view, |pid| pid == DEAD), 0);
    assert_eq!(field(&view, "lease", Some(0)).load(), claim);
    assert!(Reader::claim(&view, 1_000, PID, RATE, 1).is_none());
    // Even with every process dead, the readers' ended claims stay.
    assert_eq!(free_dead_claims(&view, |_| true), 1);
    assert!(readers.iter().all(|reader| reader.owns(&view)));
}

#[test]
fn a_claim_that_changed_after_its_process_was_found_dead_is_not_freed() {
    let owned = ring(64, 64);
    let view = owned.view();
    let (_, readers) = claim_left_in_progress(&view, DEAD);
    // Another APO frees the dead claim and claims the slot while this one
    // asks whether the process died: its answer is about the former claim.
    let newer = u64::from(ALIVE) << 32 | 1 << 31 | 78;
    let freed = free_dead_claims(&view, |pid| {
        field(&view, "lease", Some(0)).store(newer);
        pid == DEAD
    });
    assert_eq!(freed, 0, "a claim made since was freed");
    assert_eq!(field(&view, "lease", Some(0)).load(), newer);
    assert!(readers.iter().all(|reader| reader.owns(&view)));
}

#[test]
fn a_claim_stuck_past_the_reader_timeout_is_told_once() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut watch = SlotWatch::default();
    let stuck = |stuck_claims| {
        Some(SlotTrouble {
            stuck_claims,
            full: false,
        })
    };
    assert_eq!(watch.look(&view, 1_000), None, "trouble on a free ring");
    // Claims come and go in microseconds: one seen at each look is none
    // stuck.
    let lease = field(&view, "lease", Some(0));
    for (now, count) in [(1_000, 1), (3_000, 2), (5_000, 3)] {
        lease.store(u64::from(ALIVE) << 32 | 1 << 31 | count);
        assert_eq!(watch.look(&view, now), None, "a passing claim is stuck");
    }
    // The same claim for longer than the reader timeout is.
    assert_eq!(watch.look(&view, 5_000 + READER_TIMEOUT_MS), None);
    assert_eq!(watch.look(&view, 5_001 + READER_TIMEOUT_MS), stuck(1));
    assert_eq!(watch.look(&view, 60_000), None, "told twice");
    free_dead_claims(&view, |_| true);
    assert_eq!(watch.look(&view, 60_001), stuck(0), "the end is not told");
    assert_eq!(watch.look(&view, 60_002), None);
}

#[test]
fn every_slot_taken_is_told_once() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut watch = SlotWatch::default();
    let mut readers: Vec<Reader> = (1..MAX_READERS)
        .map(|_| Reader::claim(&view, 1_000, PID, RATE, 1).unwrap())
        .collect();
    assert_eq!(
        watch.look(&view, 1_000),
        None,
        "a free slot left is trouble"
    );
    let full = |full| {
        Some(SlotTrouble {
            stuck_claims: 0,
            full,
        })
    };
    // The last slot taken by a claim in progress counts.
    let last = field(&view, "lease", Some(MAX_READERS - 1));
    last.store(u64::from(ALIVE) << 32 | 1 << 31 | 9);
    assert_eq!(watch.look(&view, 1_000), full(true));
    assert_eq!(watch.look(&view, 1_000), None, "told twice");
    last.store(0);
    assert_eq!(watch.look(&view, 1_000), full(false), "the end is not told");
    // A reader that stops beating leaves its slot free to take again.
    readers.push(Reader::claim(&view, 1_000, PID, RATE, 1).unwrap());
    assert_eq!(watch.look(&view, 1_000), full(true));
    assert_eq!(
        watch.look(&view, 1_001 + READER_TIMEOUT_MS),
        full(false),
        "stale readers keep their slots"
    );
    assert!(readers.iter().all(|reader| reader.owns(&view)));
}

#[test]
fn a_reader_without_a_slot_passes_the_microphone() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut readers: Vec<Reader> = (0..MAX_READERS)
        .map(|_| Reader::claim(&view, 1_000, PID, RATE, 1).unwrap())
        .collect();
    let mut lost = readers.remove(0);
    // Its slot is taken over by a newcomer after it stopped beating.
    let later = 1_000 + READER_TIMEOUT_MS + 1;
    for r in &mut readers {
        let mut buf = [0.0f32; 1];
        process_block(&view, r, later, &mut buf);
    }
    let thief = Reader::claim(&view, later, PID, RATE, 1).unwrap();
    assert_eq!(thief.slot(), lost.slot());
    feed(&view, later, 4, true, || 0.9);
    let mut buf = [0.2f32; 2];
    assert_eq!(
        process_block(&view, &mut lost, later, &mut buf),
        Block::NoSlot
    );
    assert_eq!(buf, [0.2; 2]);
}

#[test]
fn a_lost_lease_is_reclaimed_on_the_next_block() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    reader.release(&view);
    assert!(!reader.owns(&view));
    let mut buf = [0.0f32; 1];
    assert_eq!(
        process_block(&view, &mut reader, 1_001, &mut buf),
        Block::Pass
    );
    assert!(reader.owns(&view));
}

#[test]
fn the_tap_records_the_clean_microphone_of_a_single_owner() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut a = Reader::claim(&view, 1_000, PID, RATE, 2).unwrap();
    let mut b = Reader::claim(&view, 1_000, PID, RATE, 2).unwrap();
    set_voice_muted(&view, true);
    feed(&view, 1_000, 4, true, || 0.9);
    let mut buf = [0.2f32, 0.4, -0.2, -0.4];
    process_block(&view, &mut a, 1_001, &mut buf);
    let mut other = [0.7f32; 4];
    process_block(&view, &mut b, 1_001, &mut other);
    assert_eq!(snapshot(&view, 1_001).tap_owner, Some(a.slot()));
    let mut out = Vec::new();
    let read = read_tap(&view, 0, &mut out);
    assert_eq!((read.next, read.lost, read.rate), (2, 0, RATE));
    assert!(close(out[0], 0.3) && close(out[1], -0.3), "{out:?}");
    // The owner stops beating: the other reader takes the tap over.
    let later = 1_001 + READER_TIMEOUT_MS + 1;
    let mut other = [0.1f32; 4];
    process_block(&view, &mut b, later, &mut other);
    assert_eq!(snapshot(&view, later).tap_owner, Some(b.slot()));
    let mut out = Vec::new();
    assert_eq!(read_tap(&view, 2, &mut out).next, 4);
    assert!(out.iter().all(|&x| close(x, 0.1)));
}

#[test]
fn read_tap_reports_samples_lost_by_a_lagging_consumer() {
    let owned = ring(64, 16);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let mut buf = [0.5f32; 40];
    process_block(&view, &mut reader, 1_000, &mut buf);
    let mut out = Vec::new();
    let read = read_tap(&view, 0, &mut out);
    assert_eq!((read.next, read.lost, out.len()), (40, 24, 16));
    // A position from the future (hostile header) reads nothing.
    let mut out = Vec::new();
    assert_eq!(read_tap(&view, 1_000, &mut out).next, 40);
    assert!(out.is_empty());
}

#[test]
fn releasing_the_tap_owner_frees_the_tap() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut a = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let mut buf = [0.0f32; 1];
    process_block(&view, &mut a, 1_000, &mut buf);
    assert_eq!(snapshot(&view, 1_000).tap_owner, Some(a.slot()));
    a.release(&view);
    assert_eq!(snapshot(&view, 1_000).tap_owner, None);
}

/// Microphones as Windows names them (`IMMDevice::GetId`).
const HEADSET: &str = "{0.0.1.00000000}.{8f0c7c3e-1f2a-4b5c-9d6e-0a1b2c3d4e5f}";
const WEBCAM: &str = "{0.0.1.00000000}.{11111111-2222-3333-4444-555555555555}";

/// A reader of the microphone `id`, claimed at 1 s.
fn reader_of(view: &View<'_>, id: &str) -> Reader {
    Reader::claim_for(view, 1_000, PID, endpoint_key(id), RATE, 1).unwrap()
}

/// One block of two frames of `level` from `reader` at `now_ms`.
fn says(view: &View<'_>, reader: &mut Reader, now_ms: u64, level: f32) {
    let mut buf = [level; 2];
    process_block(view, reader, now_ms, &mut buf);
}

/// What the tap received since `from`, and where the next read starts.
fn tapped(view: &View<'_>, from: u64) -> (Vec<f32>, u64) {
    let mut out = Vec::new();
    let next = read_tap(view, from, &mut out).next;
    (out, next)
}

fn all_close(samples: &[f32], level: f32) -> bool {
    samples.iter().all(|&x| close(x, level))
}

// The overlay learns the voice from the tap: it carries the microphone the
// overlay chose (Windows' default when it is equipped), not the first one
// an application opened.
#[test]
fn the_tap_carries_the_chosen_microphone_whatever_order_they_were_claimed_in() {
    let owned = ring(64, 64);
    let view = owned.view();
    // Discord opened the webcam first; the voice is the headset's.
    let mut webcam = reader_of(&view, WEBCAM);
    let mut headset = reader_of(&view, HEADSET);
    set_tap_endpoint(&view, endpoint_key(HEADSET));
    says(&view, &mut webcam, 1_001, 0.8);
    says(&view, &mut headset, 1_001, 0.1);
    says(&view, &mut webcam, 1_002, 0.8);
    assert_eq!(snapshot(&view, 1_002).tap_owner, Some(headset.slot()));
    let (samples, next) = tapped(&view, 0);
    assert_eq!(next, 2, "{samples:?}");
    assert!(all_close(&samples, 0.1), "{samples:?}");
}

#[test]
fn a_change_of_the_chosen_microphone_hands_the_tap_over_at_once() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut headset = reader_of(&view, HEADSET);
    let mut webcam = reader_of(&view, WEBCAM);
    set_tap_endpoint(&view, endpoint_key(HEADSET));
    says(&view, &mut headset, 1_001, 0.1);
    says(&view, &mut webcam, 1_001, 0.8);
    let (samples, from) = tapped(&view, 0);
    assert!(
        samples.len() == 2 && all_close(&samples, 0.1),
        "{samples:?}"
    );
    // The webcam becomes the voice's while the headset still beats: the
    // tap moves at its next block, not a reader timeout later.
    set_tap_endpoint(&view, endpoint_key(WEBCAM));
    says(&view, &mut headset, 1_002, 0.1);
    says(&view, &mut webcam, 1_002, 0.8);
    assert_eq!(snapshot(&view, 1_002).tap_owner, Some(webcam.slot()));
    let (samples, from) = tapped(&view, from);
    assert!(
        samples.len() == 2 && all_close(&samples, 0.8),
        "{samples:?}"
    );
    // And back.
    set_tap_endpoint(&view, endpoint_key(HEADSET));
    says(&view, &mut webcam, 1_003, 0.8);
    says(&view, &mut headset, 1_003, 0.1);
    assert_eq!(snapshot(&view, 1_003).tap_owner, Some(headset.slot()));
    let (samples, _) = tapped(&view, from);
    assert!(
        samples.len() == 2 && all_close(&samples, 0.1),
        "{samples:?}"
    );
}

#[test]
fn a_reader_of_an_unknown_microphone_writes_the_tap_only_while_none_is_chosen() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut unknown = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    let mut headset = reader_of(&view, HEADSET);
    // None chosen: the first live reader keeps the tap, whatever its
    // microphone.
    says(&view, &mut unknown, 1_001, 0.3);
    says(&view, &mut headset, 1_001, 0.1);
    assert_eq!(snapshot(&view, 1_001).tap_owner, Some(unknown.slot()));
    let (samples, from) = tapped(&view, 0);
    assert!(
        samples.len() == 2 && all_close(&samples, 0.3),
        "{samples:?}"
    );
    // One chosen: only its readers write.
    set_tap_endpoint(&view, endpoint_key(HEADSET));
    says(&view, &mut unknown, 1_002, 0.3);
    says(&view, &mut headset, 1_002, 0.1);
    let (samples, from) = tapped(&view, from);
    assert!(
        samples.len() == 2 && all_close(&samples, 0.1),
        "{samples:?}"
    );
    // One chosen that no application opened: the tap stays silent.
    set_tap_endpoint(&view, endpoint_key(WEBCAM));
    says(&view, &mut unknown, 1_003, 0.3);
    says(&view, &mut headset, 1_003, 0.1);
    let (samples, from) = tapped(&view, from);
    assert!(samples.is_empty(), "{samples:?}");
    // None chosen again: the live holder keeps it.
    set_tap_endpoint(&view, 0);
    says(&view, &mut unknown, 1_004, 0.3);
    says(&view, &mut headset, 1_004, 0.1);
    assert_eq!(snapshot(&view, 1_004).tap_owner, Some(headset.slot()));
    let (samples, _) = tapped(&view, from);
    assert!(
        samples.len() == 2 && all_close(&samples, 0.1),
        "{samples:?}"
    );
}

#[test]
fn a_reader_keeps_its_microphone_in_its_slot_and_through_a_reclaim() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut headset = reader_of(&view, HEADSET);
    let endpoint = field(&view, "endpoint", Some(headset.slot()));
    assert_eq!(endpoint.load(), endpoint_key(HEADSET));
    set_tap_endpoint(&view, endpoint_key(HEADSET));
    // Its slot lost, then claimed again at its next block: still the
    // headset's, so it still writes the tap.
    headset.release(&view);
    says(&view, &mut headset, 1_001, 0.1);
    assert!(headset.owns(&view));
    let endpoint = field(&view, "endpoint", Some(headset.slot()));
    assert_eq!(endpoint.load(), endpoint_key(HEADSET));
    let (samples, _) = tapped(&view, 0);
    assert!(
        samples.len() == 2 && all_close(&samples, 0.1),
        "{samples:?}"
    );
    // A reader of an unknown microphone leaves none in its slot.
    let other = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    assert_eq!(field(&view, "endpoint", Some(other.slot())).load(), 0);
}

// The overlay asks the section which microphone the tap carries (the
// recorder reads the copy only when it is the one it records) and which
// microphone each live reader serves (the test chime asks who uses them).
#[test]
fn the_overlay_reads_which_microphone_the_tap_and_each_reader_carry() {
    let owned = ring(64, 64);
    let view = owned.view();
    assert_eq!(tap_endpoint(&view), 0, "none named yet");
    let webcam = reader_of(&view, WEBCAM);
    let headset = reader_of(&view, HEADSET);
    let unknown = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    assert_eq!(live(&view, 1_001, &webcam).endpoint, endpoint_key(WEBCAM));
    assert_eq!(live(&view, 1_001, &headset).endpoint, endpoint_key(HEADSET));
    assert_eq!(live(&view, 1_001, &unknown).endpoint, 0);
    for named in [endpoint_key(HEADSET), endpoint_key(WEBCAM), 0] {
        set_tap_endpoint(&view, named);
        assert_eq!(tap_endpoint(&view), named);
    }
}

/// The voice thread and the meter look at which microphones the APO runs
/// on without beating: their look must not pass for the producer's beat
/// (the readers mute the voice and mix the rings only while it beats).
#[test]
fn the_live_readers_are_listed_like_a_beat_without_beating() {
    let owned = ring(64, 64);
    let view = owned.view();
    let webcam = reader_of(&view, WEBCAM);
    let headset = reader_of(&view, HEADSET);
    let listed = live_readers(&view, 1_001);
    assert_eq!(
        field(&view, "producer_heartbeat_ms", None).load(),
        0,
        "a look beat"
    );
    assert_eq!(
        listed[webcam.slot()].unwrap().endpoint,
        endpoint_key(WEBCAM)
    );
    assert_eq!(
        listed[headset.slot()].unwrap().endpoint,
        endpoint_key(HEADSET)
    );
    assert_eq!(listed.iter().flatten().count(), 2);
    assert_eq!(listed, beat(&view, 1_001), "a beat lists the same");
    assert_eq!(field(&view, "producer_heartbeat_ms", None).load(), 1_001);
    // A reader that stopped beating is no longer listed.
    let later = 1_000 + READER_TIMEOUT_MS + 1;
    assert!(live_readers(&view, later).iter().all(Option::is_none));
}

#[test]
fn an_endpoint_key_names_one_microphone_whatever_the_case_and_is_never_zero() {
    assert_eq!(endpoint_key(HEADSET), endpoint_key(&HEADSET.to_uppercase()));
    assert_ne!(endpoint_key(HEADSET), endpoint_key(WEBCAM));
    for id in ["", "a", HEADSET, WEBCAM] {
        assert_ne!(endpoint_key(id), 0, "{id:?}");
    }
    // FNV-1a over the bytes, ASCII letters lowered: the APO and the overlay
    // of two releases name a microphone alike.
    assert_eq!(endpoint_key(""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(endpoint_key("a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(endpoint_key("A"), 0xaf63_dc4c_8601_ec8c);
    assert_ne!(
        endpoint_key("É"),
        endpoint_key("é"),
        "only ASCII is lowered"
    );
}

#[test]
fn snapshot_reports_every_counter_and_the_peaks() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 2).unwrap();
    feed(&view, 1_000, 1, true, || 0.25);
    let mut buf = [0.5f32, -0.5, 0.1, 0.1];
    process_block(&view, &mut reader, 1_005, &mut buf);
    let snap = snapshot(&view, 1_005);
    assert!(!snap.voice_muted);
    assert_eq!(snap.gain, 1.0);
    let s = snap.readers[reader.slot()];
    assert!(s.live && s.playing);
    // The reader started two rings ahead of the fresh slot, read the one
    // sample written and asked for one more.
    assert_eq!((s.write_pos, s.read_pos), (2 * 64 + 1, 2 * 64 + 1));
    assert_eq!(
        (s.rate, s.channels, s.process_calls, s.frames),
        (RATE, 2, 1, 2)
    );
    assert_eq!((s.played_frames, s.underrun_frames), (1, 1));
    assert!(
        close(s.peak_in, 0.1),
        "peak_in is the mono average: {}",
        s.peak_in
    );
    assert!(close(s.peak_out, 0.75), "peak_out {}", s.peak_out);
    let dead = snapshot(&view, 1_005 + READER_TIMEOUT_MS + 1);
    assert!(!dead.readers[reader.slot()].live);
}

#[test]
fn reset_then_check_accepts_and_damage_is_reported() {
    let owned = OwnedRing::with_sizes(64, 64);
    let view = owned.view();
    assert_eq!(view.check(), Err(LayoutError::BadMagic(0)));
    view.reset();
    assert_eq!(view.check(), Ok(()));
    let fields = view.fields();
    fields[1].store(u64::from(LAYOUT_VERSION + 1));
    assert_eq!(
        view.check(),
        Err(LayoutError::BadVersion(LAYOUT_VERSION + 1))
    );
    // The APO logs these: they name the value it found.
    assert!(LayoutError::BadMagic(0xdead_beef)
        .to_string()
        .contains("0xdeadbeef"));
    let message = LayoutError::BadVersion(7).to_string();
    assert!(message.contains('7') && message.contains(&LAYOUT_VERSION.to_string()));
}

/// A build between two releases may leave a section of this version laid
/// out otherwise (slots of another size, under the same name): it is
/// refused like a section of another version, never read at the wrong
/// offsets.
#[test]
fn a_section_of_another_layout_is_refused() {
    let owned = OwnedRing::with_sizes(64, 64);
    let view = owned.view();
    view.reset();
    let fingerprint = field(&view, "layout_hash", None);
    assert_eq!(fingerprint.load(), u64::from(LAYOUT_HASH));
    // Where a version 2 build with 88-byte slots kept the voice flag (0 or
    // 1), and a fingerprint one bit away.
    for other in [0, 1, LAYOUT_HASH ^ 1] {
        fingerprint.store(u64::from(other));
        assert_eq!(view.check(), Err(LayoutError::Fingerprint(other)));
    }
    fingerprint.store(u64::from(LAYOUT_HASH));
    assert_eq!(view.check(), Ok(()));
    // A section of another version says so first.
    field(&view, "version", None).store(u64::from(LAYOUT_VERSION + 1));
    fingerprint.store(0);
    assert_eq!(
        view.check(),
        Err(LayoutError::BadVersion(LAYOUT_VERSION + 1))
    );
    let message = LayoutError::Fingerprint(0x1234_abcd).to_string();
    assert!(
        message.contains("0x1234abcd") && message.contains(&format!("{LAYOUT_HASH:#010x}")),
        "{message}"
    );
}

#[test]
fn reset_forgets_an_earlier_run() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, PID, RATE, 1).unwrap();
    set_voice_muted(&view, true);
    set_gain(&view, 2.0);
    feed(&view, 1_000, 4, true, counter());
    let mut buf = [0.0f32; 2];
    process_block(&view, &mut reader, 1_000, &mut buf);
    view.reset();
    // Every atomic is zero again, except the three reset writes.
    for ((name, _), field) in header_layout().iter().zip(view.fields()) {
        let want = match *name {
            "magic" => u64::from(lc_mic_ring::MAGIC),
            "version" => u64::from(LAYOUT_VERSION),
            "layout_hash" => u64::from(LAYOUT_HASH),
            "gain_bits" => u64::from(1.0f32.to_bits()),
            _ => 0,
        };
        assert_eq!(field.load(), want, "{name} after reset");
    }
    let snap = snapshot(&view, 1_000);
    assert_eq!(snap.gain, 1.0);
    assert!(!snap.voice_muted && snap.tap_owner.is_none());
    assert!(snap
        .readers
        .iter()
        .all(|r| !r.live && !r.playing && r.frames == 0 && r.write_pos == 0));
}

/// The APO DLL changes rarely and the overlay often: both read this layout,
/// so any move of a field must come with a `LAYOUT_VERSION` bump (and moves
/// the fingerprint, which keeps a build between two releases from reading a
/// section of its version laid out otherwise).
#[test]
fn layout_v2_is_pinned() {
    assert_eq!(LAYOUT_VERSION, 2);
    let real = OwnedRing::new();
    assert_eq!(real.view().rings().len(), lc_mic_ring::RINGS_SAMPLES);
    for slot in 0..MAX_READERS {
        assert_eq!(real.view().ring(slot).len(), lc_mic_ring::RING_SAMPLES);
    }
    assert!(real.view().ring(MAX_READERS).is_empty());
    assert_eq!(real.view().tap().len(), lc_mic_ring::TAP_SAMPLES);
    assert_eq!(lc_mic_ring::HEADER_BYTES, 1024);
    assert_eq!(lc_mic_ring::RING_SAMPLES, 1 << 17);
    assert_eq!(lc_mic_ring::RINGS_SAMPLES, 8 << 17);
    assert_eq!(lc_mic_ring::TAP_SAMPLES, 1 << 18);
    assert_eq!(lc_mic_ring::SECTION_BYTES, 1024 + (10 << 17) * 4);
    assert_eq!(lc_mic_ring::RING_OFFSET, 1024);
    assert_eq!(lc_mic_ring::TAP_OFFSET, 1024 + (8 << 19));
    assert_eq!(MAX_READERS, 8);
    let slot = |base: usize| {
        [
            ("lease", 0),
            ("rate", 8),
            ("channels", 12),
            ("peak_in_bits", 16),
            ("pad", 20),
            ("read_pos", 24),
            ("heartbeat_ms", 32),
            ("process_calls", 40),
            ("frames", 48),
            ("played_frames", 56),
            ("underrun_frames", 64),
            ("stale_frames", 72),
            ("write_pos", 80),
            ("peak_out_bits", 88),
            ("playing", 92),
            ("endpoint", 96),
        ]
        .map(move |(name, offset)| (name, base + offset))
    };
    let mut want = vec![
        ("magic", 0),
        ("version", 4),
        ("layout_hash", 8),
        ("voice_muted", 12),
        ("gain_bits", 16),
        ("tap_owner", 20),
        ("tap_rate", 24),
        ("next_lease", 28),
        ("producer_heartbeat_ms", 32),
        ("tap_write_pos", 40),
        ("tap_endpoint", 48),
    ];
    for i in 0..MAX_READERS {
        want.extend(slot(56 + 104 * i));
    }
    assert_eq!(lc_mic_ring::header_layout(), want);
    assert_eq!(lc_mic_ring::header_size(), 56 + 104 * 8);
    // Changes with any field, width or size above (computed at build).
    assert_eq!(LAYOUT_HASH, 0xa29f_ba25);
    assert_eq!(SECTION_NAME, r"Global\LiveChat.MicRing.v2");
}

#[test]
fn section_sddl_grants_the_user_read_write_at_medium_integrity() {
    let sid = "S-1-5-21-1004336348-1177238915-682003330-1001";
    assert_eq!(
        section_sddl(sid).as_deref(),
        Some(
            "D:(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)\
             (A;;GRGW;;;S-1-5-21-1004336348-1177238915-682003330-1001)S:(ML;;NWNR;;;ME)"
        )
    );
}

#[test]
fn malformed_sids_are_refused() {
    for bad in [
        "",
        "S-1",
        "S-1-5",
        "S-2-5-21",
        "s-1-5-21",
        "S-1-5-21-",
        "S-1--5",
        "S-1-5-21-x",
        "S-1-5-21-4294967296",
        "S-1-5-21-+1",
        "S-1-5-21-1)(A;;GA;;;WD",
        "S-1-5-21-1 ",
        "S-1-5-١٢",
        "S-1-1234567890123456-1",
    ] {
        assert!(!is_valid_sid(bad), "{bad:?} accepted");
        assert!(section_sddl(bad).is_none(), "{bad:?} produced an SDDL");
    }
    let fifteen = format!("S-1-5{}", "-4294967295".repeat(15));
    assert!(is_valid_sid(&fifteen));
    assert!(!is_valid_sid(&format!("{fifteen}-1")), "16 sub-authorities");
    for good in ["S-1-5-18", "S-1-5-19", "S-1-16-4096", "S-1-5-21-1-2-3-1001"] {
        assert!(is_valid_sid(good), "{good:?} refused");
    }
}
