//! Decoding of board files, on reference files made by ffmpeg the way the
//! server normalises media (`tests/fixtures`, see `docs/rust/soundboard-engine.md`):
//!
//! - `tone-440-mono-44k1.mp3`: 1 s, 440 Hz at −6 dBFS, mono 44.1 kHz MP3
//!   (libmp3lame, with its ID3v2 tag and gapless header);
//! - `tone-440L-1000R-48k.m4a`: 1 s, 440 Hz left and 1000 Hz right, AAC-LC
//!   stereo 48 kHz in MP4;
//! - `video-660-mono-32k.mp4`: 1 s of H.264 picture (first track) with a
//!   660 Hz mono 32 kHz AAC sound track;
//! - `video-silent.mp4`: the same picture with no sound track;
//! - `tone-440L-1000R-48k.aac`: the sound track of `tone-440L-1000R-48k.m4a`
//!   copied as is into ADTS (`ffmpeg -map 0:a:0 -vn -c:a copy -f adts`,
//!   AAC-LC 48 kHz stereo, 1.024 s), what the server's `/audio` route
//!   sends the soundboard for a video.
//!
//! Protects: every file comes out at 48 kHz stereo with its length, its
//! tone at its frequency and level, its sides in place; the sound track of
//! a video is found behind its picture; a silent video, a non-media file
//! and a truncated file fail or decode what they hold, without a panic;
//! the length cap, to the frame; the channel mapping; a damaged middle
//! skipped; whole frames only in a clip; a message per failure.
//!
//! Streaming (`decode_stream`): the blocks of every file, joined, are its
//! `decode_bytes` (to 1e-6, the same length; to the bit at 48 kHz), also
//! from a source that cannot seek (HTTP) and for a truncated file; every
//! block is whole frames, finite and bounded; a sink that stops gets a
//! prefix of the sound and is never called again; a failure is the one
//! `decode_bytes` gives, before any block.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::Cursor;

use common::{channel, fixture, middle, power, rms};
use lc_audio::decode::{
    decode_bytes, decode_bytes_capped, decode_file, decode_stream, to_stereo, Clip, DecodeError,
    Flow, MediaSource, ReadOnlySource, StreamEnd,
};
use lc_audio::RATE;

const RATE_F: f64 = RATE as f64;

/// The tone dominates its octave neighbours by far.
fn assert_tone(samples: &[f32], frequency: f64, what: &str) {
    let samples = middle(samples);
    let at = power(samples, RATE_F, frequency);
    for other in [frequency / 2.0, frequency * 1.5, frequency * 2.0] {
        let off = power(samples, RATE_F, other);
        assert!(
            at > 100.0 * off,
            "{what}: {frequency} Hz ({at:e}) should dominate {other} Hz ({off:e})"
        );
    }
}

/// −6 dBFS sine: RMS 0.5/√2 ≈ 0.354.
fn assert_level(samples: &[f32], what: &str) {
    let level = rms(middle(samples));
    assert!(
        (level - 0.354).abs() < 0.04,
        "{what}: RMS {level} should be about 0.354"
    );
}

/// About one second at 48 kHz (encoder priming and padding are trimmed or
/// small).
fn assert_about_one_second(frames: usize, what: &str) {
    let rate = RATE as usize;
    assert!(
        frames > rate - rate / 20 && frames < rate + rate / 10,
        "{what}: {frames} frames for one second at {rate} Hz"
    );
}

#[test]
fn a_mono_mp3_comes_out_at_48k_on_both_sides() {
    let clip = decode_file(&fixture("tone-440-mono-44k1.mp3")).unwrap();
    assert_about_one_second(clip.frames(), "mp3");
    assert_eq!(clip.samples().len(), clip.frames() * 2);
    let (left, right) = (channel(clip.samples(), 0), channel(clip.samples(), 1));
    assert_eq!(left, right, "mono is copied to both sides");
    assert_tone(&left, 440.0, "mp3");
    assert_level(&left, "mp3");
    assert!(!clip.truncated());
    let ms = clip.duration_ms();
    assert!((950..=1100).contains(&ms), "{ms} ms");
}

