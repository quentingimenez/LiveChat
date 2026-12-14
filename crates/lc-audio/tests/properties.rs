//! Property tests of `lc-audio`.
//!
//! - Mixer: any sequence of plays (any gain, loud clips), stops, pauses,
//!   replays, mode changes and renders keeps the output finite and within
//!   `[-1, 1]`, positions within their clip, at most one sound in the
//!   playback right after a play in cut mode, at most `MAX_VOICES` in
//!   overlap; the same script rendered in other chunk sizes gives the same
//!   output sample for sample; a lone voice is its clip times its gain.
//! - Decoding: any bytes, and any cut of a real file, never panic and only
//!   yield finite samples within `[-1, 1]`; any cut or scramble of a real
//!   file streams (`decode_stream`) as `decode_bytes` decodes it, the same
//!   samples or the same failure before any block.
//! - Feed: any sequence of pushes (any size, odd samples, out-of-range and
//!   non-finite values), reads and ends, on a ring of any capacity (1
//!   pinned), behaves as a bounded queue: what fits is taken, frames come
//!   out in order made finite and bounded, `Wait` when empty, `End` only
//!   once finished (or the writer dropped) and empty; the counts agree;
//!   the writer sees the reader go.
//! - Sound loudness: a sound measured block by block, cut anywhere, reads
//!   exactly its `mic_loudness` (lengths around one 400 ms block pinned).
//! - Selector: in every scope, each cycle of draws plays every candidate
//!   once, never the same sound twice in a row, only current candidates.
//! - Levels: scaling a signal by `g` moves its `rms_dbfs` by `20·log10(g)`;
//!   a `LevelCell` gives back what it was given, `None` included.
//! - Noise floor: whatever the blocks, it stays within `−70..=−50` LUFS and
//!   rises by at most 0.1 dB a block; a steady level up to −40 LUFS is never
//!   speech; speech starts just over 10 dB above the floor.
//! - Voice: a steady tone of any level after any quiet stretch is never
//!   learned, not even once a pause ends it; a noise whose level moves, at
//!   any level, by any amount, at any pace, is never learned.
//! - Voicing: white noise of any level is never voiced, at any rate; a
//!   tone at a voice's pitch (or above, up to 1 kHz) always is, once the
//!   first frame is whole.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::{BTreeSet, VecDeque};
use std::io::Cursor;
use std::sync::Arc;

use common::{clip_of, fixture};
use lc_audio::decode::{decode_bytes, decode_stream, Clip, Flow, StreamEnd};
use lc_audio::feed::{feed, Next};
use lc_audio::levels::{rms_dbfs, LevelCell};
use lc_audio::loudness::{integrated_lufs, mic_loudness, NoiseFloor, SoundLoudness, VoiceLoudness};
use lc_audio::mixer::{Mixer, Mode, MAX_VOICES};
use lc_audio::select::Selector;
use lc_audio::voicing::Voicing;
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum Op {
    Play { clip: usize, gain: f32 },
    Stop,
    Pause,
    Replay,
    Forget { clip: usize },
    Mode(bool),
    Render(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0usize..4, -1.0f32..4.0).prop_map(|(clip, gain)| Op::Play { clip, gain }),
        1 => Just(Op::Stop),
        1 => Just(Op::Pause),
        1 => Just(Op::Replay),
        1 => (0usize..4).prop_map(|clip| Op::Forget { clip }),
        1 => any::<bool>().prop_map(Op::Mode),
        6 => (0usize..700).prop_map(Op::Render),
    ]
}

/// Four clips: short, long, full-scale square, silent.
fn clips() -> Vec<Arc<Clip>> {
    vec![
        clip_of(300, |i| ((i as f32) * 0.05).sin() * 0.8),
        clip_of(3000, |i| ((i as f32) * 0.011).sin() * 0.6),
        clip_of(1200, |i| if i % 50 < 25 { 1.0 } else { -1.0 }),
        clip_of(800, |_| 0.0),
    ]
}

