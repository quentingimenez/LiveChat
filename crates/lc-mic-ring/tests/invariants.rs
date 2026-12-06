//! Behaviour of the mic ring as seen by its two sides: the APO readers
//! (`Reader`, `process_block`) inside audiodg and the overlay producer
//! (`produce`, `read_tap`). Protects the guarantees the microphone relies on:
//! an empty or dead ring never alters the voice, samples arrive in order and
//! exactly once per reader, counters tell real underruns from silence, slots
//! and the tap have a single owner, and the layout shared by two binaries of
//! different versions stays pinned.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_mic_ring::{
    header_layout, is_valid_sid, process_block, produce, read_tap, section_sddl, set_gain,
    set_voice_muted, snapshot, Block, Field, LayoutError, OwnedRing, Reader, View, LAYOUT_VERSION,
    MAX_READERS, PRODUCER_TIMEOUT_MS, RAMP_MS, READER_TIMEOUT_MS, SECTION_NAME,
};

const RATE: u32 = 48_000;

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
    let mut reader = Reader::claim(&view, 1_000, RATE, 2).unwrap();
    let input = [0.25f32, -0.0, f32::MIN_POSITIVE / 2.0, -3.5, 1.0e-30, 0.0];
    let mut buf = input;
    // No producer at all.
    assert_eq!(
        process_block(&view, &mut reader, 1_000, &mut buf),
        Block::Pass
    );
    assert_eq!(buf.map(f32::to_bits), input.map(f32::to_bits));
    // A live producer with nothing queued and an unmuted voice.
    produce(&view, 1_001, 0, false, counter());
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    let mut buf = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5];
    process_block(&view, &mut reader, 1_000, &mut buf);
    assert_eq!(buf, [0.0, 0.0, 0.0, 0.5]);
}

#[test]
fn injected_samples_follow_the_producer_in_order_on_every_channel() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, RATE, 2).unwrap();
    let produced = produce(&view, 1_000, 5, true, counter());
    assert_eq!(produced.written, 5);
    assert_eq!(produced.rate, Some(RATE));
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    assert_eq!(produce(&view, 1_000, 8, true, counter()).written, 8);
    // Already 8 ahead: nothing more.
    assert_eq!(produce(&view, 1_001, 8, true, counter()).written, 0);
    let mut buf = [0.0f32; 3];
    process_block(&view, &mut reader, 1_002, &mut buf);
    assert_eq!(produce(&view, 1_003, 8, true, counter()).written, 3);
}

#[test]
fn producer_never_queues_more_than_half_the_ring() {
    let owned = ring(64, 64);
    let view = owned.view();
    let _reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    assert_eq!(produce(&view, 1_000, 1_000, true, counter()).written, 32);
    assert_eq!(snapshot(&view, 1_000).write_pos, 32);
}

#[test]
fn producer_without_a_live_reader_writes_nothing() {
    let owned = ring(64, 64);
    let view = owned.view();
    let produced = produce(&view, 1_000, 8, true, counter());
    assert_eq!(
        (produced.written, produced.rate, produced.readers),
        (0, None, 0)
    );
    let _reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    // The reader stopped beating long ago.
    let later = 1_000 + READER_TIMEOUT_MS + 1;
    assert_eq!(produce(&view, later, 8, true, counter()).written, 0);
}