#[test]
fn an_aac_track_keeps_its_left_and_right() {
    let clip = decode_file(&fixture("tone-440L-1000R-48k.m4a")).unwrap();
    assert_about_one_second(clip.frames(), "m4a");
    let (left, right) = (channel(clip.samples(), 0), channel(clip.samples(), 1));
    assert_tone(&left, 440.0, "left");
    assert_tone(&right, 1000.0, "right");
    assert!(power(middle(&left), RATE_F, 1000.0) * 100.0 < power(middle(&right), RATE_F, 1000.0));
    assert_level(&left, "left");
    assert_level(&right, "right");
}

#[test]
fn the_sound_track_of_a_video_is_found_behind_its_picture() {
    let clip = decode_file(&fixture("video-660-mono-32k.mp4")).unwrap();
    assert_about_one_second(clip.frames(), "mp4");
    let left = channel(clip.samples(), 0);
    assert_eq!(left, channel(clip.samples(), 1));
    assert_tone(&left, 660.0, "mp4");
    assert_level(&left, "mp4");
}

#[test]
fn a_video_without_sound_is_refused() {
    assert_eq!(
        decode_file(&fixture("video-silent.mp4")),
        Err(DecodeError::NoAudioTrack)
    );
}

#[test]
fn a_missing_file_and_a_non_media_file_are_refused() {
    assert!(matches!(
        decode_file(&fixture("no-such-file.mp3")),
        Err(DecodeError::Io(_))
    ));
    let text = b"<!doctype html><html><body>not a sound</body></html>".repeat(40);
    assert!(matches!(
        decode_bytes(text),
        Err(DecodeError::Unsupported | DecodeError::Malformed(_))
    ));
    assert_eq!(decode_bytes(Vec::new()), Err(DecodeError::Unsupported));
}

#[test]
fn a_truncated_file_gives_what_it_holds() {
    let bytes = std::fs::read(fixture("tone-440-mono-44k1.mp3")).unwrap();
    let half = bytes[..bytes.len() / 2].to_vec();
    let clip = decode_bytes(half).unwrap();
    let rate = RATE as usize;
    assert!(
        clip.frames() > rate / 4 && clip.frames() < rate * 3 / 4,
        "{} frames from half a second",
        clip.frames()
    );
    assert_tone(&channel(clip.samples(), 0), 440.0, "half");
}

#[test]
fn a_longer_file_is_cut_at_the_cap() {
    let bytes = std::fs::read(fixture("tone-440L-1000R-48k.m4a")).unwrap();
    let cap = RATE as usize / 4;
    let clip = decode_bytes_capped(bytes.clone(), cap).unwrap();
    assert_eq!(clip.frames(), cap);
    assert!(clip.truncated());
    // A cap above the length changes nothing.
    let whole = decode_bytes_capped(bytes.clone(), RATE as usize * 10).unwrap();
    assert!(!whole.truncated());
    assert_eq!(whole, decode_bytes(bytes).unwrap());
}

#[test]
fn every_sample_is_finite_and_bounded() {
    for name in [
        "tone-440-mono-44k1.mp3",
        "tone-440L-1000R-48k.m4a",
        "video-660-mono-32k.mp4",
    ] {
        let clip = decode_file(&fixture(name)).unwrap();
        assert!(
            clip.samples()
                .iter()
                .all(|x| x.is_finite() && x.abs() <= 1.0),
            "{name}"
        );
    }
}

#[test]
fn channels_map_to_stereo() {
    assert_eq!(to_stereo(&[0.1, 0.2], 1), vec![0.1, 0.1, 0.2, 0.2]);
    assert_eq!(
        to_stereo(&[0.1, 0.2, 0.3, 0.4], 2),
        vec![0.1, 0.2, 0.3, 0.4]
    );
    // Front left, front right, centre: centre at −3 dB on both sides, the
    // whole scaled so full scale stays full scale.
    let scale = 1.0 / (1.0 + std::f32::consts::FRAC_1_SQRT_2);
    let mapped = to_stereo(&[1.0, -1.0, 1.0, 0.0, 0.0, 0.0], 3);
    let expected = [
        (1.0 + std::f32::consts::FRAC_1_SQRT_2) * scale,
        (-1.0 + std::f32::consts::FRAC_1_SQRT_2) * scale,
        0.0,
        0.0,
    ];
    assert_eq!(mapped.len(), 4);
    for (got, want) in mapped.iter().zip(expected) {
        assert!((got - want).abs() < 1e-6, "{mapped:?}");
    }
    // Six channels keep only their front left, front right and centre.
    let six = to_stereo(&[0.5, 0.25, 0.0, 0.9, 0.9, 0.9], 6);
    assert!((six[0] - 0.5 * scale).abs() < 1e-6 && (six[1] - 0.25 * scale).abs() < 1e-6);
    assert!(to_stereo(&[0.1, 0.2], 0).is_empty());
    // A trailing partial frame is dropped.
    assert_eq!(to_stereo(&[0.1, 0.2, 0.3], 2), vec![0.1, 0.2]);
}