/// Runs `ops`, rendering each `Render(n)` in pieces of at most `chunk`
/// frames; returns the whole output.
fn run(ops: &[Op], chunk: usize, mut check: impl FnMut(&Mixer, &Op)) -> Vec<f32> {
    let clips = clips();
    let mut mixer = Mixer::new(Mode::Cut);
    let mut output = Vec::new();
    for op in ops {
        match op {
            Op::Play { clip, gain } => {
                mixer.play(&format!("s{clip}"), Arc::clone(&clips[*clip]), *gain)
            }
            Op::Stop => mixer.stop(),
            Op::Pause => mixer.pause_toggle(),
            Op::Replay => {
                mixer.replay();
            }
            Op::Forget { clip } => mixer.forget(&format!("s{clip}")),
            Op::Mode(cut) => mixer.set_mode(if *cut { Mode::Cut } else { Mode::Overlap }),
            Op::Render(frames) => {
                let mut left = *frames;
                while left > 0 {
                    let n = left.min(chunk.max(1));
                    let mut out = vec![f32::NAN; n * 2];
                    mixer.render(&mut out);
                    output.extend_from_slice(&out);
                    left -= n;
                }
            }
        }
        check(&mixer, op);
    }
    output
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn any_script_keeps_the_mix_bounded(ops in prop::collection::vec(op(), 0..60)) {
        let output = run(&ops, 4096, |mixer, op| {
            let playback = mixer.playback();
            for voice in &playback {
                assert!(voice.position_ms <= voice.duration_ms, "{voice:?}");
            }
            assert!(playback.len() <= MAX_VOICES);
            if matches!(op, Op::Play { .. }) && mixer.mode() == Mode::Cut {
                assert_eq!(playback.len(), 1, "a play in cut mode leaves one sound");
            }
        });
        for x in output {
            prop_assert!(x.is_finite() && (-1.0..=1.0).contains(&x), "{x}");
        }
    }

    #[test]
    fn chunk_sizes_do_not_change_the_mix(
        ops in prop::collection::vec(op(), 0..40),
        chunk in 1usize..300,
    ) {
        let whole = run(&ops, usize::MAX, |_, _| {});
        let pieces = run(&ops, chunk, |_, _| {});
        prop_assert_eq!(whole, pieces);
    }

    #[test]
    fn a_lone_voice_is_its_clip_times_its_gain(
        values in prop::collection::vec(-0.45f32..0.45, 1..500),
        gain in 0.0f32..2.0,
        chunks in prop::collection::vec(1usize..97, 1..20),
    ) {
        let mut samples = Vec::new();
        for v in &values {
            samples.push(*v);
            samples.push(-*v);
        }
        let mut mixer = Mixer::new(Mode::Cut);
        mixer.play("a", Arc::new(Clip::from_stereo(samples.clone())), gain);
        let mut output = Vec::new();
        let mut chunks = chunks.into_iter().cycle();
        while output.len() < samples.len() + 20 {
            let n = chunks.next().unwrap();
            let mut out = vec![f32::NAN; n * 2];
            mixer.render(&mut out);
            output.extend_from_slice(&out);
        }
        for (i, want) in samples.iter().enumerate() {
            prop_assert_eq!(output[i], want * gain, "sample {}", i);
        }
        prop_assert!(output[samples.len()..].iter().all(|&x| x == 0.0));
        prop_assert!(!mixer.is_active());
    }

    #[test]
    fn any_bytes_decode_or_fail_without_panic(bytes in prop::collection::vec(any::<u8>(), 0..4096)) {
        if let Ok(clip) = decode_bytes(bytes) {
            prop_assert!(clip.samples().iter().all(|x| x.is_finite() && x.abs() <= 1.0));
        }
    }

    #[test]
    fn any_cut_or_scramble_of_a_real_file_is_safe(
        name in prop::sample::select(vec!["tone-440-mono-44k1.mp3", "tone-440L-1000R-48k.m4a", "video-660-mono-32k.mp4"]),
        cut in 0.0f64..1.0,
        flips in prop::collection::vec((0.0f64..1.0, any::<u8>()), 0..8),
    ) {
        let mut bytes = std::fs::read(fixture(name)).unwrap();
        let keep = (bytes.len() as f64 * cut) as usize;
        bytes.truncate(keep.max(1));
        let len = bytes.len();
        for (at, value) in flips {
            let index = ((len as f64 * at) as usize).min(len - 1);
            bytes[index] = value;
        }
        if let Ok(clip) = decode_bytes(bytes) {
            prop_assert!(clip.samples().iter().all(|x| x.is_finite() && x.abs() <= 1.0));
        }
    }

    #[test]
    fn random_draws_cycle_through_every_sound(
        seed in any::<u64>(),
        count in 1usize..12,
        cycles in 1usize..5,
        scoped in any::<bool>(),
    ) {
        let candidates: Vec<String> = (0..count).map(|i| format!("s{i}")).collect();
        let scope = scoped.then_some("cat");
        let mut selector = Selector::new(seed);
        let mut previous: Option<String> = None;
        for _ in 0..cycles {
            let mut seen = BTreeSet::new();
            for _ in 0..count {
                let drawn = selector.random(scope, &candidates).unwrap();
                prop_assert!(candidates.contains(&drawn));
                if count > 1 {
                    prop_assert_ne!(Some(&drawn), previous.as_ref(), "no repeat");
                }
                prop_assert!(seen.insert(drawn.clone()), "{} twice in a cycle", drawn);
                previous = Some(drawn);
            }
        }
    }

    #[test]
    fn a_shrinking_soundboard_only_draws_current_sounds(
        seed in any::<u64>(),
        first in 2usize..10,
        draws in 0usize..10,
        keep in 1usize..10,
    ) {
        let all: Vec<String> = (0..first).map(|i| format!("s{i}")).collect();
        let mut selector = Selector::new(seed);
        for _ in 0..draws {
            selector.random(None, &all);
        }
        let kept: Vec<String> = all.iter().take(keep.min(first)).cloned().collect();
        for _ in 0..kept.len() * 2 {
            let drawn = selector.random(None, &kept).unwrap();
            prop_assert!(kept.contains(&drawn), "{} left the soundboard", drawn);
        }
    }

    #[test]
    fn a_gain_moves_rms_dbfs_by_its_decibels(
        samples in prop::collection::vec(-1.0f32..1.0, 1..500),
        gain in 0.05f32..20.0,
    ) {
        let Some(level) = rms_dbfs(&samples) else {
            return Ok(());
        };
        prop_assume!(level > -60.0);
        let scaled: Vec<f32> = samples.iter().map(|&x| x * gain).collect();
        let moved = rms_dbfs(&scaled).unwrap();
        let expected = 20.0 * gain.log10();
        prop_assert!(
            (moved - level - expected).abs() < 0.01,
            "{} dBFS × {} gave {} dBFS", level, gain, moved
        );
    }

    #[test]
    fn the_noise_floor_stays_bounded_and_rises_slowly(
        blocks in prop::collection::vec(
            prop_oneof![
                -150.0f64..10.0,
                Just(f64::NEG_INFINITY),
                Just(f64::NAN),
            ],
            1..400,
        ),
    ) {
        let mut floor = NoiseFloor::new();
        let mut before: Option<f64> = None;
        for block in blocks {
            floor.push(block);
            let now = floor.floor().unwrap();
            prop_assert!((-70.0..=-50.0).contains(&now), "floor {}", now);
            if let Some(before) = before {
                prop_assert!(now <= before + 0.1 + 1e-9, "rose from {} to {}", before, now);
            }
            before = Some(now);
        }
    }

    #[test]
    fn a_steady_level_up_to_minus_40_is_never_speech(
        level in prop_oneof![-150.0f64..=-40.0, Just(f64::NEG_INFINITY)],
        blocks in 1usize..300,
    ) {
        let mut floor = NoiseFloor::new();
        for _ in 0..blocks {
            floor.push(level);
            prop_assert!(!floor.is_speech(level), "{} LUFS taken for speech", level);
        }
    }

    #[test]
    fn speech_starts_just_over_10_db_above_the_floor(
        level in -70.0f64..=-50.0,
        blocks in 1usize..200,
    ) {
        let mut floor = NoiseFloor::new();
        for _ in 0..blocks {
            floor.push(level);
        }
        let gate = level + 10.0;
        prop_assert!(!floor.is_speech(gate), "{} LUFS over a {} floor", gate, level);
        prop_assert!(floor.is_speech(gate + 1e-6), "{} LUFS over a {} floor", gate, level);
    }

    #[test]
    fn a_level_cell_gives_back_what_it_was_given(
        values in prop::collection::vec(
            prop::option::of(any::<f32>().prop_filter("a level", |v| !v.is_nan())),
            1..20,
        ),
    ) {
        let cell = LevelCell::default();
        for value in values {
            cell.store(value);
            prop_assert_eq!(cell.load(), value);
        }
    }
}

