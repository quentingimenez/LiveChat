//! Property tests of the mic ring.
//!
//! - Model: random interleavings of `produce`, `process_block` and streams
//!   ending and starting again, for one to three readers at random rates,
//!   against one `VecDeque` per reader holding the samples it is owed. Every
//!   reader gets every sample written for it since it joined, in order,
//!   exactly once and nothing else, is never owed more than half its ring,
//!   and the counters match.
//! - Hostile section: any value in any header field or ring cell never makes
//!   a side panic, never yields a non-finite sample, and the first block
//!   after a claim leaves the microphone bit-exact unless it mixes.
//! - Ramps: the voice and injection gains move monotonically towards their
//!   target, never by more than one ramp step, and land on it exactly.
//! - SIDs: only well-formed SIDs reach the SDDL, unchanged.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;

use lc_mic_ring::{
    beat, is_valid_sid, process_block, produce, read_tap, section_sddl, set_gain, set_voice_muted,
    snapshot, Block, OwnedRing, Reader, View, MAX_SAMPLE, RAMP_MS,
};
use proptest::prelude::*;

const RATE: u32 = 48_000;
/// The claiming process (a live one: nothing here frees its claims).
const PID: u32 = 4_242;
const RING: usize = 32;

#[derive(Debug, Clone)]
enum Op {
    Produce {
        target: u64,
        playing: bool,
    },
    Process {
        reader: usize,
        frames: usize,
    },
    /// The reader's stream ends, and a new one takes a slot.
    Rejoin {
        reader: usize,
    },
}

fn op(readers: usize) -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0u64..40, any::<bool>()).prop_map(|(target, playing)| Op::Produce { target, playing }),
        4 => (0..readers, 0usize..40).prop_map(|(reader, frames)| Op::Process { reader, frames }),
        1 => (0..readers).prop_map(|reader| Op::Rejoin { reader }),
    ]
}

/// The readers' rates, and what they do.
fn scenario() -> impl Strategy<Value = (Vec<u32>, Vec<Op>)> {
    (1usize..=3).prop_flat_map(|readers| {
        (
            prop::collection::vec(
                prop::sample::select(vec![8_000u32, 16_000, 44_100, 48_000]),
                readers,
            ),
            prop::collection::vec(op(readers), 0..120),
        )
    })
}

/// Beats, then tops every live reader's ring up with `next()`.
fn feed(view: &View<'_>, now_ms: u64, target: u64, playing: bool, mut next: impl FnMut() -> f32) {
    for slot in beat(view, now_ms).into_iter().flatten() {
        produce(view, slot, target, playing, &mut next);
    }
}

/// What the model expects for one reader.
#[derive(Default)]
struct Owed {
    samples: VecDeque<f32>,
    /// The producer plays into its slot.
    playing: bool,
    frames: u64,
    played: u64,
    underrun: u64,
}

