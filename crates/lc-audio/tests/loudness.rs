//! Loudness of the user's voice (BS.1770) and block levels.
//!
//! Protects: a 1 kHz sine reads its textbook loudness at any rate; nothing
//! is estimated from silence, from a signal under the −70 LUFS absolute gate
//! or from less than 20 s of speech; the microphone's noise alone (−65 to
//! −50 LUFS) is never learned, nor a steady noise that starts after a quiet
//! stretch, nor a noise whose level moves from block to block (around −38
//! LUFS, or between −52 and −44), nor typing in bursts, nor a whisper, while
//! a voice heard 10 % of the time over such a noise is learned at its own
//! loudness, and an open silent microphone leaves the estimate alone; the
//! noise floor is the third quietest block of the last 10 s; a
//! phrase is learned only once a pause ends it, up to 15 s, and a new
//! stream drops the phrase it cut, with its rest until a pause (a gap in a
//! pause cuts nothing), while a sound of the board neither ends nor drops
//! one; speech is learned at its own loudness over noise, sparse
//! (5 %) or quiet (−45 LUFS), and once a steady noise was dropped; the
//! gates leave the silences and the background noise between phrases out;
//! uncounted blocks never enter the window; the window forgets speech
//! older than about 3 minutes; the integrated loudness of a whole signal
//! needs no minimum; a sound normalised by the server reaches the
//! microphone 3 dB lower when it was stereo than when it was mono, near
//! `SOUND_MIC_LUFS`, exactly as `MicResampler` sends it; a sound measured
//! as it streams (`SoundLoudness`) reads exactly the `mic_loudness` of the
//! same sound, cut as the stream cuts it, needs a whole 400 ms block and
//! reads nothing from silence; `rms_dbfs` reads full scale as 0 dBFS and
//! nothing from silence.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::Cursor;

use common::{channel, fixture, voice};
use lc_audio::decode::{decode_bytes, decode_file, decode_stream, Clip, Flow};
use lc_audio::levels::{rms_dbfs, LevelCell};
use lc_audio::loudness::{
    integrated_lufs, mic_loudness, KWeighting, NoiseFloor, SoundLoudness, VoiceLoudness,
    SOUND_MIC_LUFS,
};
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

/// `seconds` of the same sine spoken: phrases of at most 10 s, each followed
/// by a 0.5 s pause (silence), since a phrase is learned only once a pause
/// ends it. The few blocks across a phrase's edge read it a little low.
fn talk(rate: u32, amplitude: f32, seconds: f32) -> Vec<f32> {
    let tone = sine(rate, amplitude, seconds);
    let phrase = rate as usize * 10;
    let pause = rate as usize / 2;
    let mut spoken = Vec::with_capacity(tone.len() + (tone.len() / phrase + 1) * pause);
    for words in tone.chunks(phrase) {
        spoken.extend_from_slice(words);
        spoken.extend(std::iter::repeat_n(0.0, pause));
    }
    spoken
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
    let lufs = estimate_of(48_000, &talk(48_000, 0.1, 30.0)).expect("an estimate");
    assert_near(lufs, -23.0, 0.2, "1 kHz sine, peak 0.1, 48 kHz");
}

