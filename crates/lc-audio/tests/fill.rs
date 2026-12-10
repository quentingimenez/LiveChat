//! The microphone ring's lead, against the real ring (`lc-mic-ring`): the
//! APO side is `process_block` on a reader, called every 10 ms of the
//! microphone's clock, which runs 500 ppm fast or slow against the
//! overlay's; the overlay ticks every 2 to 9 ms with a 20 ms stall now and
//! then. Ten minutes are simulated per case.
//!
//! Protects: the APO never runs dry (no underrun frame) and receives every
//! sample the overlay produced, in order, exactly once, at the pace of the
//! microphone's clock (fast or slow); the lead never
//! exceeds `MAX_LEAD_MS` and stays near `BASE_LEAD_MS` on average; a ring
//! at another rate (16 kHz) is led the same; nothing is written while not
//! playing, and no starvation is reported when a sound merely starts; a
//! late tick raises the lead by what was consumed meanwhile.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_audio::fill::{FillController, FillReport, BASE_LEAD_MS, MAX_LEAD_MS};
use lc_mic_ring::{beat, process_block, snapshot, OwnedRing, Reader, View};

/// The value of the `k`-th sample produced (exact in `f32`, never 0).
fn value(k: u64) -> f32 {
    ((k % 997) + 1) as f32 / 1024.0
}

/// One tick of the engine for `reader`: beats, then tops its ring up.
fn tick(
    fill: &mut FillController,
    view: &View<'_>,
    reader: &Reader,
    now_ms: u64,
    playing: bool,
    next: impl FnMut() -> f32,
) -> FillReport {
    let slot = beat(view, now_ms)[reader.slot()].expect("a live reader");
    fill.tick(view, slot, playing, next)
}

struct Outcome {
    underrun_frames: u64,
    /// Samples the APO read.
    apo_samples: u64,
    /// Samples the overlay produced, and those the APO received (checked).
    produced: u64,
    checked: u64,
    max_lead_ms: f64,
    mean_lead_ms: f64,
    starved_ticks: u64,
}

/// `ppm`: how much faster the microphone's clock runs.
fn simulate(ppm: f64, rate: u32, minutes: u64) -> Outcome {
    let ring = OwnedRing::new();
    let view = ring.view();
    view.reset();
    let mut reader = Reader::claim(&view, 1, std::process::id(), rate, 1).unwrap();
    let mut fill = FillController::new();
    let block = (rate / 100) as usize;
    let apo_period_us = 10_000.0 / (1.0 + ppm * 1e-6);
    let end_us = minutes * 60 * 1_000_000;
    let mut produced = 0u64;
    let mut consumed = 0u64;
    let mut expected = 0u64;
    let mut checked = 0u64;
    let mut apo_calls = 0u64;
    let mut next_engine_us = 0u64;
    let mut lcg = 0x2545_F491_4F6C_DD1Du64;
    let (mut max_lead, mut lead_sum, mut lead_count) = (0.0f64, 0.0f64, 0u64);
    let mut starved_ticks = 0u64;
    let mut buf = vec![0.0f32; block];
    loop {
        let next_apo_us = ((apo_calls + 1) as f64 * apo_period_us) as u64;
        if next_apo_us.min(next_engine_us) >= end_us {
            break;
        }
        if next_engine_us <= next_apo_us {
            let now_ms = next_engine_us / 1000 + 1;
            let report = tick(&mut fill, &view, &reader, now_ms, true, || {
                let v = value(produced);
                produced += 1;
                v
            });
            if report.starved {
                starved_ticks += 1;
            }
            let lead_ms = (produced - consumed) as f64 * 1000.0 / f64::from(rate);
            max_lead = max_lead.max(lead_ms);
            lead_sum += lead_ms;
            lead_count += 1;
            lcg = lcg.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let step_ms = if (lcg >> 33).is_multiple_of(500) {
                20
            } else {
                2 + (lcg >> 40) % 8
            };
            next_engine_us += step_ms * 1000;
        } else {
            apo_calls += 1;
            buf.fill(0.0);
            process_block(&view, &mut reader, next_apo_us / 1000 + 1, &mut buf);
            for &x in &buf {
                if x != 0.0 {
                    assert_eq!(x, value(expected), "sample {expected} out of order");
                    expected += 1;
                    checked += 1;
                }
            }
            consumed = expected;
        }
    }
    let stats = snapshot(&view, end_us / 1000);
    Outcome {
        underrun_frames: stats.readers[reader.slot()].underrun_frames,
        apo_samples: apo_calls * block as u64,
        produced,
        checked,
        max_lead_ms: max_lead,
        mean_lead_ms: lead_sum / lead_count.max(1) as f64,
        starved_ticks,
    }
}