#[test]
fn idle_producer_lets_queued_samples_play_out_without_underruns() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    produce(&view, 1_000, 2, true, counter());
    produce(&view, 1_001, 2, false, counter());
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    produce(&view, 1_000, 3, true, counter());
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    produce(&view, 1_000, 8, true, || 0.9);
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    produce(&view, 1_000, 1, true, || 0.9);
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    set_voice_muted(&view, true);
    let ramp = (RATE * RAMP_MS / 1000) as usize;
    // Long enough to finish the ramp down while the producer is alive.
    let mut now = 1_000;
    for _ in 0..4 {
        produce(&view, now, 0, false, counter());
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    produce(&view, 1_000, 0, false, counter());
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    set_gain(&view, 0.5);
    // A gain change ramps like the voice; let it settle first.
    let ramp = (RATE * RAMP_MS / 1000) as usize;
    produce(&view, 1_000, ramp as u64 + 4, true, || 0.0);
    let mut settle = vec![0.0f32; ramp + 4];
    process_block(&view, &mut reader, 1_001, &mut settle);
    produce(&view, 1_002, 2, true, || 0.8);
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    set_gain(&view, 0.25);
    produce(&view, 1_000, 0, false, counter());
    let ramp = (RATE * RAMP_MS / 1000) as usize;
    let mut settle = vec![0.0f32; ramp];
    process_block(&view, &mut reader, 1_001, &mut settle);
    let start = snapshot(&view, 1_001).write_pos;
    produce(&view, 1_002, 5, true, || 0.0);
    let hostile = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 10.0, -10.0];
    for (offset, sample) in hostile.iter().enumerate() {
        let index = (start as usize + offset) % view.ring().len();
        view.ring()[index].store(sample.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }
    let mut buf = [0.5f32; 5];
    assert_eq!(
        process_block(&view, &mut reader, 1_003, &mut buf),
        Block::Mixed { injected: 5 }
    );
    let want = [0.5, 0.5, 0.5, 0.5 + 4.0 * 0.25, 0.5 - 4.0 * 0.25];
    assert!(buf.iter().zip(want).all(|(x, w)| close(*x, w)), "{buf:?}");
}

#[test]
fn rate_mismatch_passes_through_and_is_counted() {
    let owned = ring(64, 64);
    let view = owned.view();
    let _first = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    let mut other = Reader::claim(&view, 1_000, 44_100, 1).unwrap();
    // The ring follows the lowest live slot (48 kHz).
    assert_eq!(produce(&view, 1_000, 4, true, || 0.9).rate, Some(RATE));
    let mut buf = [0.1f32; 3];
    assert_eq!(
        process_block(&view, &mut other, 1_001, &mut buf),
        Block::Mismatch
    );
    assert_eq!(buf, [0.1; 3]);
    assert_eq!(
        snapshot(&view, 1_001).readers[other.slot()].mismatch_frames,
        3
    );
}

#[test]
fn two_readers_each_receive_every_sample() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut a = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    let mut b = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    assert_ne!(a.slot(), b.slot());
    produce(&view, 1_000, 4, true, counter());
    let mut ba = [0.0f32; 4];
    let mut bb = [0.0f32; 4];
    process_block(&view, &mut a, 1_001, &mut ba);
    process_block(&view, &mut b, 1_001, &mut bb);
    assert_eq!(ba, bb);
    assert!(close(ba[3], 0.04));
}