#[test]
fn same_reading_at_44100_and_48000() {
    let at_48 = estimate_of(48_000, &talk(48_000, 0.1, 30.0)).expect("48 kHz");
    let at_44 = estimate_of(44_100, &talk(44_100, 0.1, 30.0)).expect("44.1 kHz");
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
        // The ~38 Hz high-pass (Q 0.5) is about −13 dB at 20 Hz.
        assert!(
            (-14.5..-10.0).contains(&low),
            "{rate} Hz: {low} dB at 20 Hz"
        );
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
fn a_signal_below_the_absolute_gate_gives_no_reading() {
    // Not silence: a 1 kHz sine near −103 LUFS, every block under −70.
    let faint = sine(48_000, 1e-5, 30.0);
    assert!(faint.iter().any(|&x| x != 0.0));
    assert_eq!(integrated_lufs(&faint, 48_000), None);
    assert_eq!(estimate_of(48_000, &faint), None);
    let mut meter = VoiceLoudness::new(48_000);
    push_all(&mut meter, 48_000, &faint, true);
    assert_eq!(
        meter.speech_seconds(),
        0.0,
        "faint blocks counted as speech"
    );
    // Just above the gate, the same tone is read.
    let lufs = integrated_lufs(&sine(48_000, amplitude(-68.0), 30.0), 48_000)
        .expect("−68 LUFS is above the gate");
    assert_near(lufs, -68.0, 0.2, "sine at −68 LUFS");
}

#[test]
fn less_than_20_s_of_speech_gives_none() {
    assert_eq!(estimate_of(48_000, &talk(48_000, 0.1, 19.0)), None);
    let lufs = estimate_of(48_000, &talk(48_000, 0.1, 21.0)).expect("21 s is enough");
    assert_near(lufs, -23.0, 0.2, "21 s of sine");
}

/// A meter whose window holds exactly `blocks` blocks of speech (a hop
/// each): phrases of a 1 kHz sine at −23 LUFS, each between two pauses
/// (the first block comes once 400 ms were heard: the leading pause gives
/// the first phrase the edge blocks the others get).
fn spoken_blocks(blocks: usize) -> VoiceLoudness {
    let rate = 48_000;
    let pause = rate as usize / 2;
    let phrase = |hops: usize| {
        let mut spoken = vec![0.0; pause];
        spoken.extend(sine(rate, 0.1, hops as f32 / 10.0));
        spoken.extend(std::iter::repeat_n(0.0, pause));
        spoken
    };
    let count = |meter: &VoiceLoudness| (meter.speech_seconds() * 10.0).round() as usize;
    // A phrase brings its hops and the blocks across its edges.
    let mut probe = VoiceLoudness::new(rate);
    push_all(&mut probe, rate, &phrase(10), true);
    let edges = count(&probe) - 10;
    let mut meter = VoiceLoudness::new(rate);
    while blocks - count(&meter) >= (10 + edges) + (1 + edges) {
        push_all(&mut meter, rate, &phrase(10), true);
    }
    let last = blocks - count(&meter) - edges;
    push_all(&mut meter, rate, &phrase(last), true);
    assert_eq!(count(&meter), blocks, "the phrases did not add up");
    meter
}

#[test]
fn the_estimate_comes_with_the_200th_block_of_speech() {
    // 20 s of speech is 200 blocks: the estimate comes with the 200th, not
    // one later.
    assert_eq!(spoken_blocks(199).estimate(), None);
    let enough = spoken_blocks(200);
    assert_eq!(enough.speech_seconds(), 20.0);
    assert!(enough.estimate().is_some(), "none after 20 s of speech");
}

#[test]
fn silences_between_phrases_do_not_lower_the_estimate() {
    let continuous = integrated_lufs(&sine(48_000, 0.1, 30.0), 48_000).expect("continuous");
    // 30 s of sine in phrases of 6 s, each followed by 6 s of silence. Six
    // seconds keep the few 400 ms blocks that straddle a phrase's edge (part
    // tone, part silence) a small share of the blocks, and five phrases give
    // 30 s of speech, past the 20 s minimum.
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
    let continuous = integrated_lufs(&sine(48_000, 0.1, 30.0), 48_000).expect("continuous");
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
    // The noise is not speech: it stays out of the window, and so out of
    // the estimate (as in `silences_between_phrases_do_not_lower_the_estimate`).
    let speech = meter.speech_seconds();
    assert!(
        (30.0..34.0).contains(&speech),
        "{speech} s of speech in 30 s of phrases"
    );
    let lufs = meter.estimate().expect("an estimate");
    assert_near(lufs, continuous, 0.3, "phrases with background noise");
}

/// `seconds` of white noise at `rate` that reads `lufs` (measured, then
/// scaled), from `seed`.
fn noise(rate: u32, lufs: f32, seconds: f32, seed: u32) -> Vec<f32> {
    let mut seed = seed;
    let frames = (rate as f32 * seconds).round() as usize;
    let raw: Vec<f32> = (0..frames)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed as f32 / u32::MAX as f32 - 0.5
        })
        .collect();
    let measured = integrated_lufs(&raw, rate).expect("noise is loud enough to read");
    let gain = 10f32.powf((lufs - measured) / 20.0);
    raw.iter().map(|&x| x * gain).collect()
}

/// `phrase` over `noise`, sample by sample (the noise as long as the phrase).
fn over(phrase: &[f32], noise: &[f32]) -> Vec<f32> {
    phrase.iter().zip(noise).map(|(&a, &b)| a + b).collect()
}

