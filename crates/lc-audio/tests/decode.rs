//! Decoding of board files, on reference files made by ffmpeg the way the
//! server normalises media (`tests/fixtures`, see `docs/rust/soundboard-engine.md`):
//!
//! - `tone-440-mono-44k1.mp3`: 1 s, 440 Hz at −6 dBFS, mono 44.1 kHz MP3
//!   (libmp3lame, with its ID3v2 tag and gapless header);
//! - `tone-440L-1000R-48k.m4a`: 1 s, 440 Hz left and 1000 Hz right, AAC-LC
//!   stereo 48 kHz in MP4;
//! - `video-660-mono-32k.mp4`: 1 s of H.264 picture (first track) with a
//!   660 Hz mono 32 kHz AAC sound track;
//! - `video-silent.mp4`: the same picture with no sound track.
//!
//! Protects: every file comes out at 48 kHz stereo with its length, its
//! tone at its frequency and level, its sides in place; the sound track of
//! a video is found behind its picture; a silent video, a non-media file
//! and a truncated file fail or decode what they hold, without a panic;
//! the length cap, to the frame; the channel mapping; a damaged middle
//! skipped; whole frames only in a clip; a message per failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{channel, fixture, middle, power, rms};
use lc_audio::decode::{
    decode_bytes, decode_bytes_capped, decode_file, to_stereo, Clip, DecodeError,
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
