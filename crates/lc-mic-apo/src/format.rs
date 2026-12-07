//! Format negotiation and buffer bounds, without OS types (tested on every
//! OS).
//!
//! The APO never changes the format: its output is its input plus the
//! soundboard. It mixes into 32-bit float streams, the engine's processing
//! format, and copies any other uncompressed stream unchanged, so an
//! unusual format can never break the microphone.

use lc_mic_ring::{MAX_CHANNELS, MAX_RATE, MIN_RATE};

/// Largest sample container the APO copies (bytes).
const MAX_CONTAINER_BYTES: u32 = 8;

/// The fields of an `UNCOMPRESSEDAUDIOFORMAT` (plus the compression flag of
/// its `IAudioMediaType`) that the APO looks at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Format {
    pub compressed: bool,
    /// `guidFormatType` is `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
    pub float: bool,
    pub container_bytes: u32,
    pub valid_bits: u32,
    pub channels: u32,
    pub rate: f32,
}

/// Answer to `IsInputFormatSupported` / `IsOutputFormatSupported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Negotiation {
    /// `S_OK`: the requested format, as is.
    Accept,
    /// `S_FALSE`: the opposite format instead (input and output must match).
    SuggestOpposite,
    /// `APOERR_FORMAT_NOT_SUPPORTED`.
    Reject,
}

impl Format {
    /// Bytes of one frame, when the APO can carry the format at all.
    pub fn frame_bytes(&self) -> Option<usize> {
        let carried = !self.compressed
            && (1..=MAX_CHANNELS).contains(&self.channels)
            && (1..=MAX_CONTAINER_BYTES).contains(&self.container_bytes)
            && self.rate.is_finite()
            && self.rate > 0.0;
        if !carried {
            return None;
        }
        usize::try_from(self.container_bytes.checked_mul(self.channels)?).ok()
    }

    /// Sample rate as an integer the mic ring supports, if any.
    pub fn ring_rate(&self) -> Option<u32> {
        let rate = self.rate;
        let integral = rate.is_finite() && rate.fract() == 0.0;
        // `as` saturates; the range check below rejects what it clamps.
        let hz = rate as u32;
        (integral && (MIN_RATE..=MAX_RATE).contains(&hz)).then_some(hz)
    }

    /// True when the APO mixes the soundboard into this format: 32-bit
    /// float at a rate the ring supports. Other formats pass unchanged.
    pub fn mixes(&self) -> bool {
        self.float
            && self.container_bytes == 4
            && self.frame_bytes().is_some()
            && self.ring_rate().is_some()
    }
}

/// `requested` is the format the engine proposes for one side, `opposite`
/// the one already chosen for the other side (if any).
pub fn negotiate(requested: Option<&Format>, opposite: Option<&Format>) -> Negotiation {
    match (requested, opposite) {
        (None, _) => Negotiation::Reject,
        (Some(requested), Some(opposite)) if requested != opposite => {
            if opposite.frame_bytes().is_some() {
                Negotiation::SuggestOpposite
            } else {
                Negotiation::Reject
            }
        }
        (Some(requested), _) => {
            if requested.frame_bytes().is_some() {
                Negotiation::Accept
            } else {
                Negotiation::Reject
            }
        }
    }
}

/// What `LockForProcess` fixed for the stream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Locked {
    pub format: Format,
    pub frame_bytes: usize,
    /// Most frames one call may carry: the smaller of both connections.
    pub max_frames: u32,
    /// Mix rate and channel count, when the APO mixes this format.
    pub mix: Option<(u32, u32)>,
}

impl Locked {
    /// `None` when the two sides differ or the format cannot be carried:
    /// the engine only locks formats the negotiation accepted.
    pub fn new(input: &Format, output: &Format, max_in: u32, max_out: u32) -> Option<Locked> {
        if input != output {
            return None;
        }
        let frame_bytes = input.frame_bytes()?;
        let mix = input
            .mixes()
            .then(|| input.ring_rate().map(|rate| (rate, input.channels)))
            .flatten();
        Some(Locked {
            format: *input,
            frame_bytes,
            max_frames: max_in.min(max_out),
            mix,
        })
    }

    /// Frames of one call: the valid count, never more than the buffers hold.
    pub fn frames(&self, valid: u32) -> u32 {
        valid.min(self.max_frames)
    }

    /// Bytes of `frames` frames (`frames` already capped by `frames`).
    pub fn bytes(&self, frames: u32) -> usize {
        usize::try_from(frames)
            .ok()
            .and_then(|f| f.checked_mul(self.frame_bytes))
            .unwrap_or(0)
    }

    /// Interleaved `f32` samples of `frames` frames, when mixing.
    pub fn samples(&self, frames: u32) -> usize {
        match self.mix {
            Some((_, channels)) => {
                usize::try_from(u64::from(frames).saturating_mul(u64::from(channels))).unwrap_or(0)
            }
            None => 0,
        }
    }
}