/// Pushes `periods` periods of `period_s` seconds, each a `phrase_s` second
/// phrase of 1 kHz sine at `speech` LUFS over noise at `noise_lufs`, then
/// that noise alone; `seed` picks other noise.
fn phrases_over_noise(
    meter: &mut VoiceLoudness,
    speech: f32,
    noise_lufs: f32,
    phrase_s: f32,
    period_s: f32,
    periods: u32,
    seed: u32,
) {
    for period in 0..periods {
        let hiss = noise(
            48_000,
            noise_lufs,
            period_s,
            0x9e37_79b9 ^ (period + seed * 1_000),
        );
        let phrase = sine(48_000, amplitude(speech), phrase_s);
        let (under, rest) = hiss.split_at(phrase.len());
        push_all(meter, 48_000, &over(&phrase, under), true);
        push_all(meter, 48_000, rest, true);
    }
}

#[test]
fn the_microphones_noise_alone_is_never_learned_as_the_voice() {
    // An open microphone nobody speaks into (the settings page read in
    // silence, push-to-talk idle): its noise sits between −65 and −50 LUFS,
    // above the −70 absolute gate.
    for lufs in [-65.0, -55.0, -50.0] {
        let mut meter = VoiceLoudness::new(48_000);
        push_all(&mut meter, 48_000, &noise(48_000, lufs, 60.0, 7), true);
        assert_eq!(meter.estimate(), None, "60 s of noise at {lufs} LUFS");
        assert_eq!(
            meter.speech_seconds(),
            0.0,
            "noise at {lufs} LUFS counted as speech"
        );
    }
}

#[test]
fn sparse_speech_over_noise_is_learned_at_its_own_loudness() {
    // 5 % of speech: a 3 s phrase a minute, over −55 LUFS of noise. The
    // relative gate alone would let the noise in under 9 % of speech and
    // read the voice about 12 dB low when it is 20 dB over the noise.
    for speech in [-25.0, -35.0] {
        let mut meter = VoiceLoudness::new(48_000);
        phrases_over_noise(&mut meter, speech, -55.0, 3.0, 60.0, 8, 0);
        let lufs = meter.estimate().expect("8 phrases of 3 s are enough");
        assert_near(lufs, speech, 1.0, "5 % of speech over −55 LUFS of noise");
    }
}

#[test]
fn a_quiet_speaker_over_a_quiet_microphone_is_learned() {
    // −45 LUFS of speech over −75 LUFS of noise, half the time.
    let mut meter = VoiceLoudness::new(48_000);
    phrases_over_noise(&mut meter, -45.0, -75.0, 3.0, 6.0, 10, 0);
    let lufs = meter.estimate().expect("30 s of speech");
    assert_near(lufs, -45.0, 1.0, "a quiet speaker");
}

#[test]
fn a_quiet_speaker_with_normal_pauses_is_learned() {
    // −45 LUFS of speech over −75 LUFS of noise, phrases of 2 to 8 s with
    // pauses of 0.5 to 1 s.
    let mut meter = VoiceLoudness::new(48_000);
    let turns = [
        (2.0, 0.5),
        (8.0, 0.7),
        (5.0, 1.0),
        (3.0, 0.5),
        (7.0, 0.6),
        (4.0, 0.8),
        (6.0, 0.5),
    ];
    for (turn, (phrase_s, pause_s)) in (0u32..).zip(turns) {
        phrases_over_noise(
            &mut meter,
            -45.0,
            -75.0,
            phrase_s,
            phrase_s + pause_s,
            1,
            turn,
        );
    }
    let lufs = meter.estimate().expect("35 s of speech");
    assert_near(lufs, -45.0, 1.0, "a quiet speaker with short pauses");
}

#[test]
fn a_quiet_speaker_who_pauses_briefly_is_learned() {
    // Phrases of 7 s with pauses of 0.7 s: four quiet blocks in each pause,
    // about five in any 10 s, enough to hold the floor down.
    let mut meter = VoiceLoudness::new(48_000);
    phrases_over_noise(&mut meter, -45.0, -75.0, 7.0, 7.7, 8, 0);
    let lufs = meter.estimate().expect("56 s of speech");
    assert_near(lufs, -45.0, 1.0, "a quiet speaker with brief pauses");
}

#[test]
fn a_steady_noise_that_starts_after_a_quiet_stretch_is_never_learned() {
    // A fan, an air conditioner or a game that starts after a quiet moment:
    // no pause ever ends it, so none of it is a phrase.
    for lufs in [-55.0, -47.0, -45.0] {
        let mut meter = VoiceLoudness::new(48_000);
        push_all(&mut meter, 48_000, &noise(48_000, -75.0, 10.0, 11), true);
        push_all(&mut meter, 48_000, &noise(48_000, lufs, 60.0, 13), true);
        assert_eq!(meter.estimate(), None, "60 s of noise at {lufs} LUFS");
        assert_eq!(
            meter.speech_seconds(),
            0.0,
            "noise at {lufs} LUFS counted as speech"
        );
    }
}

