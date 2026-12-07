//! A board file to a [`Clip`]: 48 kHz stereo `f32`, every sample finite and
//! within `[-1, 1]`.
//!
//! The server normalises board media to MP3 (audio) and MP4 with AAC
//! (video), so only those are built: the MP3 and ADTS readers, the ISO/MP4
//! reader, the MP3 and AAC-LC decoders, and ID3v2 (MP3 files start with a
//! tag). The default audio track is used, whatever comes before it (a
//! video's picture track). A clip is capped at [`MAX_CLIP_SECONDS`]: the
//! rest of a longer file is left out ([`Clip::truncated`]). A packet that
//! fails to decode is skipped; a stream that breaks off keeps what came
//! before.

use std::fs::File;
use std::io::Cursor;
use std::path::Path;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;

use crate::{CHANNELS, RATE};

/// Longest clip kept in memory (about 230 MB at 48 kHz stereo `f32`).
pub const MAX_CLIP_SECONDS: u64 = 600;
/// Frames of the resampler's chunks.
const RESAMPLE_CHUNK: usize = 1024;

/// A decoded sound: interleaved stereo at [`crate::RATE`].
#[derive(Debug, Clone, PartialEq)]
pub struct Clip {
    samples: Vec<f32>,
    truncated: bool,
}