#[test]
fn the_cap_cuts_one_frame_too_many_and_keeps_an_exact_fit() {
    let bytes = std::fs::read(fixture("tone-440-mono-44k1.mp3")).unwrap();
    let whole = decode_bytes(bytes.clone()).unwrap();
    let frames = whole.frames();
    let exact = decode_bytes_capped(bytes.clone(), frames).unwrap();
    assert!(!exact.truncated(), "an exact fit is not cut");
    assert_eq!(exact, whole);
    let one_less = decode_bytes_capped(bytes, frames - 1).unwrap();
    assert!(one_less.truncated());
    assert_eq!(one_less.samples(), &whole.samples()[..2 * (frames - 1)]);
}

#[test]
fn a_damaged_middle_is_skipped_and_the_rest_plays() {
    // AAC in MP4: the container delimits the packets, so damaged bytes
    // make packets the decoder refuses, rather than a lost sync.
    let mut bytes = std::fs::read(fixture("tone-440L-1000R-48k.m4a")).unwrap();
    let start = bytes.len() / 2;
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    for byte in &mut bytes[start..start + 600] {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = (state >> 24) as u8;
    }
    let clip = decode_bytes(bytes).unwrap();
    let rate = RATE as usize;
    assert!(
        clip.frames() > rate * 3 / 4,
        "{} frames kept",
        clip.frames()
    );
    let left = channel(clip.samples(), 0);
    assert_tone(&left[left.len() * 7 / 8..], 440.0, "after the damage");
}

#[test]
fn a_clip_keeps_whole_frames_finite_and_bounded() {
    let clip = Clip::from_stereo(vec![0.1, 0.2, 0.3]);
    assert_eq!(clip.samples(), [0.1, 0.2]);
    assert_eq!(clip.frames(), 1);
    assert!(Clip::from_stereo(vec![0.5]).samples().is_empty());
    let odd = Clip::from_stereo(vec![f32::NAN, 2.0, f32::NEG_INFINITY, -3.0]);
    assert_eq!(odd.samples(), [0.0, 1.0, 0.0, -1.0]);
}

#[test]
fn every_failure_says_what_went_wrong() {
    let errors = [
        DecodeError::Io("disque plein".to_owned()),
        DecodeError::Unsupported,
        DecodeError::NoAudioTrack,
        DecodeError::Malformed("paquet 3".to_owned()),
        DecodeError::Empty,
    ];
    let messages: Vec<String> = errors.iter().map(ToString::to_string).collect();
    assert!(messages.iter().all(|message| !message.trim().is_empty()));
    let distinct: std::collections::HashSet<_> = messages.iter().collect();
    assert_eq!(distinct.len(), errors.len(), "{messages:?}");
    assert!(messages[0].contains("disque plein"));
    assert!(messages[3].contains("paquet 3"));
}

// ---- Streaming: `decode_stream`.

/// Every kind of file the soundboard streams.
const STREAMED: [&str; 4] = [
    "tone-440-mono-44k1.mp3",
    "tone-440L-1000R-48k.m4a",
    "tone-440L-1000R-48k.aac",
    "video-660-mono-32k.mp4",
];

fn read(name: &str) -> Vec<u8> {
    std::fs::read(fixture(name)).unwrap()
}

/// A source that can seek (a file in memory).
fn seekable(bytes: Vec<u8>) -> Box<dyn MediaSource> {
    Box::new(Cursor::new(bytes))
}