#[test]
fn speech_is_learned_once_a_steady_noise_was_dropped() {
    // The fan of the test above keeps going, and the user speaks over it.
    let mut meter = VoiceLoudness::new(48_000);
    push_all(&mut meter, 48_000, &noise(48_000, -75.0, 10.0, 11), true);
    push_all(&mut meter, 48_000, &noise(48_000, -47.0, 60.0, 13), true);
    phrases_over_noise(&mut meter, -25.0, -47.0, 3.0, 6.0, 10, 0);
    let lufs = meter.estimate().expect("30 s of speech over the fan");
    assert_near(lufs, -25.0, 1.0, "speech over a steady noise");
    // The fan stops, and the user speaks in a quiet room.
    let mut meter = VoiceLoudness::new(48_000);
    push_all(&mut meter, 48_000, &noise(48_000, -75.0, 10.0, 11), true);
    push_all(&mut meter, 48_000, &noise(48_000, -47.0, 60.0, 13), true);
    phrases_over_noise(&mut meter, -35.0, -75.0, 3.0, 6.0, 10, 0);
    let lufs = meter.estimate().expect("30 s of speech after the fan");
    assert_near(lufs, -35.0, 1.0, "speech after a steady noise");
}

/// `seconds` of white noise at `rate` whose level jumps every 400 ms (a
/// block) to a value drawn evenly from `low..=high` LUFS, the way a TV, a
/// street or an irregular ventilation moves; `seed` picks other noise.
fn fluctuating_noise(rate: u32, low: f32, high: f32, seconds: f32, seed: u32) -> Vec<f32> {
    let unit = noise(rate, -40.0, seconds, seed);
    let segment = (rate as f32 * 0.4).round() as usize;
    let mut draw = seed ^ 0x5bd1_e995;
    unit.chunks(segment)
        .flat_map(|piece| {
            draw = draw.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let lufs = low + (high - low) * (draw as f32 / u32::MAX as f32);
            let gain = 10f32.powf((lufs + 40.0) / 20.0);
            piece.iter().map(move |&x| x * gain)
        })
        .collect()
}

#[test]
fn a_noise_that_fluctuates_around_minus_38_is_never_learned() {
    // −38 ±3 LUFS: its loud blocks pass the −40 LUFS a level rule reaches
    // with the floor at its −50 cap, its quiet ones end them like pauses.
    for seed in [1, 2, 3] {
        let mut meter = VoiceLoudness::new(48_000);
        let din = fluctuating_noise(48_000, -41.0, -35.0, 60.0, seed);
        push_all(&mut meter, 48_000, &din, true);
        assert_eq!(meter.estimate(), None, "60 s of −38 ±3 LUFS (seed {seed})");
        assert_eq!(
            meter.speech_seconds(),
            0.0,
            "−38 ±3 LUFS taken for speech (seed {seed})"
        );
    }
}

#[test]
fn a_noise_that_fluctuates_between_minus_52_and_minus_44_is_never_learned() {
    // Lower down, the floor follows the quiet blocks and the loud ones
    // stand 10 dB over it now and then.
    for (low, high) in [(-52.0, -44.0), (-50.0, -44.0), (-52.0, -46.0)] {
        let mut meter = VoiceLoudness::new(48_000);
        push_all(&mut meter, 48_000, &noise(48_000, -75.0, 5.0, 21), true);
        let din = fluctuating_noise(48_000, low, high, 60.0, 22);
        push_all(&mut meter, 48_000, &din, true);
        assert_eq!(
            meter.speech_seconds(),
            0.0,
            "noise between {low} and {high} LUFS taken for speech"
        );
        assert_eq!(meter.estimate(), None);
    }
}

/// `samples` at `rate` scaled to read `lufs`.
fn at_lufs(rate: u32, samples: &[f32], lufs: f32) -> Vec<f32> {
    let measured = integrated_lufs(samples, rate).expect("loud enough to read");
    let gain = 10f32.powf((lufs - measured) / 20.0);
    samples.iter().map(|&x| x * gain).collect()
}

