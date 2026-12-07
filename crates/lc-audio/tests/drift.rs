//! Drift correction of the monitoring.
//!
//! The controller is run against a model of the monitor buffer for ten
//! simulated minutes: the mix arrives in 2 to 9 ms chunks at the
//! microphone's clock, 500 ppm fast or slow, and leaves at the headphones'
//! clock through a resampler applying the controller's correction. The
//! resampler itself is checked on real audio: it applies the ratio it is
//! given and the device's format.
//!
//! Protects: the buffer never runs dry after its first second, settles
//! within a few milliseconds of its target, and the correction stays
//! within `MAX_CORRECTION` and converges to the drift; without drift the
//! correction stays near zero; a reset forgets the past; the monitor
//! resampler converts 48 kHz stereo to the device's rate and channels,
//! each side in its place and their average on a mono device, consumes
//! more input with a positive correction, and stops when its
//! input runs out; the microphone resampler drops its staged input on a
//! clear; only device rates from 8 to 384 kHz are taken; a drift is
//! caught up without overshoot (critical
//! damping), within 4 ms, and fully (integral action); the level is
//! smoothed over half a second.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::VecDeque;

use common::{middle, power};
use lc_audio::drift::{DriftController, MAX_CORRECTION};
use lc_audio::stream::{MicResampler, MonitorResampler};

const TARGET_FRAMES: f64 = 30.0 * 48.0;

struct Outcome {
    dry_after_warmup: u64,
    worst_error_ms: f64,
    final_correction: f64,
    max_correction: f64,
}

fn simulate(ppm: f64, minutes: u64) -> Outcome {
    let mut controller = DriftController::new(TARGET_FRAMES);
    // Input frames per second arriving (microphone clock) and leaving at
    // the nominal ratio (headphones clock).
    let arrive_rate = 48_000.0 * (1.0 + ppm * 1e-6);
    let mut level = 0.0f64;
    let mut t_ms = 0u64;
    let mut lcg = 0x9E37_79B9_7F4A_7C15u64;
    let mut out = Outcome {
        dry_after_warmup: 0,
        worst_error_ms: 0.0,
        final_correction: 0.0,
        max_correction: 0.0,
    };
    let mut primed = false;
    while t_ms < minutes * 60_000 {
        lcg = lcg.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let step = 2 + (lcg >> 40) % 8;
        let dt = step as f64 / 1000.0;
        t_ms += step;
        level += arrive_rate * dt;
        if !primed {
            // The monitor starts once its buffer reached the target.
            primed = level >= TARGET_FRAMES;
            continue;
        }
        let correction = controller.update(level, dt);
        out.max_correction = out.max_correction.max(correction.abs());
        let leave = 48_000.0 * (1.0 + correction) * dt;
        if leave > level {
            if t_ms > 1000 {
                out.dry_after_warmup += 1;
            }
            level = 0.0;
        } else {
            level -= leave;
        }
        if t_ms > 120_000 {
            let error_ms = (level - TARGET_FRAMES).abs() / 48.0;
            out.worst_error_ms = out.worst_error_ms.max(error_ms);
        }
        out.final_correction = correction;
    }
    out
}

fn assert_settles(outcome: &Outcome, ppm: f64) {
    assert_eq!(outcome.dry_after_warmup, 0, "the monitor ran dry");
    assert!(
        outcome.worst_error_ms < 12.0,
        "{} ms off the target after two minutes",
        outcome.worst_error_ms
    );
    assert!(outcome.max_correction <= MAX_CORRECTION + 1e-12);
    let drift = ppm * 1e-6;
    assert!(
        (outcome.final_correction - drift).abs() < 150e-6,
        "correction {} for a drift of {drift}",
        outcome.final_correction
    );
}

#[test]
fn a_microphone_500_ppm_fast_keeps_the_monitor_level() {
    assert_settles(&simulate(500.0, 10), 500.0);
}

#[test]
fn a_microphone_500_ppm_slow_keeps_the_monitor_level() {
    assert_settles(&simulate(-500.0, 10), -500.0);
}

#[test]
fn without_drift_the_correction_stays_small() {
    let outcome = simulate(0.0, 3);
    assert_settles(&outcome, 0.0);
}

#[test]
fn the_correction_is_bounded_and_reset_forgets() {
    let mut controller = DriftController::new(TARGET_FRAMES);
    assert_eq!(controller.target(), TARGET_FRAMES);
    for _ in 0..10_000 {
        controller.update(TARGET_FRAMES * 20.0, 0.005);
    }
    assert!((controller.correction() - MAX_CORRECTION).abs() < 1e-12);
    for _ in 0..10_000 {
        controller.update(0.0, 0.005);
    }
    assert!((controller.correction() + MAX_CORRECTION).abs() < 1e-12);
    controller.reset();
    assert_eq!(controller.correction(), 0.0);
    // At the target after a reset, nothing to correct.
    assert!(controller.update(TARGET_FRAMES, 0.005).abs() < 1e-9);
    // Non-finite or negative inputs never poison the controller.
    controller.update(f64::NAN, 0.005);
    controller.update(TARGET_FRAMES, f64::INFINITY);
    controller.update(TARGET_FRAMES, -1.0);
    assert!(controller.correction().is_finite());
}

