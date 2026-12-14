//! A board file to 48 kHz stereo `f32`, every sample finite and within
//! `[-1, 1]`: as it is read ([`decode_stream`], what the soundboard plays,
//! holding nothing but the block being worked on), or whole into a
//! [`Clip`] ([`decode_bytes`], for short sounds and the tests).
//!
//! The server normalises board media to MP3 (audio) and MP4 with AAC
//! (video), and sends the soundboard the sound track of a video alone as
//! ADTS, so only those are built: the MP3 and ADTS readers, the ISO/MP4
//! reader, the MP3 and AAC-LC decoders, and ID3v2 (MP3 files start with a
//! tag). The default audio track is used, whatever comes before it (a
//! video's picture track). A [`Clip`] is capped at [`MAX_CLIP_SECONDS`]:
//! the rest of a longer file is left out ([`Clip::truncated`]); a stream
//! has no cap. A packet that fails to decode is skipped; a stream that
//! breaks off keeps what came before.

use std::fs::File;
use std::io::Cursor;
use std::path::Path;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;

use crate::{CHANNELS, RATE};

/// What [`decode_stream`] reads: bytes as they come, seekable or not
/// (a source that cannot seek wraps in [`ReadOnlySource`]).
pub use symphonia::core::io::{MediaSource, ReadOnlySource};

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

/// Decodes a whole file.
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
    let mut decoded = Decoded {
        rate: 0,
        channels: 0,
        interleaved: Vec::new(),
        truncated: false,
    };
    let end = decode_track(source, |rate, channels, block| {
        decoded.rate = rate;
        decoded.channels = channels;
        decoded.interleaved.extend_from_slice(block);
        if source_frames(&decoded) > cap_in_source_frames(max_frames, decoded.rate) {
            decoded.truncated = true;
            return Flow::Stop;
        }
        Flow::More
    })?;
    decoded.truncated |= end.format_changed;
    Ok(decoded)
}

/// What a consumer of decoded audio does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// It takes more.
    More,
    /// It wants no more: decoding stops there.
    Stop,
}

/// How [`decode_track`] ended, when it gave some sound.
#[derive(Debug, Clone, Copy, Default)]
struct TrackEnd {
    /// The rate or the channels changed mid-stream: only the first part was
    /// given.
    format_changed: bool,
    /// The consumer stopped it.
    stopped: bool,
}