// Each case measures a minute of sound: fewer cases.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn a_steady_tone_after_a_quiet_stretch_is_never_learned(
        quiet in -90.0f32..=-60.0,
        quiet_s in 1u32..=15,
        steady in -60.0f32..=0.0,
    ) {
        // At 8 kHz (a 1 kHz tone is still well inside) to keep it quick.
        const RATE: u32 = 8_000;
        let tone = |lufs: f32, seconds: u32| -> Vec<f32> {
            let peak = 0.1 * 10f32.powf((lufs + 23.0) / 20.0);
            (0..RATE * seconds)
                .map(|i| {
                    let turns = (i % (RATE / 1000)) as f32 * 1000.0 / RATE as f32;
                    peak * (std::f32::consts::TAU * turns).sin()
                })
                .collect()
        };
        let mut meter = VoiceLoudness::new(RATE);
        meter.push(&tone(quiet, quiet_s), true);
        meter.push(&tone(steady, 60), true);
        meter.push(&tone(quiet, 2), true);
        prop_assert_eq!(meter.speech_seconds(), 0.0, "{} LUFS after {} LUFS", steady, quiet);
        prop_assert_eq!(meter.estimate(), None);
    }
}

/// Rates a microphone stream can come at.
const STREAM_RATES: [u32; 11] = [
    8_000, 11_025, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 96_000, 192_000, 384_000,
];