/// One second of a 1 kHz tone at −6 dBFS, 48 kHz stereo.
fn tone_48k(seconds: f64) -> Vec<f32> {
    let frames = (48_000.0 * seconds) as usize;
    let mut out = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let x = 0.5 * (std::f32::consts::TAU * 1000.0 * i as f32 / 48_000.0).sin();
        out.push(x);
        out.push(x);
    }
    out
}

/// Pulls device frames from `fifo` in 10 ms requests until it runs out.
fn pull_all(resampler: &mut MonitorResampler, fifo: &mut VecDeque<f32>) -> Vec<f32> {
    let (rate, channels) = resampler.format();
    let request = (rate / 100) as usize;
    let mut out = Vec::new();
    loop {
        let mut chunk = vec![0.0f32; request * channels];
        let written = resampler.fill(fifo, &mut chunk);
        out.extend_from_slice(&chunk[..written * channels]);
        if written < request {
            return out;
        }
    }
}

#[test]
fn the_monitor_resampler_converts_to_the_device_format() {
    for (rate, channels) in [(48_000u32, 2usize), (44_100, 2), (96_000, 1), (48_000, 6)] {
        let mut resampler = MonitorResampler::new(rate, channels).unwrap();
        assert_eq!(resampler.format(), (rate, channels));
        let mut fifo: VecDeque<f32> = tone_48k(1.0).into_iter().collect();
        let out = pull_all(&mut resampler, &mut fifo);
        let frames = out.len() / channels;
        let expected = rate as usize;
        assert!(
            frames + expected / 20 > expected && frames <= expected,
            "{rate} Hz × {channels}: {frames} frames"
        );
        let first: Vec<f32> = out.iter().step_by(channels).copied().collect();
        let at = power(middle(&first), f64::from(rate), 1000.0);
        let off = power(middle(&first), f64::from(rate), 1500.0);
        assert!(at > 100.0 * off, "{rate} Hz: the tone moved");
        if channels >= 2 {
            let second: Vec<f32> = out.iter().skip(1).step_by(channels).copied().collect();
            assert_eq!(first, second, "left and right in the first two channels");
        }
        if channels > 2 {
            assert!(out.iter().skip(2).step_by(channels).all(|&x| x == 0.0));
        }
    }
}

#[test]
fn each_side_keeps_its_place_and_a_mono_device_gets_their_average() {
    for (rate, channels) in [(96_000u32, 1usize), (44_100, 2), (48_000, 6)] {
        let mut resampler = MonitorResampler::new(rate, channels).unwrap();
        // Left at 0.6, right at 0.2, for half a second.
        let mut fifo: VecDeque<f32> = std::iter::repeat_n([0.6f32, 0.2], 24_000)
            .flatten()
            .collect();
        let out = pull_all(&mut resampler, &mut fifo);
        let frames: Vec<&[f32]> = out.chunks(channels).collect();
        // Past the resampler's first frames, which start from silence.
        for frame in &frames[frames.len() / 4..frames.len() * 3 / 4] {
            let expected: &[f32] = match channels {
                1 => &[0.4],
                2 => &[0.6, 0.2],
                _ => &[0.6, 0.2, 0.0, 0.0, 0.0, 0.0],
            };
            assert!(
                frame
                    .iter()
                    .zip(expected)
                    .all(|(x, e)| (x - e).abs() < 1e-4),
                "{rate} Hz × {channels}: {frame:?}"
            );
        }
    }
}

#[test]
fn a_positive_correction_consumes_more_input() {
    let consumed = |correction: f64| {
        let mut resampler = MonitorResampler::new(48_000, 2).unwrap();
        resampler.set_correction(correction);
        let mut fifo: VecDeque<f32> = tone_48k(2.0).into_iter().collect();
        let mut produced = 0usize;
        while produced < 48_000 {
            let mut chunk = vec![0.0f32; 480 * 2];
            produced += resampler.fill(&mut fifo, &mut chunk);
        }
        96_000 - fifo.len() / 2
    };
    let neutral = consumed(0.0);
    let faster = consumed(0.002);
    let slower = consumed(-0.002);
    // 0.2 % of 48 000 frames is 96 frames.
    assert!(faster > neutral + 60, "{faster} vs {neutral}");
    assert!(slower + 60 < neutral, "{slower} vs {neutral}");
}