proptest! {
    #[test]
    fn every_reader_gets_every_sample_in_order((rates, ops) in scenario()) {
        let owned = OwnedRing::with_sizes(RING, 64);
        let view = owned.view();
        view.reset();
        let mut readers: Vec<Reader> =
            rates.iter().map(|&rate| Reader::claim(&view, 1, PID, rate, 1).unwrap()).collect();
        let mut owed: Vec<Owed> = rates.iter().map(|_| Owed::default()).collect();
        let mut next_value = 0u32;
        let mut beaten = false;
        // One millisecond per step: nobody times out within 120 steps.
        for (step, op) in ops.into_iter().enumerate() {
            let now = 2 + step as u64;
            match op {
                Op::Produce { target, playing: on } => {
                    let slots = beat(&view, now);
                    for ((reader, o), &rate) in readers.iter().zip(&mut owed).zip(&rates) {
                        let slot = slots[reader.slot()];
                        prop_assert_eq!(slot.map(|slot| slot.rate), Some(rate));
                        let mut written = Vec::new();
                        let count = produce(&view, slot.unwrap(), target, on, || {
                            next_value += 1;
                            let v = (next_value % 4_000 + 1) as f32 / 1024.0;
                            written.push(v);
                            v
                        });
                        prop_assert_eq!(count, written.len() as u64);
                        prop_assert!(count <= target.min(RING as u64 / 2));
                        if !on {
                            prop_assert_eq!(count, 0);
                        }
                        o.samples.extend(written);
                        // Never owed more than half its ring; topped up to the
                        // target while playing.
                        prop_assert!(o.samples.len() <= RING / 2);
                        if on {
                            prop_assert!(o.samples.len() as u64 >= target.min(RING as u64 / 2));
                        }
                        o.playing = on;
                    }
                    beaten = true;
                }
                Op::Rejoin { reader } => {
                    readers[reader].release(&view);
                    readers[reader] = Reader::claim(&view, now, PID, rates[reader], 1).unwrap();
                    owed[reader] = Owed::default();
                }
                Op::Process { reader, frames } => {
                    let o = &mut owed[reader];
                    let mut buf = vec![0.0f32; frames];
                    let block = process_block(&view, &mut readers[reader], now, &mut buf);
                    // Nobody times out: the only non-mixing block is "no
                    // producer yet".
                    let injected = match block {
                        Block::Mixed { injected } => {
                            prop_assert!(beaten);
                            injected as usize
                        }
                        other => {
                            prop_assert_eq!(other, Block::Pass);
                            prop_assert!(!beaten);
                            0
                        }
                    };
                    prop_assert_eq!(injected, o.samples.len().min(frames));
                    for (i, &x) in buf.iter().enumerate() {
                        let want = if i < injected { o.samples.pop_front().unwrap() } else { 0.0 };
                        prop_assert_eq!(x.to_bits(), want.to_bits());
                    }
                    o.frames += frames as u64;
                    o.played += injected as u64;
                    if o.playing {
                        o.underrun += (frames - injected) as u64;
                    }
                }
            }
        }
        let snap = snapshot(&view, 200);
        for (reader, o) in readers.iter().zip(&owed) {
            let s = snap.readers[reader.slot()];
            prop_assert_eq!((s.frames, s.played_frames, s.underrun_frames), (o.frames, o.played, o.underrun));
        }
    }

    #[test]
    fn a_hostile_section_never_breaks_either_side(
        fields in prop::collection::vec(any::<u64>(), lc_mic_ring::header_layout().len()),
        cells in prop::collection::vec(any::<u32>(), 1..16),
        ring_len in 0usize..20,
        tap_len in 0usize..20,
        mic in prop::collection::vec(any::<f32>(), 0..24),
        channels in 1u32..=4,
        now in any::<u64>(),
        muted in any::<bool>(),
    ) {
        let owned = OwnedRing::with_sizes(ring_len, tap_len);
        let view = owned.view();
        view.reset();
        let mut reader = Reader::claim(&view, now, PID, RATE, channels).unwrap();
        set_voice_muted(&view, muted);
        let all = view.fields();
        prop_assert!(all.len() <= fields.len());
        for (field, value) in all.iter().zip(&fields) {
            field.store(*value);
        }
        for (cell, bits) in view.rings().iter().chain(view.tap()).zip(cells.iter().cycle()) {
            cell.store(*bits, std::sync::atomic::Ordering::Relaxed);
        }
        let mut buf = mic.clone();
        let block = process_block(&view, &mut reader, now, &mut buf);
        prop_assert!(buf.iter().all(|x| x.is_finite()));
        if !matches!(block, Block::Mixed { .. }) {
            // The voice starts unmuted: nothing to ramp, nothing injected.
            for (x, m) in buf.iter().zip(&mic) {
                let want = if m.is_finite() { *m } else { 0.0 };
                prop_assert_eq!(x.to_bits(), want.to_bits());
            }
        }
        for _ in 0..3 {
            let mut buf = mic.clone();
            process_block(&view, &mut reader, now.wrapping_add(1), &mut buf);
            prop_assert!(buf.iter().all(|x| x.is_finite()));
        }
        for slot in beat(&view, now).into_iter().flatten() {
            let written = produce(&view, slot, 64, true, || f32::NAN);
            prop_assert!(written <= (ring_len / 2) as u64);
        }
        let mut out = Vec::new();
        read_tap(&view, fields[0], &mut out);
        prop_assert!(out.len() <= tap_len);
        prop_assert!(out.iter().all(|x| x.is_finite() && x.abs() <= MAX_SAMPLE));
        let snap = snapshot(&view, now);
        prop_assert!(snap.gain.is_finite());
        reader.release(&view);
    }

    #[test]
    fn the_voice_ramp_is_monotonic_and_ends_exactly(
        blocks in prop::collection::vec((any::<bool>(), 1usize..1200), 1..12),
    ) {
        let owned = OwnedRing::with_sizes(16, 16);
        let view = owned.view();
        view.reset();
        let mut reader = Reader::claim(&view, 1, PID, RATE, 1).unwrap();
        let ramp = (RATE * RAMP_MS / 1000) as usize;
        let step = 1.0 / ramp as f32;
        let mut last = 1.0f32;
        for (i, (muted, frames)) in blocks.into_iter().enumerate() {
            let now = 2 + i as u64;
            feed(&view, now, 0, false, || 0.0);
            set_voice_muted(&view, muted);
            let mut buf = vec![1.0f32; frames];
            process_block(&view, &mut reader, now, &mut buf);
            for &x in &buf {
                prop_assert!((0.0..=1.0).contains(&x));
                prop_assert!((x - last).abs() <= step * 1.001, "jump {} -> {}", last, x);
                if muted {
                    prop_assert!(x <= last, "rose {} -> {} while muting", last, x);
                } else {
                    prop_assert!(x >= last, "fell {} -> {} while unmuting", last, x);
                }
                last = x;
            }
            if frames >= ramp {
                prop_assert_eq!(last, if muted { 0.0 } else { 1.0 });
            }
        }
    }

    #[test]
    fn the_gain_ramp_is_monotonic_and_lands_on_the_target(
        blocks in prop::collection::vec((0.0f32..=6.0, 1usize..2400), 1..8),
    ) {
        // Producer samples of 1.0 over a silent microphone: the output is
        // the injection gain itself.
        let owned = OwnedRing::with_sizes(8192, 16);
        let view = owned.view();
        view.reset();
        let mut reader = Reader::claim(&view, 1, PID, RATE, 1).unwrap();
        let ramp = (RATE * RAMP_MS / 1000) as f32;
        let step = 1.0 / ramp;
        let mut last = 1.0f32;
        for (i, (gain, frames)) in blocks.into_iter().enumerate() {
            let now = 2 + i as u64;
            set_gain(&view, gain);
            let target = gain.min(lc_mic_ring::MAX_GAIN);
            feed(&view, now, frames as u64, true, || 1.0);
            let mut buf = vec![0.0f32; frames];
            let block = process_block(&view, &mut reader, now, &mut buf);
            prop_assert_eq!(block, Block::Mixed { injected: frames as u32 });
            let start = last;
            for &x in &buf {
                prop_assert!((x - last).abs() <= step * 1.001, "jump {} -> {}", last, x);
                if target >= start {
                    prop_assert!(x >= last && x <= target, "{} -> {} towards {}", last, x, target);
                } else {
                    prop_assert!(x <= last && x >= target, "{} -> {} towards {}", last, x, target);
                }
                last = x;
            }
            if frames as f32 > ramp * (target - start).abs() + 2.0 {
                prop_assert_eq!(last, target);
            }
        }
    }

    #[test]
    fn only_well_formed_sids_reach_the_sddl(
        text in prop_oneof![
            r"\PC{0,40}",
            "S-1-[0-9]{0,17}(-[0-9]{0,11}){0,17}[-;()A-Z ]?",
        ],
    ) {
        match section_sddl(&text) {
            Some(sddl) => {
                prop_assert!(is_valid_sid(&text));
                // Nothing that could close the ACE or add another one.
                let rest = text.strip_prefix("S-1-").unwrap();
                let parts: Vec<&str> = rest.split('-').collect();
                prop_assert!((2..=16).contains(&parts.len()), "{}", text);
                prop_assert!(parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())));
                prop_assert!(parts[1..].iter().all(|p| p.parse::<u32>().is_ok()));
                prop_assert_eq!(sddl.matches(&*text).count(), 1);
                prop_assert_eq!(sddl.matches('(').count(), 5);
                prop_assert_eq!(sddl.matches(')').count(), 5);
            }
            None => prop_assert!(!is_valid_sid(&text)),
        }
    }

    #[test]
    fn generated_sids_are_accepted(
        authority in 0u64..1_000_000_000_000_000,
        subs in prop::collection::vec(any::<u32>(), 1..=15),
    ) {
        let sid = format!(
            "S-1-{authority}{}",
            subs.iter().map(|s| format!("-{s}")).collect::<String>()
        );
        prop_assert!(is_valid_sid(&sid), "{} refused", sid);
        prop_assert!(section_sddl(&sid).unwrap().contains(&sid));
    }
}