#[test]
fn a_reader_that_fell_a_whole_ring_behind_skips_to_live() {
    let owned = ring(16, 64);
    let view = owned.view();
    let mut lead = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    let mut late = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    let mut src = counter();
    for t in 0..10 {
        produce(&view, 1_000 + t, 8, true, &mut src);
        let mut buf = [0.0f32; 8];
        process_block(&view, &mut lead, 1_000 + t, &mut buf);
    }
    // `late` never read: 80 samples behind a 16-sample ring.
    produce(&view, 1_011, 8, true, &mut src);
    let mut buf = [0.0f32; 8];
    assert_eq!(
        process_block(&view, &mut late, 1_011, &mut buf),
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
    let mut lead = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    let mut late = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    let mut src = counter();
    for t in 0..2 {
        produce(&view, 1_000 + t, 8, true, &mut src);
        let mut buf = [0.0f32; 8];
        process_block(&view, &mut lead, 1_000 + t, &mut buf);
    }
    let mut buf = [0.0f32; 16];
    assert_eq!(
        process_block(&view, &mut late, 1_002, &mut buf),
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    field(&view, "read_pos", Some(reader.slot())).store(1_000_000);
    let mut src = counter();
    produce(&view, 1_000, 4, true, &mut src);
    let mut buf = [0.0f32; 4];
    assert_eq!(
        process_block(&view, &mut reader, 1_001, &mut buf),
        Block::Mixed { injected: 0 }
    );
    produce(&view, 1_002, 4, true, &mut src);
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
fn a_new_reader_does_not_replay_old_samples() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut first = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    produce(&view, 1_000, 6, true, counter());
    let mut buf = [0.0f32; 6];
    process_block(&view, &mut first, 1_001, &mut buf);
    let mut second = Reader::claim(&view, 1_002, RATE, 1).unwrap();
    let mut buf = [0.0f32; 2];
    assert_eq!(
        process_block(&view, &mut second, 1_002, &mut buf),
        Block::Mixed { injected: 0 }
    );
}

#[test]
fn claim_rejects_formats_outside_the_supported_range() {
    let owned = ring(64, 64);
    let view = owned.view();
    assert!(Reader::claim(&view, 1, 7_999, 2).is_none());
    assert!(Reader::claim(&view, 1, 384_001, 2).is_none());
    assert!(Reader::claim(&view, 1, RATE, 0).is_none());
    assert!(Reader::claim(&view, 1, RATE, 33).is_none());
    assert!(Reader::claim(&view, 1, 8_000, 1).is_some());
    assert!(Reader::claim(&view, 1, 384_000, 32).is_some());
}

#[test]
fn slots_are_exclusive_until_released_or_stale() {
    let owned = ring(64, 64);
    let view = owned.view();
    let readers: Vec<Reader> = (0..MAX_READERS)
        .map(|_| Reader::claim(&view, 1_000, RATE, 1).unwrap())
        .collect();
    let mut slots: Vec<usize> = readers.iter().map(Reader::slot).collect();
    slots.sort_unstable();
    assert_eq!(slots, (0..MAX_READERS).collect::<Vec<_>>());
    assert!(Reader::claim(&view, 1_000 + READER_TIMEOUT_MS, RATE, 1).is_none());
    readers[2].release(&view);
    assert_eq!(Reader::claim(&view, 1_001, RATE, 1).unwrap().slot(), 2);
    // Every slot stopped beating: the oldest becomes claimable again.
    let later = 1_001 + READER_TIMEOUT_MS + 1;
    assert_eq!(Reader::claim(&view, later, RATE, 1).unwrap().slot(), 0);
    assert!(!readers[0].owns(&view));
    assert!(readers[1].owns(&view));
}

#[test]
fn a_reader_without_a_slot_passes_the_microphone() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut readers: Vec<Reader> = (0..MAX_READERS)
        .map(|_| Reader::claim(&view, 1_000, RATE, 1).unwrap())
        .collect();
    let mut lost = readers.remove(0);
    // Its slot is taken over by a newcomer after it stopped beating.
    let later = 1_000 + READER_TIMEOUT_MS + 1;
    for r in &mut readers {
        let mut buf = [0.0f32; 1];
        process_block(&view, r, later, &mut buf);
    }
    let thief = Reader::claim(&view, later, RATE, 1).unwrap();
    assert_eq!(thief.slot(), lost.slot());
    produce(&view, later, 4, true, || 0.9);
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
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
    let mut a = Reader::claim(&view, 1_000, RATE, 2).unwrap();
    let mut b = Reader::claim(&view, 1_000, RATE, 2).unwrap();
    set_voice_muted(&view, true);
    produce(&view, 1_000, 4, true, || 0.9);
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
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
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
    let mut a = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    let mut buf = [0.0f32; 1];
    process_block(&view, &mut a, 1_000, &mut buf);
    assert_eq!(snapshot(&view, 1_000).tap_owner, Some(a.slot()));
    a.release(&view);
    assert_eq!(snapshot(&view, 1_000).tap_owner, None);
}

#[test]
fn snapshot_reports_every_counter_and_the_peaks() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, RATE, 2).unwrap();
    produce(&view, 1_000, 1, true, || 0.25);
    let mut buf = [0.5f32, -0.5, 0.1, 0.1];
    process_block(&view, &mut reader, 1_005, &mut buf);
    let snap = snapshot(&view, 1_005);
    assert!(snap.producer_playing && !snap.voice_muted);
    assert_eq!((snap.ring_rate, snap.write_pos, snap.gain), (RATE, 1, 1.0));
    let s = snap.readers[reader.slot()];
    assert!(s.live);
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

