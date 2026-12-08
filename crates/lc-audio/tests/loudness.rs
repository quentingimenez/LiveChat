//! Loudness of the user's voice (BS.1770) and block levels.
//!
//! Protects: a 1 kHz sine reads its textbook loudness at any rate; nothing
//! is estimated from silence or from less than 20 s of speech; the gates
//! leave the silences and the background noise between phrases out;
//! uncounted blocks never enter the window; the window forgets speech
//! older than about 3 minutes; a sound normalised by the server reaches
//! the microphone at `SOUND_MIC_LUFS`; `rms_dbfs` reads full scale as
//! 0 dBFS and nothing from silence.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{channel, fixture};
use lc_audio::decode::decode_file;
use lc_audio::levels::{rms_dbfs, LevelCell};
use lc_audio::loudness::{KWeighting, VoiceLoudness, SOUND_MIC_LUFS};
use lc_audio::stream::MicResampler;
use lc_audio::RATE;

/// Amplitude of a 1 kHz sine read at `lufs` (−23 LUFS at 0.1).
fn amplitude(lufs: f32) -> f32 {
    0.1 * 10f32.powf((lufs + 23.0) / 20.0)
}

/// `seconds` of a 1 kHz sine of peak `amplitude` at `rate`.
fn sine(rate: u32, amplitude: f32, seconds: f32) -> Vec<f32> {
    let frames = (rate as f32 * seconds).round() as usize;
    (0..frames)
        .map(|i| {
            let t = i as f64 / f64::from(rate);
            amplitude * (std::f64::consts::TAU * 1000.0 * t).sin() as f32
        })
        .collect()
}

/// Pushes `samples` in 10 ms pieces, the way the voice thread reads them.
fn push_all(meter: &mut VoiceLoudness, rate: u32, samples: &[f32], counted: bool) {
    for piece in samples.chunks((rate / 100) as usize) {
        meter.push(piece, counted);
    }
}

fn estimate_of(rate: u32, samples: &[f32]) -> Option<f32> {
    let mut meter = VoiceLoudness::new(rate);
    push_all(&mut meter, rate, samples, true);
    meter.estimate()
}

fn assert_near(value: f32, expected: f32, tolerance: f32, what: &str) {
    assert!(
        (value - expected).abs() <= tolerance,
        "{what}: {value} should be {expected} ± {tolerance}"
    );
}

#[test]
fn sine_1khz_at_minus_20_dbfs_peak_reads_minus_23_lufs() {
    let lufs = estimate_of(48_000, &sine(48_000, 0.1, 30.0)).expect("an estimate");
    assert_near(lufs, -23.0, 0.2, "1 kHz sine, peak 0.1, 48 kHz");
}

#[test]
fn same_reading_at_44100_and_48000() {
    let at_48 = estimate_of(48_000, &sine(48_000, 0.1, 30.0)).expect("48 kHz");
    let at_44 = estimate_of(44_100, &sine(44_100, 0.1, 30.0)).expect("44.1 kHz");
    assert!(
        (at_48 - at_44).abs() < 0.1,
        "44.1 kHz reads {at_44}, 48 kHz reads {at_48}"
    );
}

#[test]
fn k_weighting_lifts_the_highs_and_cuts_the_lows() {
    // Steady-state gain of the filter at a frequency, in dB.
    fn gain_db(rate: u32, frequency: f64) -> f64 {
        let mut filter = KWeighting::new(rate);
        let frames = rate as usize * 2;
        let mut sum = 0.0f64;
        let mut input = 0.0f64;
        for i in 0..frames {
            let x = (std::f64::consts::TAU * frequency * i as f64 / f64::from(rate)).sin();
            let y = f64::from(filter.process(x as f32));
            if i >= frames / 2 {
                sum += y * y;
                input += x * x;
            }
        }
        10.0 * (sum / input).log10()
    }
    for rate in [44_100, 48_000] {
        let high = gain_db(rate, 10_000.0);
        let low = gain_db(rate, 20.0);
        assert!((high - 4.0).abs() < 0.3, "{rate} Hz: +{high} dB at 10 kHz");
        assert!(low < -3.0, "{rate} Hz: {low} dB at 20 Hz");
    }
}

#[test]
fn silence_gives_no_estimate() {
    let mut meter = VoiceLoudness::new(48_000);
    push_all(&mut meter, 48_000, &vec![0.0; 48_000 * 30], true);
    assert_eq!(meter.estimate(), None);
    assert_eq!(meter.speech_seconds(), 0.0);
}

#[test]
fn less_than_20_s_of_speech_gives_none() {
    assert_eq!(estimate_of(48_000, &sine(48_000, 0.1, 19.0)), None);
    let lufs = estimate_of(48_000, &sine(48_000, 0.1, 21.0)).expect("21 s is enough");
    assert_near(lufs, -23.0, 0.2, "21 s of sine");
}