fn assert_led(outcome: &Outcome, ppm: f64, rate: u32, minutes: u64) {
    assert_eq!(outcome.underrun_frames, 0, "the APO ran dry");
    // Every sample the APO read was produced (none was silence), and every
    // sample produced was read but the lead still queued at the end.
    assert_eq!(outcome.checked, outcome.apo_samples, "the APO read silence");
    let max_lead = u64::from(MAX_LEAD_MS) * u64::from(rate) / 1000;
    assert!(
        outcome.produced - outcome.checked <= max_lead,
        "{} produced, {} received",
        outcome.produced,
        outcome.checked
    );
    // The microphone's clock, not the overlay's, set the pace.
    let mic_seconds = 60.0 * minutes as f64 * (1.0 + ppm * 1e-6);
    let expected = mic_seconds * f64::from(rate);
    assert!(
        (outcome.checked as f64 - expected).abs() < f64::from(rate) / 50.0,
        "{} samples for {expected}",
        outcome.checked
    );
    assert!(
        outcome.max_lead_ms <= f64::from(MAX_LEAD_MS) + 0.5,
        "lead {} ms",
        outcome.max_lead_ms
    );
    let base = f64::from(BASE_LEAD_MS);
    assert!(
        outcome.mean_lead_ms > base * 0.5 && outcome.mean_lead_ms < base * 2.5,
        "mean lead {} ms",
        outcome.mean_lead_ms
    );
    assert!(
        outcome.starved_ticks <= 1,
        "{} starved ticks",
        outcome.starved_ticks
    );
}

#[test]
fn a_microphone_500_ppm_fast_is_led_for_ten_minutes() {
    assert_led(&simulate(500.0, 48_000, 10), 500.0, 48_000, 10);
}

#[test]
fn a_microphone_500_ppm_slow_is_led_for_ten_minutes() {
    assert_led(&simulate(-500.0, 48_000, 10), -500.0, 48_000, 10);
}

#[test]
fn a_16_khz_microphone_is_led_the_same() {
    assert_led(&simulate(500.0, 16_000, 2), 500.0, 16_000, 2);
}

#[test]
fn nothing_is_written_without_a_sound_and_a_start_is_no_starvation() {
    let ring = OwnedRing::with_sizes(4096, 64);
    let view = ring.view();
    view.reset();
    let mut fill = FillController::new();
    let reader = Reader::claim(&view, 10, std::process::id(), 48_000, 2).unwrap();
    let mut calls = 0;
    let idle = tick(&mut fill, &view, &reader, 11, false, || {
        calls += 1;
        0.5
    });
    assert_eq!((idle.written, idle.starved, calls), (0, false, 0));
    // A sound starting fills the whole lead at once: not a starvation.
    let start = tick(&mut fill, &view, &reader, 12, true, || 0.5);
    assert!(!start.starved);
    assert_eq!(start.written, start.target);
    assert_eq!(start.target, u64::from(BASE_LEAD_MS) * 48);
    assert!((fill.target_ms() - f64::from(BASE_LEAD_MS)).abs() < 1e-9);
}

#[test]
fn a_ring_left_empty_while_playing_is_reported() {
    let ring = OwnedRing::with_sizes(1 << 14, 64);
    let view = ring.view();
    view.reset();
    let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
    let mut fill = FillController::new();
    tick(&mut fill, &view, &reader, 2, true, || 0.1);
    // The APO drains far more than the lead before the next tick.
    let mut buf = vec![0.0f32; 48 * 200];
    process_block(&view, &mut reader, 100, &mut buf);
    let report = tick(&mut fill, &view, &reader, 101, true, || 0.1);
    assert!(report.starved);
    assert!(fill.target_ms() > f64::from(BASE_LEAD_MS), "the lead grows");
    assert!(fill.target_ms() <= f64::from(MAX_LEAD_MS));
}

/// The APO reads 10 ms every 10 ms from 5 ms; the overlay ticks every
/// 5 ms, except a 25 ms wait from 500 ms.
#[test]
fn a_late_tick_raises_the_lead_by_what_was_consumed() {
    let ring = OwnedRing::with_sizes(1 << 14, 64);
    let view = ring.view();
    view.reset();
    let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
    let mut fill = FillController::new();
    let mut late = None;
    let mut now = 1;
    while now < 700 {
        tick(&mut fill, &view, &reader, now, true, || 0.1);
        if now == 501 {
            late = Some(fill.target_ms());
        }
        let next = if now == 476 { now + 25 } else { now + 5 };
        for apo in now + 1..=next {
            if apo % 10 == 5 {
                let mut buf = vec![0.0f32; 480];
                process_block(&view, &mut reader, apo, &mut buf);
            }
        }
        now = next;
    }
    assert_eq!(
        snapshot(&view, now).readers[reader.slot()].underrun_frames,
        0
    );
    // Regular ticks: the base lead. The late tick saw 20 to 30 ms consumed:
    // that plus the 20 ms margin.
    let late = late.unwrap();
    assert!(
        (40.0..=50.5).contains(&late),
        "a lead of {late} ms after the late tick"
    );
    let after = fill.target_ms();
    assert!(
        after < late && after > 35.0,
        "{after} ms: it shrinks back slowly"
    );
}
