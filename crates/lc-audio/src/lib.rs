//! Soundboard audio engine of the LiveChat overlay, with no `unsafe` and no
//! OS code, so that every piece runs in the Linux tests.
//!
//! The overlay plays the sounds of the guild board into the user's own
//! microphone (through the microphone APO's ring, `lc-mic-ring`) and into
//! their headphones. Everything here works on 48 kHz stereo `f32`:
//!
//! - [`decode`]: a board file (MP3, AAC in MP4 or ADTS, the sound track of
//!   an MP4 video) to 48 kHz stereo (symphonia, rubato), as it is read
//!   ([`decode::decode_stream`]) or whole into a [`decode::Clip`];
//! - [`feed`]: the bounded ring a sound is fed through while it plays, the
//!   only memory a streamed sound takes;
//! - [`mixer`]: the [`mixer::Mixer`] (cut or overlap, pause, replay, gain per
//!   sound, short fades so nothing clicks);
//! - [`fill`]: the [`fill::FillController`], which keeps the microphone ring
//!   about 30 ms ahead of the APO, so the microphone's clock sets the pace;
//! - [`drift`] and [`stream`]: the headphones run on their own clock; the
//!   [`drift::DriftController`] nudges the monitor resampler so its buffer
//!   neither runs dry nor grows;
//! - [`select`]: random sound without repetition, next and previous sound;
//! - [`ptt`]: the push-to-talk key, held while a sound is audible;
//! - [`tap`]: a copy of the mix for the replay recorder, read without ever
//!   blocking the mixing loop;
//! - [`loudness`]: the loudness of the user's voice (BS.1770), learnt over
//!   the last minutes of speech, and [`loudness::SOUND_MIC_LUFS`], that of
//!   a board sound in the microphone;
//! - [`voicing`]: whether the microphone hears a voice (its periodicity),
//!   so that a noise is never learnt as the voice;
//! - [`levels`]: block levels in dBFS for the live meter, handed between
//!   threads without a lock;
//! - [`engine`]: the [`engine::Core`] that ties them together, one call per
//!   tick of the overlay's mixing thread, with the OS parts (QPC, WASAPI,
//!   `SendInput`) left to the caller.

pub mod decode;
pub mod drift;
pub mod engine;
pub mod feed;
pub mod fill;
pub mod levels;
pub mod loudness;
pub mod mixer;
pub mod ptt;
pub mod select;
pub mod stream;
pub mod tap;
pub mod voicing;

/// Sample rate of the whole engine: clips, mixer, tap.
pub const RATE: u32 = 48_000;
/// Interleaved channels of the engine (left, right).
pub const CHANNELS: usize = 2;