#[test]
fn silences_between_phrases_do_not_lower_the_estimate() {
    let continuous = estimate_of(48_000, &sine(48_000, 0.1, 30.0)).expect("continuous");
    // 30 s of sine in phrases of 6 s, each followed by 6 s of silence.
    let phrase = sine(48_000, 0.1, 6.0);
    let pause = vec![0.0; phrase.len()];
    let mut meter = VoiceLoudness::new(48_000);
    for _ in 0..5 {
        push_all(&mut meter, 48_000, &phrase, true);
        push_all(&mut meter, 48_000, &pause, true);
    }
    let chopped = meter.estimate().expect("chopped");
    assert_near(chopped, continuous, 0.3, "sine chopped by silences");
    // The silences are not speech.
    let speech = meter.speech_seconds();
    assert!(
        (30.0..34.0).contains(&speech),
        "{speech} s of speech in 30 s of phrases"
    );
}

#[test]
fn background_noise_between_phrases_is_left_out() {
    let continuous = estimate_of(48_000, &sine(48_000, 0.1, 30.0)).expect("continuous");
    // White noise around −50 LUFS: above the absolute gate, far below the
    // voice.
    let mut seed = 0x2545_f491_u32;
    let noise: Vec<f32> = (0..48_000 * 6)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed as f32 / u32::MAX as f32 - 0.5) * 0.01
        })
        .collect();
    let phrase = sine(48_000, 0.1, 6.0);
    let mut meter = VoiceLoudness::new(48_000);
    for _ in 0..5 {
        push_all(&mut meter, 48_000, &phrase, true);
        push_all(&mut meter, 48_000, &noise, true);
    }
    // The noise is in the window, but not in the estimate.
    assert!(meter.speech_seconds() > 55.0);
    let lufs = meter.estimate().expect("an estimate");
    assert_near(lufs, continuous, 0.3, "phrases with background noise");
}

#[test]
fn uncounted_blocks_are_left_out() {
    let mut meter = VoiceLoudness::new(48_000);
    push_all(
        &mut meter,
        48_000,
        &sine(48_000, amplitude(-23.0), 30.0),
        true,
    );
    push_all(
        &mut meter,
        48_000,
        &sine(48_000, amplitude(-13.0), 30.0),
        false,
    );
    let lufs = meter.estimate().expect("an estimate");
    assert_near(lufs, -23.0, 0.2, "after 30 s of louder uncounted blocks");
    assert!(meter.speech_seconds() < 30.0);
}

#[test]
fn the_window_forgets_speech_older_than_180_s() {
    let mut meter = VoiceLoudness::new(48_000);
    push_all(
        &mut meter,
        48_000,
        &sine(48_000, amplitude(-30.0), 200.0),
        true,
    );
    push_all(
        &mut meter,
        48_000,
        &sine(48_000, amplitude(-20.0), 200.0),
        true,
    );
    let lufs = meter.estimate().expect("an estimate");
    assert_near(lufs, -20.0, 0.3, "200 s at −30 then 200 s at −20");
    assert_near(meter.speech_seconds(), 180.0, 0.01, "speech in the window");
}

#[test]
fn normalized_fixture_reaches_the_mic_at_sound_mic_lufs() {
    // A mono MP3 made the way the server makes media, decoded like a board
    // sound (48 kHz stereo, both sides equal).
    let clip = decode_file(&fixture("tone-440-mono-44k1.mp3")).expect("fixture decodes");
    const LOOPS: usize = 30;

    // The server's loudnorm measures the file's one channel: normalise it
    // to −18 LUFS the same way.
    let mono = channel(clip.samples(), 0);
    let mut file = VoiceLoudness::new(RATE);
    for _ in 0..LOOPS {
        file.push(&mono, true);
    }
    let file_lufs = file.estimate().expect("the file's loudness");
    let gain = 10f32.powf((-18.0 - file_lufs) / 20.0);
    let normalized: Vec<f32> = clip.samples().iter().map(|&x| x * gain).collect();

    // The engine's path to the ring: the stereo mix through `MicResampler`
    // at the ring's rate (48 kHz), mono out.
    let mut mic = MicResampler::new(RATE).expect("48 kHz ring");
    let mut meter = VoiceLoudness::new(RATE);
    let mut out = Vec::new();
    for _ in 0..LOOPS {
        mic.push(&normalized);
        out.clear();
        while let Some(sample) = mic.pop() {
            out.push(sample);
        }
        meter.push(&out, true);
    }
    let lufs = meter.estimate().expect("the mic's loudness");
    assert_near(lufs, SOUND_MIC_LUFS, 0.5, "normalised sound in the mic");
}

#[test]
fn full_scale_square_reads_0_dbfs() {
    let square: Vec<f32> = (0..4800)
        .map(|i| if (i / 24) % 2 == 0 { 1.0 } else { -1.0 })
        .collect();
    let level = rms_dbfs(&square).expect("a level");
    assert_near(level, 0.0, 0.01, "full-scale square");
}

#[test]
fn rms_dbfs_of_empty_and_silence_is_none() {
    assert_eq!(rms_dbfs(&[]), None);
    assert_eq!(rms_dbfs(&[0.0; 480]), None);
    // Just under −90 dBFS is silence too, just over is a level.
    assert_eq!(rms_dbfs(&[3.0e-5; 480]), None);
    assert!(rms_dbfs(&[3.3e-5; 480]).is_some());
}

#[test]
fn level_cell_starts_empty() {
    assert_eq!(LevelCell::default().load(), None);
    let cell = LevelCell::default();
    cell.store(Some(-12.5));
    assert_eq!(cell.load(), Some(-12.5));
    cell.store(None);
    assert_eq!(cell.load(), None);
}