/// Demuxes and decodes the default audio track of `source`, handing each
/// decoded block (interleaved, at the source's rate and channels) to
/// `on_block` as it comes. A packet that fails to decode is skipped; a
/// stream that breaks off keeps what came before; a change of rate or
/// channels ends the track there. Errors only when no sound came at all.
fn decode_track(
    source: Box<dyn MediaSource>,
    mut on_block: impl FnMut(u32, usize, &[f32]) -> Flow,
) -> Result<TrackEnd, DecodeError> {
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
    let mut end = TrackEnd::default();
    // Rate and channels of the first block that held sound.
    let mut format_of_sound: Option<(u32, usize)> = None;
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
                if format_of_sound.is_none() {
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
                let block_format = (spec.rate(), spec.channels().count());
                if format_of_sound.is_some_and(|first| first != block_format) {
                    // A format change mid-stream: keep the first part.
                    end.format_changed = true;
                    break;
                }
                buffer.clear();
                audio.copy_to_vec_interleaved(&mut buffer);
                if buffer.is_empty() {
                    continue;
                }
                format_of_sound = Some(block_format);
                if on_block(block_format.0, block_format.1, &buffer) == Flow::Stop {
                    end.stopped = true;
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
    if format_of_sound.is_none() {
        return Err(if last_error.is_empty() {
            DecodeError::Empty
        } else {
            DecodeError::Malformed(last_error)
        });
    }
    Ok(end)
}

/// How [`decode_stream`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamEnd {
    /// Frames at [`crate::RATE`] handed to the sink.
    pub frames: usize,
    /// The sink stopped it before the end of the file.
    pub stopped: bool,
}

/// Decodes `source` as it is read, handing the sink blocks of interleaved
/// stereo at [`crate::RATE`] (finite and within `[-1, 1]`) as they come,
/// so that nothing but the block being worked on is held: a sound plays
/// while its file still arrives, and a file of any length takes the same
/// memory. The blocks, joined, are what [`decode_bytes`] gives for the
/// same file (without its cap). A sink that answers [`Flow::Stop`] ends it
/// at once.
pub fn decode_stream(
    source: Box<dyn MediaSource>,
    sink: &mut dyn FnMut(&[f32]) -> Flow,
) -> Result<StreamEnd, DecodeError> {
    let mut resampler: Option<StreamResampler> = None;
    let mut failure: Option<DecodeError> = None;
    let mut stereo: Vec<f32> = Vec::new();
    let end = decode_track(source, |rate, channels, block| {
        let resampler = match resampler.as_mut() {
            Some(resampler) => resampler,
            None => match StreamResampler::new(rate) {
                Ok(created) => resampler.insert(created),
                Err(error) => {
                    failure = Some(error);
                    return Flow::Stop;
                }
            },
        };
        stereo.clear();
        stereo.extend(to_stereo(block, channels));
        match resampler.push(&stereo, sink) {
            Ok(flow) => flow,
            Err(error) => {
                failure = Some(error);
                Flow::Stop
            }
        }
    })?;
    if let Some(error) = failure {
        return Err(error);
    }
    let Some(mut resampler) = resampler else {
        return Err(DecodeError::Empty);
    };
    if end.stopped {
        return Ok(StreamEnd {
            frames: resampler.frames_out,
            stopped: true,
        });
    }
    let stopped = resampler.finish(sink)? == Flow::Stop;
    Ok(StreamEnd {
        frames: resampler.frames_out,
        stopped,
    })
}

/// Interleaved stereo at a source rate to interleaved stereo at
/// [`crate::RATE`], block by block: the same samples as
/// [`resample_to_engine_rate`] over the whole, delivered as they are
/// ready (the resampler's delay is dropped, the end is padded and cut to
/// the exact length).
struct StreamResampler {
    /// `None` at the engine's own rate: blocks go through as they are.
    fft: Option<Fft<f32>>,
    /// Input not resampled yet: more than one chunk is never kept, and one
    /// is always kept back until [`StreamResampler::finish`] (as
    /// `process_all` leaves its last chunk to the partial call).
    pending: Vec<f32>,
    /// Scratch input of one chunk, and output of one chunk.
    chunk_in: Vec<f32>,
    chunk_out: Vec<f32>,
    /// Output frames still to drop (the resampler's delay).
    to_trim: usize,
    frames_in: usize,
    frames_out: usize,
}

impl StreamResampler {
    fn new(rate: u32) -> Result<StreamResampler, DecodeError> {
        let fft = if rate == RATE {
            None
        } else {
            Some(
                Fft::<f32>::new(
                    rate as usize,
                    RATE as usize,
                    RESAMPLE_CHUNK,
                    CHANNELS,
                    FixedSync::Input,
                )
                .map_err(|error| DecodeError::Malformed(error.to_string()))?,
            )
        };
        let to_trim = fft.as_ref().map_or(0, |fft| fft.output_delay());
        Ok(StreamResampler {
            fft,
            pending: Vec::new(),
            chunk_in: Vec::new(),
            chunk_out: Vec::new(),
            to_trim,
            frames_in: 0,
            frames_out: 0,
        })
    }

    /// Takes `stereo` and hands the sink what is ready.
    fn push(
        &mut self,
        stereo: &[f32],
        sink: &mut dyn FnMut(&[f32]) -> Flow,
    ) -> Result<Flow, DecodeError> {
        let frames = stereo.len() / CHANNELS;
        self.frames_in += frames;
        let Some(chunk) = self.fft.as_ref().map(|fft| fft.input_frames_next()) else {
            let whole = &stereo[..frames * CHANNELS];
            self.frames_out += frames;
            return Ok(sink(&sanitized(whole)));
        };
        self.pending.extend_from_slice(&stereo[..frames * CHANNELS]);
        while self.pending.len() / CHANNELS > chunk {
            let flow = self.process(chunk, None, usize::MAX, sink)?;
            self.pending.drain(..chunk * CHANNELS);
            if flow == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        Ok(Flow::More)
    }

    /// Resamples what is left and pads the end, so that the output holds
    /// exactly `ceil(ratio × input)` frames.
    fn finish(&mut self, sink: &mut dyn FnMut(&[f32]) -> Flow) -> Result<Flow, DecodeError> {
        let Some(fft) = self.fft.as_ref() else {
            return Ok(Flow::More);
        };
        let expected = (fft.resample_ratio() * self.frames_in as f64).ceil() as usize;
        let left = self.pending.len() / CHANNELS;
        if left > 0 {
            if self.process(left, Some(left), expected, sink)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
            self.pending.clear();
        }
        while self.frames_out < expected {
            if self.process(0, Some(0), expected, sink)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        Ok(Flow::More)
    }

    /// Resamples the first `frames` pending frames (a partial chunk when
    /// `partial` says so), drops what is left of the delay and hands the
    /// sink the output, never past `limit` frames in all.
    fn process(
        &mut self,
        frames: usize,
        partial: Option<usize>,
        limit: usize,
        sink: &mut dyn FnMut(&[f32]) -> Flow,
    ) -> Result<Flow, DecodeError> {
        let Some(fft) = self.fft.as_mut() else {
            return Ok(Flow::More);
        };
        let malformed = |error: &dyn std::fmt::Display| DecodeError::Malformed(error.to_string());
        self.chunk_in.clear();
        self.chunk_in
            .extend_from_slice(&self.pending[..frames * CHANNELS]);
        let input = InterleavedSlice::new(&self.chunk_in[..], CHANNELS, frames)
            .map_err(|error| malformed(&error))?;
        let out_frames = fft.output_frames_max();
        self.chunk_out.resize(out_frames * CHANNELS, 0.0);
        let mut output = InterleavedSlice::new_mut(&mut self.chunk_out[..], CHANNELS, out_frames)
            .map_err(|error| malformed(&error))?;
        let indexing = Indexing {
            partial_len: partial,
            ..Indexing::default()
        };
        let (_, produced) = fft
            .process_into_buffer(&input, &mut output, Some(&indexing))
            .map_err(|error| malformed(&error))?;
        let dropped = produced.min(self.to_trim);
        self.to_trim -= dropped;
        let kept = (produced - dropped).min(limit.saturating_sub(self.frames_out));
        if kept == 0 {
            return Ok(Flow::More);
        }
        self.frames_out += kept;
        let block = sanitized(&self.chunk_out[dropped * CHANNELS..(dropped + kept) * CHANNELS]);
        Ok(sink(&block))
    }
}

/// A copy of `samples`, each made finite and bounded.
fn sanitized(samples: &[f32]) -> Vec<f32> {
    samples.iter().map(|sample| sanitize(*sample)).collect()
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
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use proptest::prelude::*;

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

    // The stream's resampler against `process_all` (what `decode_bytes`
    // uses): the same samples, however the input is cut into blocks.

    /// Rates a board file can come at (48 kHz goes through as it is).
    const RATES: [u32; 9] = [
        8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000,
    ];

    /// `frames` of interleaved stereo within ±0.9: a tone on the left,
    /// noise from `seed` on the right.
    fn signal(frames: usize, seed: u32) -> Vec<f32> {
        let mut state = seed | 1;
        let mut out = Vec::with_capacity(frames * CHANNELS);
        for i in 0..frames {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            out.push(0.6 * (i as f32 * 0.07).sin());
            out.push((state as f32 / u32::MAX as f32 * 2.0 - 1.0) * 0.9);
        }
        out
    }

    /// `stereo` resampled whole, as `decode_bytes` does, made bounded.
    fn whole(rate: u32, stereo: &[f32]) -> Vec<f32> {
        sanitized(&resample_to_engine_rate(stereo, rate).unwrap())
    }

    /// `stereo` through a [`StreamResampler`] in blocks of the sizes
    /// `blocks` gives (frames, cycled; not empty), then finished: what the
    /// sink got, every block checked on the way.
    fn streamed(rate: u32, stereo: &[f32], blocks: &[usize]) -> Vec<f32> {
        let mut resampler = StreamResampler::new(rate).unwrap();
        let mut out = Vec::new();
        let mut sink = |block: &[f32]| {
            assert!(
                !block.is_empty() && block.len().is_multiple_of(CHANNELS),
                "a block of {} samples",
                block.len()
            );
            out.extend_from_slice(block);
            Flow::More
        };
        let mut sizes = blocks.iter().copied().cycle();
        let mut rest = stereo;
        while !rest.is_empty() {
            let size = sizes.next().expect("no block sizes").max(1);
            let take = (size * CHANNELS).min(rest.len());
            assert_eq!(
                resampler.push(&rest[..take], &mut sink).unwrap(),
                Flow::More
            );
            rest = &rest[take..];
        }
        assert_eq!(resampler.finish(&mut sink).unwrap(), Flow::More);
        assert_eq!(resampler.frames_in, stereo.len() / CHANNELS);
        assert_eq!(resampler.frames_out * CHANNELS, out.len());
        out
    }

    fn assert_same(got: &[f32], want: &[f32], what: &str) {
        assert_eq!(
            got.len(),
            want.len(),
            "{what}: {} frames streamed, {} whole",
            got.len() / CHANNELS,
            want.len() / CHANNELS
        );
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            assert!(
                (g - w).abs() <= 1e-6,
                "{what}: sample {i} is {g} streamed, {w} whole"
            );
        }
    }

    #[test]
    fn the_stream_resamples_as_the_whole_at_the_chunk_boundaries() {
        // Around one chunk (1024 frames) and two: `process_all` keeps the
        // last chunk for its partial call even when it is whole.
        for rate in RATES {
            for frames in [0, 1, 2, 1023, 1024, 1025, 2047, 2048, 2049] {
                let stereo = signal(frames, rate ^ frames as u32);
                let want = whole(rate, &stereo);
                // The exact length: ceil(48 kHz / rate × frames).
                assert_eq!(
                    want.len() / CHANNELS,
                    (frames * RATE as usize).div_ceil(rate as usize),
                    "{frames} frames at {rate} Hz"
                );
                let cuts: [&[usize]; 6] = [
                    &[100_000],
                    &[1],
                    &[1024],
                    &[1023, 1025],
                    &[1025],
                    &[7, 1500, 3],
                ];
                for blocks in cuts {
                    let got = streamed(rate, &stereo, blocks);
                    let what = format!("{frames} frames at {rate} Hz in blocks of {blocks:?}");
                    assert_same(&got, &want, &what);
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn the_stream_resamples_as_the_whole_however_it_is_cut(
            rate in prop::sample::select(RATES.to_vec()),
            frames in prop_oneof![
                prop::sample::select(vec![0usize, 1, 1024, 1025, 2048]),
                0usize..6_000,
            ],
            blocks in prop::collection::vec(1usize..3_000, 1..12),
            seed in any::<u32>(),
        ) {
            let stereo = signal(frames, seed);
            let got = streamed(rate, &stereo, &blocks);
            let what = format!("{frames} frames at {rate} Hz in blocks of {blocks:?}");
            assert_same(&got, &whole(rate, &stereo), &what);
        }
    }

    #[test]
    fn at_the_engine_rate_blocks_go_through_at_once_unchanged() {
        let mut resampler = StreamResampler::new(RATE).unwrap();
        assert!(resampler.fft.is_none(), "no resampler at 48 kHz");
        let mut got: Vec<Vec<f32>> = Vec::new();
        let mut sink = |block: &[f32]| {
            got.push(block.to_vec());
            Flow::More
        };
        // Each block is handed on as it comes (nothing kept back), made
        // finite and bounded; an odd trailing sample is not a frame.
        let first = [2.0, f32::NAN, 0.5, -0.5, 0.25, 0.25, 0.9];
        assert_eq!(resampler.push(&first, &mut sink).unwrap(), Flow::More);
        assert_eq!(resampler.push(&[-3.0, 0.1], &mut sink).unwrap(), Flow::More);
        assert_eq!(resampler.finish(&mut sink).unwrap(), Flow::More);
        assert_eq!((resampler.frames_in, resampler.frames_out), (4, 4));
        assert_eq!(
            got,
            vec![vec![1.0, 0.0, 0.5, -0.5, 0.25, 0.25], vec![-1.0, 0.1]]
        );
    }

    #[test]
    fn a_sink_that_stops_is_not_called_again() {
        // In `push`: ten chunks at once, the first output stops it.
        let stereo = signal(10 * RESAMPLE_CHUNK, 7);
        let mut resampler = StreamResampler::new(44_100).unwrap();
        let mut calls = 0;
        let mut stop = |_: &[f32]| {
            calls += 1;
            Flow::Stop
        };
        assert_eq!(resampler.push(&stereo, &mut stop).unwrap(), Flow::Stop);
        assert_eq!(calls, 1, "push went on after a stop");

        // In `finish`: the partial chunk's output stops it, nothing is
        // pumped after.
        let mut resampler = StreamResampler::new(44_100).unwrap();
        let mut more = |_: &[f32]| Flow::More;
        resampler
            .push(&signal(RESAMPLE_CHUNK + 476, 9), &mut more)
            .unwrap();
        let mut calls = 0;
        let mut stop = |_: &[f32]| {
            calls += 1;
            Flow::Stop
        };
        assert_eq!(resampler.finish(&mut stop).unwrap(), Flow::Stop);
        assert_eq!(calls, 1, "finish went on after a stop");
    }

    #[test]
    fn a_zero_rate_is_refused_by_the_stream_too() {
        assert!(matches!(
            StreamResampler::new(0),
            Err(DecodeError::Malformed(_))
        ));
    }
}