/// A source that cannot seek: an HTTP body, as the soundboard reads it.
fn unseekable(bytes: Vec<u8>) -> Box<dyn MediaSource> {
    Box::new(ReadOnlySource::new(Cursor::new(bytes)))
}

/// What `decode_stream` gave a sink that takes everything.
struct Streamed {
    end: Result<StreamEnd, DecodeError>,
    /// Its blocks, joined.
    samples: Vec<f32>,
    blocks: usize,
}

/// Streams `source`, checking every block: whole frames, not empty,
/// finite and within `[-1, 1]`.
fn stream(source: Box<dyn MediaSource>, what: &str) -> Streamed {
    let mut samples = Vec::new();
    let mut blocks = 0;
    let end = decode_stream(source, &mut |block: &[f32]| {
        assert!(
            !block.is_empty() && block.len().is_multiple_of(2),
            "{what}: a block of {} samples",
            block.len()
        );
        assert!(
            block.iter().all(|x| x.is_finite() && x.abs() <= 1.0),
            "{what}: a sample out of [-1, 1]"
        );
        samples.extend_from_slice(block);
        blocks += 1;
        Flow::More
    });
    Streamed {
        end,
        samples,
        blocks,
    }
}

fn assert_same(got: &[f32], want: &[f32], what: &str) {
    assert_eq!(
        got.len(),
        want.len(),
        "{what}: {} frames streamed, {} decoded whole",
        got.len() / 2,
        want.len() / 2
    );
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        assert!(
            (g - w).abs() <= 1e-6,
            "{what}: sample {i} is {g} streamed, {w} decoded whole"
        );
    }
}

/// `source` (holding `bytes`) streams as `decode_bytes(bytes)` decodes:
/// the same samples and length, or the same failure before any block.
fn assert_streams_as_decode_bytes(
    source: Box<dyn MediaSource>,
    bytes: &[u8],
    what: &str,
) -> Streamed {
    let streamed = stream(source, what);
    match decode_bytes(bytes.to_vec()) {
        Ok(clip) => {
            let end = streamed
                .end
                .clone()
                .unwrap_or_else(|error| panic!("{what}: \"{error}\" streamed, a clip whole"));
            assert_same(&streamed.samples, clip.samples(), what);
            assert_eq!(
                end,
                StreamEnd {
                    frames: clip.frames(),
                    stopped: false
                },
                "{what}"
            );
        }
        Err(error) => {
            assert_eq!(streamed.end, Err(error), "{what}");
            assert_eq!(streamed.blocks, 0, "{what}: blocks before a failure");
        }
    }
    streamed
}

#[test]
fn a_streamed_file_is_its_whole_decoding() {
    for name in STREAMED {
        let bytes = read(name);
        let streamed = assert_streams_as_decode_bytes(seekable(bytes.clone()), &bytes, name);
        // Handed as it is decoded, not at the end in one piece.
        assert!(streamed.blocks > 10, "{name}: {} blocks", streamed.blocks);
    }
}

#[test]
fn a_file_at_48k_streams_to_the_bit() {
    // No resampling at the engine's rate: the very samples of the decoder.
    for name in ["tone-440L-1000R-48k.m4a", "tone-440L-1000R-48k.aac"] {
        let bytes = read(name);
        let streamed = stream(seekable(bytes.clone()), name);
        assert_eq!(
            streamed.samples,
            decode_bytes(bytes).unwrap().samples(),
            "{name}"
        );
    }
}

#[test]
fn a_source_that_cannot_seek_streams_as_a_file() {
    // What the soundboard reads over HTTP: MP3 for a sound, ADTS for the
    // sound track of a video.
    for name in ["tone-440-mono-44k1.mp3", "tone-440L-1000R-48k.aac"] {
        let bytes = read(name);
        let what = format!("{name} from a source that cannot seek");
        let streamed = assert_streams_as_decode_bytes(unseekable(bytes.clone()), &bytes, &what);
        assert!(streamed.end.is_ok(), "{what}");
    }
}