/// `frames` of white noise (−1 to 1) from `seed`.
fn white(frames: usize, seed: u32) -> Vec<f32> {
    let mut seed = seed;
    (0..frames)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed as f32 / u32::MAX as f32 * 2.0 - 1.0
        })
        .collect()
}

// Each case runs the detector over a second or a few.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn white_noise_is_never_voiced(
        rate in prop::sample::select(STREAM_RATES.to_vec()),
        level_db in -90.0f32..=0.0,
        seed in any::<u32>(),
    ) {
        let gain = 10f32.powf(level_db / 20.0);
        let mut voicing = Voicing::new(rate);
        for (i, x) in white(rate as usize * 3, seed).into_iter().enumerate() {
            prop_assert_ne!(voicing.push(x * gain), Some(true), "sample {} at {} Hz", i, rate);
        }
    }

    #[test]
    fn a_tone_at_a_voice_s_pitch_is_voiced_at_any_rate(
        rate in prop::sample::select(STREAM_RATES.to_vec()),
        pitch in 75.0f64..=1_000.0,
        level_db in -60.0f64..=0.0,
    ) {
        let peak = 10f64.powf(level_db / 20.0);
        let mut voicing = Voicing::new(rate);
        // The first whole frame ends after 44 ms: the frames of the first
        // 100 ms may not be voiced, every one after must be.
        let settled = rate as usize / 10;
        let mut frames = 0;
        for i in 0..rate as usize {
            let x = peak * (std::f64::consts::TAU * pitch * i as f64 / f64::from(rate)).sin();
            if let Some(voiced) = voicing.push(x as f32) {
                if i >= settled {
                    frames += 1;
                    prop_assert!(voiced, "{} Hz at {} Hz, sample {}", pitch, rate, i);
                }
            }
        }
        prop_assert!(frames >= 85, "{} frames in 0.9 s", frames);
    }
}