#[test]
fn sparse_speech_over_a_fluctuating_noise_is_learned_at_its_own_loudness() {
    // 3 s of a voice every 30 s over a TV or a street at −38 ±3 LUFS. The
    // noise's blocks that stand out would outnumber the voice's and pull
    // the estimate several dB down.
    let rate = 48_000;
    let mut meter = VoiceLoudness::new(rate);
    for period in 0..10 {
        let pitch = 110.0 + 15.0 * f64::from(period);
        let words = at_lufs(rate, &voice(rate, Some(pitch), 3.0, period), -25.0);
        let din = fluctuating_noise(rate, -41.0, -35.0, 30.0, 40 + period);
        let (under, rest) = din.split_at(words.len());
        push_all(&mut meter, rate, &over(&words, under), true);
        push_all(&mut meter, rate, rest, true);
    }
    let lufs = meter.estimate().expect("30 s of speech");
    assert_near(
        lufs,
        -25.0,
        1.0,
        "a voice 10 % of the time over −38 ±3 LUFS",
    );
    let speech = meter.speech_seconds();
    assert!(
        (28.0..=34.0).contains(&speech),
        "{speech} s of speech in 30 s of phrases"
    );
}

#[test]
fn a_whisper_is_not_learned_but_the_same_words_spoken_are() {
    // A whisper has no pitch: it is breath, which says nothing of how loud
    // the user speaks (a choice). Spoken aloud, the same phrases are voice.
    let rate = 48_000;
    let phrases = |pitch: Option<f64>| {
        let mut meter = VoiceLoudness::new(rate);
        for phrase in 0..10 {
            let words = at_lufs(rate, &voice(rate, pitch, 3.0, phrase), -35.0);
            let room = noise(rate, -75.0, 4.0, 60 + phrase);
            let (under, rest) = room.split_at(words.len());
            push_all(&mut meter, rate, &over(&words, under), true);
            push_all(&mut meter, rate, rest, true);
        }
        meter
    };
    let whispered = phrases(None);
    assert_eq!(whispered.speech_seconds(), 0.0, "a whisper learned");
    assert_eq!(whispered.estimate(), None);
    let spoken = phrases(Some(140.0));
    let lufs = spoken.estimate().expect("30 s of speech");
    assert_near(lufs, -35.0, 1.0, "the same phrases spoken");
}

/// `seconds` of typing at `rate`: clicks of 10 ms (a decaying hiss) 60 to
/// 180 ms apart; `seed` picks them.
fn typing(rate: u32, seconds: f32, seed: u32) -> Vec<f32> {
    let mut seed = seed;
    let mut random = move || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        seed as f32 / u32::MAX as f32
    };
    let frames = (rate as f32 * seconds).round() as usize;
    let click = rate as usize / 100;
    let mut out = vec![0.0f32; frames];
    let mut at = 0;
    while at < frames {
        for (i, sample) in out[at..].iter_mut().take(click).enumerate() {
            let decay = (-(i as f32) / (click as f32 / 4.0)).exp();
            *sample = (random() - 0.5) * decay;
        }
        at += (rate as f32 * (0.06 + 0.12 * random())) as usize;
    }
    out
}

#[test]
fn typing_in_bursts_is_never_learned() {
    // 2 s of typing then 1 s of quiet, for a minute: each burst stands
    // 40 dB over the room and is short enough to end like a phrase.
    let rate = 48_000;
    let mut meter = VoiceLoudness::new(rate);
    for burst in 0..20 {
        let keys = at_lufs(rate, &typing(rate, 2.0, burst), -35.0);
        let room = noise(rate, -75.0, 3.0, 80 + burst);
        let (under, rest) = room.split_at(keys.len());
        push_all(&mut meter, rate, &over(&keys, under), true);
        push_all(&mut meter, rate, rest, true);
    }
    assert_eq!(meter.speech_seconds(), 0.0, "typing taken for speech");
    assert_eq!(meter.estimate(), None);
}

#[test]
fn the_floor_is_the_third_quietest_block_of_the_last_10_s() {
    // Three quiet blocks among the last 100 hold the floor at their level;
    // once one leaves the 10 s, the floor starts rising (0.1 dB a block).
    let mut floor = NoiseFloor::new();
    for _ in 0..3 {
        floor.push(-65.0);
    }
    for _ in 0..97 {
        floor.push(-45.0);
    }
    assert_eq!(floor.floor(), Some(-65.0), "three quiet blocks in 10 s");
    floor.push(-45.0);
    let risen = floor.floor().expect("a floor");
    assert!(
        (risen - -64.9).abs() < 1e-9,
        "two quiet blocks in 10 s: {risen}"
    );
}