/// Why a file gave no clip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The file could not be read.
    Io(String),
    /// Not a format this build reads (or not media at all).
    Unsupported,
    /// The file has no audio track (a silent video).
    NoAudioTrack,
    /// The audio track is broken before any sound.
    Malformed(String),
    /// The audio track holds no sound.
    Empty,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Io(error) => write!(f, "fichier illisible : {error}"),
            DecodeError::Unsupported => f.write_str("format non pris en charge"),
            DecodeError::NoAudioTrack => f.write_str("aucune piste son"),
            DecodeError::Malformed(error) => write!(f, "piste son illisible : {error}"),
            DecodeError::Empty => f.write_str("piste son vide"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// A sample made finite and bounded to `[-1, 1]`.
pub(crate) fn sanitize(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

impl Clip {
    /// A clip from interleaved stereo samples at [`crate::RATE`] (an odd
    /// trailing sample is dropped, every sample is made finite and bounded).
    pub fn from_stereo(mut samples: Vec<f32>) -> Clip {
        samples.truncate(samples.len() - samples.len() % CHANNELS);
        for sample in &mut samples {
            *sample = sanitize(*sample);
        }
        Clip {
            samples,
            truncated: false,
        }
    }

    /// Interleaved stereo samples.
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// Stereo frames.
    pub fn frames(&self) -> usize {
        self.samples.len() / CHANNELS
    }

    /// Length in milliseconds.
    pub fn duration_ms(&self) -> u64 {
        self.frames() as u64 * 1000 / u64::from(RATE)
    }

    /// The file was longer than the cap: only its beginning is here.
    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

fn max_frames() -> usize {
    usize::try_from(MAX_CLIP_SECONDS * u64::from(RATE)).unwrap_or(usize::MAX)
}

/// Decodes a file of the cache.
pub fn decode_file(path: &Path) -> Result<Clip, DecodeError> {
    let file = File::open(path).map_err(|error| DecodeError::Io(error.to_string()))?;
    decode_source(Box::new(file), max_frames())
}

/// Decodes a whole file held in memory.
pub fn decode_bytes(bytes: Vec<u8>) -> Result<Clip, DecodeError> {
    decode_bytes_capped(bytes, max_frames())
}

/// [`decode_bytes`] with another cap, in frames at [`crate::RATE`].
pub fn decode_bytes_capped(bytes: Vec<u8>, max_frames: usize) -> Result<Clip, DecodeError> {
    decode_source(Box::new(Cursor::new(bytes)), max_frames)
}

/// What the decoder read, before resampling.
struct Decoded {
    rate: u32,
    channels: usize,
    interleaved: Vec<f32>,
    truncated: bool,
}

fn decode_source(source: Box<dyn MediaSource>, max_frames: usize) -> Result<Clip, DecodeError> {
    let decoded = read_track(source, max_frames)?;
    let stereo = to_stereo(&decoded.interleaved, decoded.channels);
    if stereo.is_empty() {
        return Err(DecodeError::Empty);
    }
    let mut samples = resample_to_engine_rate(&stereo, decoded.rate)?;
    let cap = max_frames.saturating_mul(CHANNELS);
    let truncated = decoded.truncated || samples.len() > cap;
    samples.truncate(cap);
    let mut clip = Clip::from_stereo(samples);
    clip.truncated = truncated;
    if clip.frames() == 0 {
        return Err(DecodeError::Empty);
    }
    Ok(clip)
}

/// Demuxes and decodes the default audio track, up to about `max_frames`
/// frames at the engine's rate.
fn read_track(source: Box<dyn MediaSource>, max_frames: usize) -> Result<Decoded, DecodeError> {
    let stream = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &Hint::new(),
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|_| DecodeError::Unsupported)?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or(DecodeError::NoAudioTrack)?;
    let track_id = track.id;
    let Some(CodecParameters::Audio(params)) = track.codec_params.clone() else {
        return Err(DecodeError::NoAudioTrack);
    };
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|_| DecodeError::Unsupported)?;
    let mut decoded = Decoded {
        rate: params.sample_rate.unwrap_or(0),
        channels: params.channels.as_ref().map_or(0, |c| c.count()),
        interleaved: Vec::new(),
        truncated: false,
    };
    let mut buffer: Vec<f32> = Vec::new();
    let mut last_error = String::new();
    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            // A stream that breaks off keeps what came before.
            Err(SymphoniaError::IoError(_)) => break,
            Err(SymphoniaError::ResetRequired) => break,
            Err(error) => {
                if decoded.interleaved.is_empty() {
                    return Err(DecodeError::Malformed(error.to_string()));
                }
                break;
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(audio) => {
                let spec = audio.spec();
                let (rate, channels) = (spec.rate(), spec.channels().count());
                if decoded.interleaved.is_empty() {
                    decoded.rate = rate;
                    decoded.channels = channels;
                } else if (rate, channels) != (decoded.rate, decoded.channels) {
                    // A format change mid-stream: keep the first part.
                    decoded.truncated = true;
                    break;
                }
                buffer.clear();
                audio.copy_to_vec_interleaved(&mut buffer);
                decoded.interleaved.extend_from_slice(&buffer);
                if source_frames(&decoded) > cap_in_source_frames(max_frames, decoded.rate) {
                    decoded.truncated = true;
                    break;
                }
            }
            // An undecodable packet is skipped: the rest may play.
            Err(SymphoniaError::DecodeError(error)) => last_error = error.to_owned(),
            Err(SymphoniaError::IoError(_)) => break,
            Err(error) => {
                last_error = error.to_string();
                break;
            }
        }
    }
    if decoded.interleaved.is_empty() {
        return Err(if last_error.is_empty() {
            DecodeError::Empty
        } else {
            DecodeError::Malformed(last_error)
        });
    }
    Ok(decoded)
}

fn source_frames(decoded: &Decoded) -> usize {
    decoded.interleaved.len() / decoded.channels.max(1)
}

/// The cap in frames at the source's rate, with a little room for the
/// resampler (the clip is cut exactly after resampling).
fn cap_in_source_frames(max_frames: usize, rate: u32) -> usize {
    let frames = max_frames as u128 * u128::from(rate) / u128::from(RATE);
    usize::try_from(frames)
        .unwrap_or(usize::MAX)
        .saturating_add(RESAMPLE_CHUNK)
}

/// Interleaved samples of `channels` channels to interleaved stereo: mono
/// is copied to both sides, stereo is kept, more channels keep their front
/// left and right with the centre (third channel) at −3 dB on both sides,
/// scaled so a full-scale input stays within `[-1, 1]`.
pub fn to_stereo(interleaved: &[f32], channels: usize) -> Vec<f32> {
    if channels == 0 {
        return Vec::new();
    }
    let frames = interleaved.chunks_exact(channels);
    match channels {
        1 => frames.flat_map(|frame| [frame[0], frame[0]]).collect(),
        2 => frames.flat_map(|frame| [frame[0], frame[1]]).collect(),
        _ => {
            let centre = std::f32::consts::FRAC_1_SQRT_2;
            let scale = 1.0 / (1.0 + centre);
            frames
                .flat_map(|frame| {
                    let c = frame[2] * centre;
                    [(frame[0] + c) * scale, (frame[1] + c) * scale]
                })
                .collect()
        }
    }
}