#[test]
fn the_sound_track_sent_as_adts_keeps_its_sides_and_its_length() {
    let streamed = stream(
        unseekable(read("tone-440L-1000R-48k.aac")),
        "aac from a source that cannot seek",
    );
    let frames = streamed.end.clone().unwrap().frames;
    assert_about_one_second(frames, "aac");
    let (left, right) = (channel(&streamed.samples, 0), channel(&streamed.samples, 1));
    assert_tone(&left, 440.0, "aac left");
    assert_tone(&right, 1000.0, "aac right");
    assert_level(&left, "aac left");
    assert_level(&right, "aac right");
    // The same AAC frames as the MP4's (ADTS has no edit list to trim the
    // encoder's priming and padding): within two packets of it.
    let m4a = decode_file(&fixture("tone-440L-1000R-48k.m4a")).unwrap();
    assert!(
        frames.abs_diff(m4a.frames()) <= 2 * 1024,
        "{frames} frames in ADTS, {} in MP4",
        m4a.frames()
    );
}

#[test]
fn a_truncated_file_streams_what_it_holds() {
    for name in STREAMED {
        let bytes = read(name);
        let half = bytes[..bytes.len() / 2].to_vec();
        assert_streams_as_decode_bytes(seekable(half.clone()), &half, &format!("half of {name}"));
    }
    // A download that breaks off.
    for name in ["tone-440-mono-44k1.mp3", "tone-440L-1000R-48k.aac"] {
        let bytes = read(name);
        let half = bytes[..bytes.len() / 2].to_vec();
        let what = format!("half of {name} from a source that cannot seek");
        let streamed = assert_streams_as_decode_bytes(unseekable(half.clone()), &half, &what);
        assert!(streamed.end.is_ok(), "{what}");
    }
}

#[test]
fn a_sink_that_stops_gets_a_prefix_and_is_never_called_again() {
    for name in STREAMED {
        let bytes = read(name);
        let all = stream(seekable(bytes.clone()), name);
        let blocks = all.blocks;
        assert!(blocks > 3, "{name}: {blocks} blocks");
        // The first blocks, one in the middle, and the last two (at 32 and
        // 44.1 kHz, handed by the resampler's end).
        let mut stops = vec![0, 1, blocks / 2, blocks - 2, blocks - 1];
        stops.dedup();
        for stop_at in stops {
            let what = format!("{name} stopped at block {stop_at}");
            let mut got = Vec::new();
            let mut calls = 0;
            let end = decode_stream(seekable(bytes.clone()), &mut |block: &[f32]| {
                assert!(calls <= stop_at, "{what}: called again after the stop");
                calls += 1;
                got.extend_from_slice(block);
                if calls > stop_at {
                    Flow::Stop
                } else {
                    Flow::More
                }
            })
            .unwrap();
            assert_eq!(calls, stop_at + 1, "{what}");
            assert_eq!(
                end,
                StreamEnd {
                    frames: got.len() / 2,
                    stopped: true
                },
                "{what}"
            );
            assert!(
                got[..] == all.samples[..got.len()],
                "{what}: not the start of the sound"
            );
            if stop_at == 0 {
                assert!(
                    got.len() * 4 < all.samples.len(),
                    "{what}: {} of {} samples for one block",
                    got.len(),
                    all.samples.len()
                );
            }
        }
    }
}

#[test]
fn a_stream_fails_as_decode_bytes_does_before_any_block() {
    let silent = read("video-silent.mp4");
    let streamed =
        assert_streams_as_decode_bytes(seekable(silent.clone()), &silent, "silent video");
    assert_eq!(streamed.end, Err(DecodeError::NoAudioTrack));
    let streamed = assert_streams_as_decode_bytes(seekable(Vec::new()), &[], "no bytes");
    assert_eq!(streamed.end, Err(DecodeError::Unsupported));
    let html = b"<!doctype html><html><body>not a sound</body></html>".repeat(40);
    let streamed = assert_streams_as_decode_bytes(seekable(html.clone()), &html, "a web page");
    assert!(matches!(
        streamed.end,
        Err(DecodeError::Unsupported | DecodeError::Malformed(_))
    ));
    // Noise: whatever `decode_bytes` makes of it, the stream makes too.
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    for size in [16, 1_000, 4_096, 65_536] {
        let noise: Vec<u8> = (0..size)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect();
        let what = format!("{size} random bytes");
        assert_streams_as_decode_bytes(seekable(noise.clone()), &noise, &what);
    }
}