#[test]
fn a_phrase_is_learned_only_once_a_pause_ends_it() {
    let mut meter = VoiceLoudness::new(48_000);
    push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
    push_all(&mut meter, 48_000, &sine(48_000, 0.1, 10.0), true);
    assert_eq!(meter.speech_seconds(), 0.0, "learned before a pause");
    push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
    // 100 hops of tone are in 103 blocks: 3 cross each edge of the phrase.
    assert_near(meter.speech_seconds(), 10.3, 0.01, "the phrase, once ended");
}

#[test]
fn the_longest_phrase_learned_is_15_s() {
    // 147 hops of tone are in 150 blocks, 148 in 151.
    for (seconds, learned) in [(14.7, 15.0), (14.8, 0.0)] {
        let mut meter = VoiceLoudness::new(48_000);
        push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
        push_all(&mut meter, 48_000, &sine(48_000, 0.1, seconds), true);
        push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
        assert_near(
            meter.speech_seconds(),
            learned,
            0.01,
            &format!("a phrase of {seconds} s"),
        );
    }
}

#[test]
fn a_new_stream_drops_the_phrase_it_cut() {
    let mut meter = VoiceLoudness::new(48_000);
    push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
    push_all(&mut meter, 48_000, &sine(48_000, 0.1, 10.0), true);
    meter.set_rate(48_000);
    push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
    assert_eq!(meter.speech_seconds(), 0.0, "a phrase whose end was lost");
    // The next phrase is learned alone: the 23 blocks over its 2 s.
    push_all(&mut meter, 48_000, &sine(48_000, 0.1, 2.0), true);
    push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
    assert_near(
        meter.speech_seconds(),
        2.3,
        0.01,
        "the phrase after the gap",
    );
    // A gap during a pause cuts nothing: a phrase from the first block after
    // it is learned (its 20 blocks).
    meter.set_rate(48_000);
    push_all(&mut meter, 48_000, &sine(48_000, 0.1, 2.0), true);
    push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
    assert_near(
        meter.speech_seconds(),
        4.3,
        0.01,
        "a phrase right after a gap in a pause",
    );
}

#[test]
fn the_rest_of_a_phrase_heard_after_a_gap_is_dropped_too() {
    // Samples lost in the middle of a phrase: what follows the gap has no
    // start, so it is dropped until a pause.
    let mut meter = VoiceLoudness::new(48_000);
    push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
    push_all(&mut meter, 48_000, &sine(48_000, 0.1, 5.0), true);
    meter.set_rate(48_000);
    push_all(&mut meter, 48_000, &sine(48_000, 0.1, 5.0), true);
    push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
    assert_eq!(meter.speech_seconds(), 0.0, "the rest of a cut phrase");
    // Nor does a gap give a steady noise a new 15 s: the fan of
    // `a_steady_noise_that_starts_after_a_quiet_stretch_is_never_learned`,
    // louder, with samples lost after 20 s.
    let mut meter = VoiceLoudness::new(48_000);
    push_all(&mut meter, 48_000, &noise(48_000, -75.0, 10.0, 11), true);
    push_all(&mut meter, 48_000, &noise(48_000, -35.0, 20.0, 13), true);
    meter.set_rate(48_000);
    push_all(&mut meter, 48_000, &noise(48_000, -35.0, 10.0, 14), true);
    push_all(&mut meter, 48_000, &noise(48_000, -75.0, 2.0, 15), true);
    assert_eq!(meter.speech_seconds(), 0.0, "the noise after the gap");
}

#[test]
fn a_sound_over_a_phrase_neither_ends_nor_drops_it() {
    // A sound of the board starts in the middle of a phrase (its blocks are
    // not counted), the voice goes on after it, then pauses.
    let mut meter = VoiceLoudness::new(48_000);
    push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
    push_all(&mut meter, 48_000, &sine(48_000, 0.1, 5.0), true);
    push_all(&mut meter, 48_000, &vec![0.0; 48_000 * 5], false);
    push_all(&mut meter, 48_000, &sine(48_000, 0.1, 5.0), true);
    assert_eq!(meter.speech_seconds(), 0.0, "the sound ended the phrase");
    push_all(&mut meter, 48_000, &vec![0.0; 48_000], true);
    // The blocks made only of counted samples: 50 in the first part (none
    // across the sound's edges), 47 + 3 in the second.
    assert_near(meter.speech_seconds(), 10.0, 0.01, "the whole phrase");
}