/// Interleaved stereo at `rate` to interleaved stereo at [`crate::RATE`].
fn resample_to_engine_rate(stereo: &[f32], rate: u32) -> Result<Vec<f32>, DecodeError> {
    if rate == RATE {
        return Ok(stereo.to_vec());
    }
    let frames = stereo.len() / CHANNELS;
    let input = InterleavedSlice::new(stereo, CHANNELS, frames)
        .map_err(|error| DecodeError::Malformed(error.to_string()))?;
    let mut resampler = Fft::<f32>::new(
        rate as usize,
        RATE as usize,
        RESAMPLE_CHUNK,
        CHANNELS,
        FixedSync::Input,
    )
    .map_err(|error| DecodeError::Malformed(error.to_string()))?;
    let output = resampler
        .process_all(&input, frames, None)
        .map_err(|error| DecodeError::Malformed(error.to_string()))?;
    Ok(output.take_data())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const TONE: &[u8] = include_bytes!("../tests/fixtures/tone-440-mono-44k1.mp3");

    #[test]
    fn the_cap_is_counted_at_the_source_rate_with_room_for_the_resampler() {
        assert_eq!(
            cap_in_source_frames(48_000, 44_100),
            44_100 + RESAMPLE_CHUNK
        );
        assert_eq!(
            cap_in_source_frames(48_000, 48_000),
            48_000 + RESAMPLE_CHUNK
        );
        assert_eq!(cap_in_source_frames(4_800, 96_000), 9_600 + RESAMPLE_CHUNK);
        assert_eq!(cap_in_source_frames(usize::MAX, 384_000), usize::MAX);
    }

    #[test]
    fn source_frames_count_frames_not_samples() {
        let decoded = |channels| Decoded {
            rate: 48_000,
            channels,
            interleaved: vec![0.0; 12],
            truncated: false,
        };
        assert_eq!(source_frames(&decoded(2)), 6);
        assert_eq!(source_frames(&decoded(3)), 4);
        assert_eq!(source_frames(&decoded(0)), 12);
    }

    #[test]
    fn a_capped_read_stops_soon_after_the_cap() {
        let whole = read_track(Box::new(Cursor::new(TONE.to_vec())), max_frames()).unwrap();
        assert!(!whole.truncated);
        let (rate, channels) = (whole.rate, whole.channels);
        assert_eq!((rate, channels), (44_100, 1));
        let cap = 4_800;
        let read = read_track(Box::new(Cursor::new(TONE.to_vec())), cap).unwrap();
        assert!(read.truncated);
        let frames = source_frames(&read);
        let limit = cap_in_source_frames(cap, rate);
        // It stops at the first packet past the cap (an MP3 packet holds 1152 frames).
        assert!(
            frames > limit && frames <= limit + 1152,
            "{frames} frames read"
        );
        assert!(source_frames(&whole) > 4 * frames);
    }

    #[test]
    fn a_file_that_ends_right_at_the_cap_is_whole() {
        let whole = read_track(Box::new(Cursor::new(TONE.to_vec())), max_frames()).unwrap();
        let (frames, rate) = (source_frames(&whole), whole.rate);
        let read_with = |limit: usize| {
            // Bounded, so a wrong cap fails here instead of searching forever.
            let cap = (0..=4 * limit)
                .find(|&cap| cap_in_source_frames(cap, rate) == limit)
                .expect("no cap reads exactly that many frames");
            read_track(Box::new(Cursor::new(TONE.to_vec())), cap).unwrap()
        };
        let exact = read_with(frames);
        assert!(!exact.truncated);
        assert_eq!(source_frames(&exact), frames);
        assert!(read_with(frames - 1).truncated);
    }

    #[test]
    fn a_zero_rate_is_refused_not_resampled() {
        assert!(matches!(
            resample_to_engine_rate(&[0.1; 2048], 0),
            Err(DecodeError::Malformed(_))
        ));
    }
}