// Each case decodes a damaged file twice, whole and streamed.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn any_cut_or_scramble_of_a_real_file_streams_as_it_decodes(
        name in prop::sample::select(vec![
            "tone-440-mono-44k1.mp3",
            "tone-440L-1000R-48k.m4a",
            "tone-440L-1000R-48k.aac",
            "video-660-mono-32k.mp4",
        ]),
        cut in 0.0f64..1.0,
        flips in prop::collection::vec((0.0f64..1.0, any::<u8>()), 0..8),
    ) {
        let mut bytes = std::fs::read(fixture(name)).unwrap();
        let keep = (bytes.len() as f64 * cut) as usize;
        bytes.truncate(keep.max(1));
        let len = bytes.len();
        for (at, value) in flips {
            let index = ((len as f64 * at) as usize).min(len - 1);
            bytes[index] = value;
        }
        let mut streamed = Vec::new();
        let mut calls = 0usize;
        let end = decode_stream(Box::new(Cursor::new(bytes.clone())), &mut |block: &[f32]| {
            calls += 1;
            streamed.extend_from_slice(block);
            Flow::More
        });
        match decode_bytes(bytes) {
            Ok(clip) => {
                prop_assert_eq!(end, Ok(StreamEnd { frames: clip.frames(), stopped: false }));
                prop_assert_eq!(streamed.len(), clip.samples().len());
                for (i, (s, w)) in streamed.iter().zip(clip.samples()).enumerate() {
                    prop_assert!((s - w).abs() <= 1e-6, "sample {}: {} streamed, {} whole", i, s, w);
                }
            }
            Err(error) => {
                prop_assert_eq!(end, Err(error));
                prop_assert_eq!(calls, 0, "blocks before a failure");
            }
        }
    }
}

#[derive(Debug, Clone)]
enum FeedOp {
    /// The writer pushes `frames` frames, and one sample more when `odd`.
    Push {
        frames: usize,
        odd: bool,
    },
    Next,
    Finish,
}

fn feed_op() -> impl Strategy<Value = FeedOp> {
    prop_oneof![
        3 => (0usize..40, any::<bool>()).prop_map(|(frames, odd)| FeedOp::Push { frames, odd }),
        4 => Just(FeedOp::Next),
        1 => Just(FeedOp::Finish),
    ]
}