#[test]
fn an_open_silent_microphone_leaves_the_estimate_alone() {
    let mut meter = VoiceLoudness::new(48_000);
    phrases_over_noise(&mut meter, -30.0, -50.0, 3.0, 6.0, 10, 0);
    let learned = meter.estimate().expect("30 s of speech");
    let speech = meter.speech_seconds();
    // 20 s with the microphone open and nobody speaking.
    push_all(&mut meter, 48_000, &noise(48_000, -50.0, 20.0, 3), true);
    assert_eq!(meter.estimate(), Some(learned), "the silence moved it");
    assert_eq!(meter.speech_seconds(), speech, "the silence was learned");
}

#[test]
fn uncounted_blocks_are_left_out() {
    let mut meter = VoiceLoudness::new(48_000);
    push_all(
        &mut meter,
        48_000,
        &talk(48_000, amplitude(-23.0), 30.0),
        true,
    );
    let learned = meter.speech_seconds();
    push_all(
        &mut meter,
        48_000,
        &talk(48_000, amplitude(-13.0), 30.0),
        false,
    );
    let lufs = meter.estimate().expect("an estimate");
    assert_near(lufs, -23.0, 0.2, "after 30 s of louder uncounted blocks");
    assert_eq!(meter.speech_seconds(), learned, "uncounted blocks learned");
}

#[test]
fn the_window_forgets_speech_older_than_180_s() {
    let mut meter = VoiceLoudness::new(48_000);
    push_all(
        &mut meter,
        48_000,
        &talk(48_000, amplitude(-30.0), 200.0),
        true,
    );
    push_all(
        &mut meter,
        48_000,
        &talk(48_000, amplitude(-20.0), 200.0),
        true,
    );
    let lufs = meter.estimate().expect("an estimate");
    assert_near(lufs, -20.0, 0.3, "200 s at −30 then 200 s at −20");
    assert_near(meter.speech_seconds(), 180.0, 0.01, "speech in the window");
}

#[test]
fn a_new_rate_keeps_the_window_and_filters_at_that_rate() {
    let mut meter = VoiceLoudness::new(48_000);
    push_all(
        &mut meter,
        48_000,
        &talk(48_000, amplitude(-30.0), 30.0),
        true,
    );
    let learned = meter.speech_seconds();
    meter.set_rate(16_000);
    // What was learned at 48 kHz stays.
    assert_eq!(meter.speech_seconds(), learned);
    assert_near(
        meter.estimate().expect("kept"),
        -30.0,
        0.3,
        "after set_rate",
    );
    // The filter and the blocks now follow 16 kHz: the same tone reads the
    // same loudness, and 200 s of it replace the window.
    push_all(
        &mut meter,
        16_000,
        &talk(16_000, amplitude(-20.0), 200.0),
        true,
    );
    let lufs = meter.estimate().expect("an estimate");
    assert_near(lufs, -20.0, 0.3, "200 s at −20 at 16 kHz");
    assert_near(meter.speech_seconds(), 180.0, 0.01, "one block per 100 ms");
}

#[test]
fn integrated_lufs_of_a_1khz_sine_reads_minus_23() {
    let lufs = integrated_lufs(&sine(48_000, 0.1, 30.0), 48_000).expect("a reading");
    assert_near(lufs, -23.0, 0.2, "30 s of 1 kHz sine, peak 0.1");
    // No 20 s minimum: one second is enough.
    let short = integrated_lufs(&sine(44_100, 0.1, 1.0), 44_100).expect("1 s");
    assert_near(short, -23.0, 0.2, "1 s at 44.1 kHz");
}

#[test]
fn integrated_lufs_of_silence_is_none() {
    assert_eq!(integrated_lufs(&[], 48_000), None);
    assert_eq!(integrated_lufs(&vec![0.0; 48_000 * 5], 48_000), None);
}

/// The mono fixture, made the way the server makes media, decoded like a
/// board sound: 48 kHz stereo, both sides equal.
fn tone_clip() -> Clip {
    decode_file(&fixture("tone-440-mono-44k1.mp3")).expect("fixture decodes")
}

/// `clip` times `gain` in dB.
fn scaled(clip: &Clip, gain_db: f32) -> Clip {
    let gain = 10f32.powf(gain_db / 20.0);
    Clip::from_stereo(clip.samples().iter().map(|&x| x * gain).collect())
}

#[test]
fn mono_sound_normalised_to_minus_18_reaches_the_mic_at_minus_18() {
    let clip = tone_clip();
    // `loudnorm` reads a mono file on its one channel.
    let file = integrated_lufs(&channel(clip.samples(), 0), RATE).expect("the file");
    let normalized = scaled(&clip, -18.0 - file);
    let lufs = mic_loudness(&normalized).expect("the mic's loudness");
    assert_near(lufs, -18.0, 0.5, "normalised mono sound in the mic");
}