#[test]
fn reset_forgets_an_earlier_run() {
    let owned = ring(64, 64);
    let view = owned.view();
    let mut reader = Reader::claim(&view, 1_000, RATE, 1).unwrap();
    set_voice_muted(&view, true);
    set_gain(&view, 2.0);
    produce(&view, 1_000, 4, true, counter());
    let mut buf = [0.0f32; 2];
    process_block(&view, &mut reader, 1_000, &mut buf);
    view.reset();
    // Every atomic is zero again, except the three reset writes.
    for ((name, _), field) in header_layout().iter().zip(view.fields()) {
        let want = match *name {
            "magic" => u64::from(lc_mic_ring::MAGIC),
            "version" => u64::from(LAYOUT_VERSION),
            "gain_bits" => u64::from(1.0f32.to_bits()),
            _ => 0,
        };
        assert_eq!(field.load(), want, "{name} after reset");
    }
    let snap = snapshot(&view, 1_000);
    assert_eq!((snap.write_pos, snap.ring_rate, snap.gain), (0, 0, 1.0));
    assert!(!snap.voice_muted && !snap.producer_playing && snap.tap_owner.is_none());
    assert!(snap.readers.iter().all(|r| !r.live && r.frames == 0));
}

/// The APO DLL changes rarely and the overlay often: both read this layout,
/// so any move of a field must come with a `LAYOUT_VERSION` bump.
#[test]
fn layout_v1_is_pinned() {
    assert_eq!(LAYOUT_VERSION, 1);
    let real = OwnedRing::new();
    assert_eq!(real.view().ring().len(), lc_mic_ring::RING_SAMPLES);
    assert_eq!(real.view().tap().len(), lc_mic_ring::TAP_SAMPLES);
    assert_eq!(lc_mic_ring::HEADER_BYTES, 1024);
    assert_eq!(lc_mic_ring::RING_SAMPLES, 1 << 17);
    assert_eq!(lc_mic_ring::TAP_SAMPLES, 1 << 18);
    assert_eq!(lc_mic_ring::SECTION_BYTES, 1024 + (3 << 17) * 4);
    assert_eq!(lc_mic_ring::RING_OFFSET, 1024);
    assert_eq!(lc_mic_ring::TAP_OFFSET, 1024 + (1 << 19));
    assert_eq!(MAX_READERS, 4);
    let slot = |base: usize| {
        [
            ("lease", 0),
            ("rate", 4),
            ("channels", 8),
            ("peak_in_bits", 12),
            ("read_pos", 16),
            ("heartbeat_ms", 24),
            ("process_calls", 32),
            ("frames", 40),
            ("played_frames", 48),
            ("underrun_frames", 56),
            ("stale_frames", 64),
            ("mismatch_frames", 72),
            ("peak_out_bits", 80),
        ]
        .map(move |(name, offset)| (name, base + offset))
    };
    let mut want = vec![
        ("magic", 0),
        ("version", 4),
        ("producer_state", 8),
        ("voice_muted", 12),
        ("gain_bits", 16),
        ("ring_rate", 20),
        ("tap_owner", 24),
        ("tap_rate", 28),
        ("next_lease", 32),
        ("producer_heartbeat_ms", 40),
        ("write_pos", 48),
        ("tap_write_pos", 56),
    ];
    for i in 0..MAX_READERS {
        want.extend(slot(64 + 88 * i));
    }
    assert_eq!(lc_mic_ring::header_layout(), want);
    assert_eq!(lc_mic_ring::header_size(), 64 + 88 * 4);
    assert_eq!(SECTION_NAME, r"Global\LiveChat.MicRing.v1");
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