#[test]
fn the_mic_resampler_gives_mono_at_the_ring_rate() {
    for rate in [48_000u32, 44_100, 16_000] {
        let mut resampler = MicResampler::new(rate).unwrap();
        assert_eq!(resampler.rate(), rate);
        let mut stereo = tone_48k(1.0);
        // Opposite sides cancel: the mono mix is the mean of both.
        for frame in stereo.chunks_mut(2) {
            frame[1] = 0.0;
        }
        for chunk in stereo.chunks(480 * 2) {
            resampler.push(chunk);
        }
        let mut mono = Vec::new();
        while let Some(x) = resampler.pop() {
            mono.push(x);
        }
        let expected = rate as usize;
        assert!(
            mono.len() + expected / 20 > expected && mono.len() <= expected + expected / 50,
            "{rate} Hz: {} samples",
            mono.len()
        );
        let at = power(middle(&mono), f64::from(rate), 1000.0);
        assert!(at > 100.0 * power(middle(&mono), f64::from(rate), 1500.0));
        let level = common::rms(middle(&mono));
        assert!(
            (level - 0.177).abs() < 0.03,
            "{rate} Hz: RMS {level} (half of −6 dBFS)"
        );
        // A clear drops what waits, staged input included: the 180 frames
        // pushed after it make less than a step (480), so nothing comes out
        // but at 48 kHz, where each frame goes straight out.
        resampler.push(&stereo[..300 * 2]);
        resampler.clear();
        assert_eq!(resampler.pop(), None);
        resampler.push(&stereo[300 * 2..480 * 2]);
        let after = std::iter::from_fn(|| resampler.pop()).count();
        assert_eq!(after, if rate == 48_000 { 180 } else { 0 }, "{rate} Hz");
    }
}

#[test]
fn only_device_rates_from_8_to_384_khz_are_taken() {
    for rate in [8_000, 384_000] {
        assert!(MicResampler::new(rate).is_ok(), "{rate} Hz");
        assert!(MonitorResampler::new(rate, 2).is_ok(), "{rate} Hz");
    }
    for rate in [0, 7_999, 384_001] {
        assert!(MicResampler::new(rate).is_err(), "{rate} Hz");
        assert!(MonitorResampler::new(rate, 2).is_err(), "{rate} Hz");
    }
    assert!(MonitorResampler::new(48_000, 0).is_err(), "no channel");
}

/// The level error (ms) every 5 ms while a 500 ppm fast microphone feeds a
/// buffer kept by the controller, smoothly (no chunks), from its target.
fn step_response(seconds: u64) -> Vec<f64> {
    let mut controller = DriftController::new(TARGET_FRAMES);
    let dt = 0.005;
    // The controller reads the level as a chunk arrived: at its target.
    let mut level = TARGET_FRAMES - 48_000.0 * dt;
    let mut errors = Vec::new();
    for _ in 0..seconds * 200 {
        level += 48_000.0 * (1.0 + 500e-6) * dt;
        errors.push((level - TARGET_FRAMES) / 48.0);
        let correction = controller.update(level, dt);
        level -= 48_000.0 * (1.0 + correction) * dt;
    }
    errors
}

#[test]
fn a_drift_is_caught_up_within_4_ms_without_overshoot() {
    let errors = step_response(180);
    let (peak_at, peak) = errors
        .iter()
        .copied()
        .enumerate()
        .fold(
            (0, f64::MIN),
            |best, (i, e)| if e > best.1 { (i, e) } else { best },
        );
    assert!(peak > 2.0 && peak < 4.0, "peak of {peak} ms");
    let undershoot = errors[peak_at..].iter().copied().fold(f64::MAX, f64::min);
    assert!(
        undershoot > -0.1 * peak,
        "overshoot to {undershoot} ms after a peak of {peak} ms"
    );
    let last = *errors.last().unwrap();
    assert!(last.abs() < 0.3, "still {last} ms off after three minutes");
}

#[test]
fn the_level_is_smoothed_over_half_a_second() {
    let error = 48.0; // 1 ms
    let mut fresh = DriftController::new(TARGET_FRAMES);
    let immediate = fresh.update(TARGET_FRAMES + error, 0.01);
    let mut controller = DriftController::new(TARGET_FRAMES);
    controller.update(TARGET_FRAMES, 0.01);
    let mut correction = 0.0;
    for _ in 0..50 {
        correction = controller.update(TARGET_FRAMES + error, 0.01);
    }
    // Half a second after a step: 1 - 1/e of the way.
    let ratio = correction / immediate;
    assert!(
        (ratio - 0.632).abs() < 0.02,
        "{ratio} of the immediate answer"
    );
}