#[test]
fn correlated_stereo_normalised_to_minus_18_reaches_the_mic_near_sound_mic_lufs() {
    let clip = tone_clip();
    // A stereo file is read on both channels: each block's power is the sum
    // of the two sides', twice one side's when they are equal.
    let side = integrated_lufs(&channel(clip.samples(), 0), RATE).expect("one side");
    let stereo = side + 10.0 * 2f32.log10();
    let normalized = scaled(&clip, -18.0 - stereo);
    let lufs = mic_loudness(&normalized).expect("the mic's loudness");
    assert_near(lufs, -21.0, 0.5, "normalised stereo sound in the mic");
    assert_near(lufs, SOUND_MIC_LUFS, 0.5, "the fallback");
}

#[test]
fn mic_loudness_is_what_the_mic_resampler_sends() {
    // Left and right differ, so the downmix matters.
    let clip = decode_file(&fixture("tone-440L-1000R-48k.m4a")).expect("fixture decodes");
    let mut mic = MicResampler::new(RATE).expect("48 kHz ring");
    mic.push(clip.samples());
    let mut sent = Vec::new();
    while let Some(sample) = mic.pop() {
        sent.push(sample);
    }
    let expected = integrated_lufs(&sent, RATE).expect("the ring's loudness");
    let lufs = mic_loudness(&clip).expect("the mic's loudness");
    assert_near(lufs, expected, 0.01, "mic_loudness against MicResampler");
}

#[test]
fn mic_loudness_of_silence_is_none() {
    assert_eq!(
        mic_loudness(&Clip::from_stereo(vec![0.0; 48_000 * 2])),
        None
    );
}

#[test]
fn a_sound_measured_as_it_streams_reads_its_mic_loudness() {
    for name in [
        "tone-440-mono-44k1.mp3",
        "tone-440L-1000R-48k.m4a",
        "tone-440L-1000R-48k.aac",
        "video-660-mono-32k.mp4",
    ] {
        let bytes = std::fs::read(fixture(name)).unwrap();
        let clip = decode_bytes(bytes.clone()).unwrap();
        let want = mic_loudness(&clip).expect("a tone has a loudness");
        // What the soundboard does: each block measured as it streams.
        let mut streamed = SoundLoudness::new();
        let mut sizes = Vec::new();
        decode_stream(Box::new(Cursor::new(bytes)), &mut |block: &[f32]| {
            streamed.push(block);
            sizes.push(block.len());
            Flow::More
        })
        .unwrap();
        assert!(sizes.len() > 10, "{name}: {} blocks", sizes.len());
        assert_near(
            streamed.value().expect("streamed"),
            want,
            1e-4,
            &format!("{name} streamed"),
        );
        // The clip's own samples cut where the stream cut them: exactly.
        let mut cut = SoundLoudness::new();
        let mut rest = clip.samples();
        for size in sizes {
            cut.push(&rest[..size]);
            rest = &rest[size..];
        }
        assert!(rest.is_empty(), "{name}: the stream is the clip's length");
        assert_eq!(cut.value(), Some(want), "{name} cut as streamed");
    }
}

#[test]
fn a_sound_measured_as_it_plays_needs_a_whole_block_of_sound() {
    assert_eq!(SoundLoudness::new().value(), None);
    assert_eq!(SoundLoudness::default().value(), None);
    let mut silence = SoundLoudness::new();
    for _ in 0..30 {
        silence.push(&[0.0; 4_800 * 2]);
    }
    assert_eq!(silence.value(), None, "3 s of silence");
    // 400 ms of a −23 LUFS tone is one block (19 200 frames at 48 kHz),
    // a frame less is none.
    let mono = sine(RATE, amplitude(-23.0), 0.4);
    assert_eq!(mono.len(), 19_200);
    let stereo: Vec<f32> = mono.iter().flat_map(|&x| [x, x]).collect();
    let mut meter = SoundLoudness::new();
    meter.push(&stereo[..stereo.len() - 2]);
    assert_eq!(meter.value(), None, "19 199 frames");
    meter.push(&stereo[stereo.len() - 2..]);
    let lufs = meter.value().expect("one block");
    assert_eq!(Some(lufs), mic_loudness(&Clip::from_stereo(stereo)));
    assert_near(lufs, -23.0, 0.5, "a −23 LUFS tone in one block");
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