/// Frame `k` as the writer gives it, and as the reader must get it (made
/// finite and bounded).
fn fed_frame(k: usize) -> ([f32; 2], [f32; 2]) {
    match k % 13 {
        0 => ([f32::NAN, 3.0], [0.0, 1.0]),
        1 => ([-5.0, f32::NEG_INFINITY], [-1.0, 0.0]),
        _ => {
            let x = (k % 1000) as f32 / 1000.0 - 0.5;
            ([x, -x], [x, -x])
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn a_feed_is_a_bounded_queue(
        capacity in prop_oneof![Just(1usize), 1usize..17],
        ops in prop::collection::vec(feed_op(), 0..200),
        drop_writer in any::<bool>(),
    ) {
        let (mut writer, mut reader) = feed(capacity);
        let mut model: VecDeque<[f32; 2]> = VecDeque::new();
        let mut ended = false;
        let mut next_frame = 0usize;
        for op in ops {
            match op {
                FeedOp::Push { frames, odd } => {
                    let mut stereo = Vec::new();
                    for k in next_frame..next_frame + frames {
                        stereo.extend_from_slice(&fed_frame(k).0);
                    }
                    if odd {
                        stereo.push(0.25);
                    }
                    let taken = frames.min(capacity - model.len());
                    prop_assert_eq!(writer.push(&stereo), taken);
                    for k in next_frame..next_frame + taken {
                        model.push_back(fed_frame(k).1);
                    }
                    next_frame += taken;
                }
                FeedOp::Next => {
                    let want = match model.pop_front() {
                        Some(frame) => Next::Frame(frame),
                        None if ended => Next::End,
                        None => Next::Wait,
                    };
                    prop_assert_eq!(reader.pull(), want);
                }
                FeedOp::Finish => {
                    writer.finish();
                    ended = true;
                }
            }
            prop_assert_eq!(writer.free_frames(), capacity - model.len());
            prop_assert_eq!(writer.buffered_frames(), model.len());
            prop_assert_eq!(reader.available_frames(), model.len());
            prop_assert_eq!(reader.is_over(), ended && model.is_empty());
            prop_assert!(!writer.is_abandoned());
        }
        // The end, by `finish` or by the writer dropped: every frame left
        // first, then `End` for good.
        let writer = if drop_writer {
            drop(writer);
            None
        } else {
            writer.finish();
            Some(writer)
        };
        while let Some(frame) = model.pop_front() {
            prop_assert_eq!(reader.pull(), Next::Frame(frame));
        }
        prop_assert_eq!(reader.pull(), Next::End);
        prop_assert_eq!(reader.pull(), Next::End);
        prop_assert!(reader.is_over());
        drop(reader);
        if let Some(writer) = writer {
            prop_assert!(writer.is_abandoned(), "the writer sees the reader go");
        }
    }
}

// Each case measures up to three seconds of sound twice.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn a_sound_measured_block_by_block_reads_its_mic_loudness(
        frames in prop_oneof![
            prop::sample::select(vec![0usize, 1, 19_199, 19_200, 19_201, 24_000]),
            0usize..144_000,
        ],
        level_db in -90.0f32..=0.0,
        seed in any::<u32>(),
        blocks in prop::collection::vec(1usize..20_000, 1..16),
    ) {
        let gain = 10f32.powf(level_db / 20.0);
        let (left, right) = (white(frames, seed), white(frames, seed ^ 0x9E37_79B9));
        let mut stereo = Vec::with_capacity(frames * 2);
        for (l, r) in left.iter().zip(&right) {
            stereo.push(l * gain);
            stereo.push(r * gain);
        }
        let whole = mic_loudness(&Clip::from_stereo(stereo.clone()));
        let mut meter = SoundLoudness::new();
        let mut sizes = blocks.iter().copied().cycle();
        let mut rest = &stereo[..];
        while !rest.is_empty() {
            let take = (sizes.next().unwrap() * 2).min(rest.len());
            meter.push(&rest[..take]);
            rest = &rest[take..];
        }
        prop_assert_eq!(meter.value(), whole, "{} frames at {} dB in blocks of {:?}", frames, level_db, blocks);
        // Under one 400 ms block, nothing is measured.
        if frames < 19_200 {
            prop_assert_eq!(meter.value(), None);
        }
    }
}

// Each case measures half a minute of sound.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn a_noise_whose_level_moves_is_never_learned(
        rate in prop::sample::select(vec![8_000u32, 16_000, 44_100, 48_000]),
        centre in -60.0f32..=-30.0,
        swing in 0.0f32..=8.0,
        segment_ms in 100u32..=1_000,
        seed in any::<u32>(),
    ) {
        let din = white(rate as usize * 30, seed);
        let unit = integrated_lufs(&din, rate).unwrap();
        let segment = (rate * segment_ms / 1_000) as usize;
        let mut draw = seed ^ 0x5bd1_e995;
        let din: Vec<f32> = din
            .chunks(segment)
            .flat_map(|piece| {
                draw = draw.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let lufs = centre + swing * (draw as f32 / u32::MAX as f32 * 2.0 - 1.0);
                let gain = 10f32.powf((lufs - unit) / 20.0);
                piece.iter().map(move |&x| x * gain)
            })
            .collect();
        let mut meter = VoiceLoudness::new(rate);
        meter.push(&din, true);
        prop_assert_eq!(
            meter.speech_seconds(), 0.0,
            "{} ±{} LUFS every {} ms taken for speech", centre, swing, segment_ms
        );
        prop_assert_eq!(meter.estimate(), None);
    }
}
