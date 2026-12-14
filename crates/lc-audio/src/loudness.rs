//! Loudness of the user's voice, after ITU-R BS.1770 (the measure the
//! server's `loudnorm` uses on the sounds), on one (mono) channel.
//!
//! The voice is K-weighted ([`KWeighting`]), cut into blocks of 400 ms
//! every 100 ms, and each block's loudness is
//! `−0.691 + 10·log10(mean square)`. [`VoiceLoudness`] keeps the blocks of
//! the last ~3 minutes of speech. A block is speech when it stands 10 dB
//! over the microphone's noise floor ([`NoiseFloor`]), which also puts it
//! over the absolute gate (−70 LUFS). A phrase, a run of speech blocks, is
//! kept only once a pause (a block that is not speech) ends it, and only
//! up to 15 s: a steady noise never pauses, so it is never learned. Of a
//! phrase, only the voiced blocks are kept (a voice's periodicity in 60 ms
//! of the block at least, [`Voicing`]): a noise whose level moves, a
//! keyboard, never teaches anything, even when it stands out. The
//! estimate applies the relative gate (−10 LU below the mean of the kept
//! blocks) and averages what is left, so an open microphone nobody speaks
//! into teaches it nothing, and silences and background noise between
//! phrases do not lower it. [`integrated_lufs`] measures a whole signal the
//! same way, and [`mic_loudness`] a board sound as the microphone gets it.

use std::collections::VecDeque;

use crate::decode::Clip;
use crate::stream::downmix;
use crate::voicing::Voicing;
use crate::RATE;

/// Loudness of a board sound in the microphone when it was not measured
/// ([`mic_loudness`]): a correlated stereo sound normalised by the server
/// to −18 LUFS (read on both channels) reaches the mono microphone
/// (`(L + R) / 2`) near −21 LUFS; a mono one reaches it at −18.
pub const SOUND_MIC_LUFS: f32 = -21.0;

/// Offset of the BS.1770 loudness formula.
const LUFS_OFFSET: f64 = -0.691;
/// Blocks quieter than this are not speech.
const ABSOLUTE_GATE_LUFS: f64 = -70.0;
/// Blocks this far below the mean of the gated blocks are left out.
const RELATIVE_GATE_LU: f64 = -10.0;
/// Step between two blocks.
const HOP_SECONDS: f64 = 0.1;
/// Hops in one block (400 ms).
const BLOCK_HOPS: usize = 4;
/// Blocks kept in the window: 3 minutes of speech.
const WINDOW_BLOCKS: usize = 1800;
/// Speech needed before an estimate is given.
const MIN_SPEECH_SECONDS: f32 = 20.0;
/// Blocks the noise floor is read from: the last 10 s.
const FLOOR_BLOCKS: usize = 100;
/// The noise floor is the block of this rank among them, quietest first
/// (0): the third, so that a click or a dropout of 200 ms does not move it,
/// while a pause of 0.7 s in 10 s of talk is enough to read it.
const FLOOR_RANK: usize = 2;
/// A block is speech this far over the noise floor (so over −60 LUFS at
/// the lowest floor, above the absolute gate).
const SPEECH_OVER_FLOOR_DB: f64 = 10.0;
/// Fastest rise of the noise floor, per block (1 dB/s): the floor does not
/// jump to a noise that just started.
const FLOOR_RISE_DB: f64 = 0.1;
/// Highest noise floor: speech louder than −40 LUFS is always speech,
/// however little the user pauses. A noise louder than that never lets a
/// phrase end, so nothing is learned over it.
const FLOOR_MAX_LUFS: f64 = -50.0;
/// Lowest noise floor (digital silence reads −∞).
const FLOOR_MIN_LUFS: f64 = -70.0;
/// Longest phrase kept: 15 s of speech blocks without a pause. A longer run
/// is a steady noise (or a voice that never pauses), dropped whole.
const PHRASE_BLOCKS: usize = 150;
/// A block is voiced when at least this many of its 40 frames of 10 ms
/// are ([`Voicing`]): 60 ms in 400 ms, a short vowel, which a block of
/// speech nearly always holds and one that a phrase's edge fills only a
/// quarter of still does.
const VOICED_FRAMES: usize = 6;

/// Loudness of a mean square of K-weighted samples.
fn lufs(mean_square: f64) -> f64 {
    LUFS_OFFSET + 10.0 * mean_square.log10()
}

/// Loudness of blocks that passed the absolute gate (their mean squares),
/// after the relative gate; `None` without blocks.
fn gated_lufs(blocks: impl Iterator<Item = f64> + Clone) -> Option<f32> {
    let sum_count = |(sum, count): (f64, usize), mean_square: f64| (sum + mean_square, count + 1);
    let (sum, count) = blocks.clone().fold((0.0, 0), sum_count);
    if count == 0 {
        return None;
    }
    let gate = lufs(sum / count as f64) + RELATIVE_GATE_LU;
    let (sum, count) = blocks
        .filter(|&mean_square| lufs(mean_square) > gate)
        .fold((0.0, 0), sum_count);
    (count > 0).then(|| lufs(sum / count as f64) as f32)
}

/// BS.1770 integrated loudness of the whole of `mono` at `rate` Hz, in
/// LUFS: both gates, no minimum length; `None` when no block passes the
/// absolute gate (silence, or less than 400 ms).
pub fn integrated_lufs(mono: &[f32], rate: u32) -> Option<f32> {
    let mut blocks = Blocks::new(rate, false);
    let mut gated = Vec::new();
    blocks.push(mono, true, |mean_square, _| {
        if lufs(mean_square) > ABSOLUTE_GATE_LUFS {
            gated.push(mean_square);
        }
    });
    gated_lufs(gated.into_iter())
}

/// The microphone's noise floor, from the loudness of its recent blocks:
/// the third quietest of the last 10 s, bounded to `−70..=−50` LUFS. It
/// falls at once and rises by at most 1 dB/s. No allocation after
/// [`NoiseFloor::new`].
#[derive(Debug, Clone)]
pub struct NoiseFloor {
    /// Loudness of the last blocks, a ring of [`FLOOR_BLOCKS`].
    recent: [f64; FLOOR_BLOCKS],
    len: usize,
    next: usize,
    /// `None` before the first block.
    floor: Option<f64>,
}

impl Default for NoiseFloor {
    fn default() -> NoiseFloor {
        NoiseFloor::new()
    }
}

impl NoiseFloor {
    pub fn new() -> NoiseFloor {
        NoiseFloor {
            recent: [0.0; FLOOR_BLOCKS],
            len: 0,
            next: 0,
            floor: None,
        }
    }

    /// The floor now, in LUFS; `None` before the first block.
    pub fn floor(&self) -> Option<f64> {
        self.floor
    }

    /// Takes in the loudness of one more block (in LUFS; −∞ or NaN for
    /// silence).
    pub fn push(&mut self, block_lufs: f64) {
        let block_lufs = block_lufs.max(f64::NEG_INFINITY);
        self.recent[self.next] = block_lufs;
        self.next = (self.next + 1) % FLOOR_BLOCKS;
        self.len = (self.len + 1).min(FLOOR_BLOCKS);
        let mut sorted = self.recent;
        let recent = &mut sorted[..self.len];
        let rank = FLOOR_RANK.min(self.len - 1);
        let (_, low, _) = recent.select_nth_unstable_by(rank, f64::total_cmp);
        let target = low.clamp(FLOOR_MIN_LUFS, FLOOR_MAX_LUFS);
        // Down at once, up by at most `FLOOR_RISE_DB` a block.
        self.floor = Some(
            self.floor
                .map_or(target, |floor| (floor + FLOOR_RISE_DB).min(target)),
        );
    }

    /// A block of `block_lufs` is speech: 10 dB over the floor (the lowest
    /// before the first block).
    pub fn is_speech(&self, block_lufs: f64) -> bool {
        speech_over(self.floor.unwrap_or(FLOOR_MIN_LUFS), block_lufs)
    }
}

/// A block of `block_lufs` is speech over a noise floor of `floor`.
fn speech_over(floor: f64, block_lufs: f64) -> bool {
    block_lufs > floor + SPEECH_OVER_FLOOR_DB
}

/// Where [`VoiceLoudness`] is in the run of speech blocks.
#[derive(Debug, Clone, Copy)]
enum Run {
    /// Between phrases.
    Pause,
    /// In a phrase that began over a noise floor of `floor`, `blocks` long
    /// so far: its blocks are judged against that floor, which a steady
    /// noise cannot raise.
    Phrase { floor: f64, blocks: usize },
    /// A run longer than [`PHRASE_BLOCKS`]: dropped, until a block is not
    /// speech over the floor now.
    Dropped,
}

/// Loudness of `clip` (48 kHz stereo) as the microphone gets it: the mono
/// mix [`crate::stream::MicResampler`] sends, measured by
/// [`integrated_lufs`].
pub fn mic_loudness(clip: &Clip) -> Option<f32> {
    let mono: Vec<f32> = downmix(clip.samples()).collect();
    integrated_lufs(&mono, RATE)
}

/// [`mic_loudness`] of a sound measured as it plays, block after block of
/// 48 kHz stereo: the same value once the whole sound went through
/// [`SoundLoudness::push`], holding only the loudness of its blocks (ten
/// numbers a second), never its samples.
#[derive(Debug, Clone)]
pub struct SoundLoudness {
    blocks: Blocks,
    /// Mean squares of the blocks over the absolute gate.
    gated: Vec<f64>,
    mono: Vec<f32>,
}

impl Default for SoundLoudness {
    fn default() -> SoundLoudness {
        SoundLoudness::new()
    }
}

impl SoundLoudness {
    pub fn new() -> SoundLoudness {
        SoundLoudness {
            blocks: Blocks::new(RATE, false),
            gated: Vec::new(),
            mono: Vec::new(),
        }
    }

    /// Takes the next interleaved stereo frames of the sound.
    pub fn push(&mut self, stereo: &[f32]) {
        self.mono.clear();
        self.mono.extend(downmix(stereo));
        let gated = &mut self.gated;
        self.blocks.push(&self.mono, true, |mean_square, _| {
            if lufs(mean_square) > ABSOLUTE_GATE_LUFS {
                gated.push(mean_square);
            }
        });
    }

    /// The loudness of what was pushed (`None`: silence, or under 400 ms).
    pub fn value(&self) -> Option<f32> {
        gated_lufs(self.gated.iter().copied())
    }
}

/// One second-order section, transposed direct form II.
#[derive(Debug, Clone)]
pub(crate) struct Biquad {
    b: [f64; 3],
    /// `a1`, `a2` (with `a0` = 1).
    a: [f64; 2],
    z: [f64; 2],
}

impl Biquad {
    /// A section of coefficients `b` and `a` (`a1`, `a2`, with `a0` = 1).
    pub(crate) fn new(b: [f64; 3], a: [f64; 2]) -> Biquad {
        Biquad { b, a, z: [0.0; 2] }
    }

    pub(crate) fn process(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

/// The K-weighting filter of BS.1770 (a high shelf of about +4 dB above
/// ~1.7 kHz, then a high-pass at ~38 Hz), its coefficients worked out for
/// any sample rate with the formulas of libebur128.
#[derive(Debug, Clone)]
pub struct KWeighting {
    shelf: Biquad,
    high_pass: Biquad,
}

impl KWeighting {
    /// The filter for samples at `rate` Hz.
    pub fn new(rate: u32) -> KWeighting {
        let rate = f64::from(rate.max(1));

        let f0 = 1_681.974_450_955_533;
        let gain_db = 3.999_843_853_973_347;
        let q = 0.707_175_236_955_419_6;
        let k = (std::f64::consts::PI * f0 / rate).tan();
        let vh = 10f64.powf(gain_db / 20.0);
        let vb = vh.powf(0.499_666_774_154_541_6);
        let a0 = 1.0 + k / q + k * k;
        let shelf = Biquad {
            b: [
                (vh + vb * k / q + k * k) / a0,
                2.0 * (k * k - vh) / a0,
                (vh - vb * k / q + k * k) / a0,
            ],
            a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
            z: [0.0; 2],
        };

        let f0 = 38.135_470_876_024_44;
        let q = 0.500_327_037_323_877_3;
        let k = (std::f64::consts::PI * f0 / rate).tan();
        let a0 = 1.0 + k / q + k * k;
        let high_pass = Biquad {
            b: [1.0, -2.0, 1.0],
            a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
            z: [0.0; 2],
        };

        KWeighting { shelf, high_pass }
    }

    /// Filters one sample (a non-finite sample counts as silence).
    pub fn process(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() { f64::from(x) } else { 0.0 };
        self.high_pass.process(self.shelf.process(x)) as f32
    }
}

/// One hop of [`Blocks`].
#[derive(Debug, Clone, Copy)]
struct Hop {
    /// Sum of squares of its K-weighted samples.
    sum: f64,
    /// Whether all its samples were counted.
    counted: bool,
    /// Its voiced frames.
    voiced: usize,
}

/// K-weighted mono cut into 400 ms blocks every 100 ms.
#[derive(Debug, Clone)]
struct Blocks {
    filter: KWeighting,
    /// The periodicity of the samples, when the voiced frames are wanted.
    voicing: Option<Voicing>,
    /// Samples in one hop (100 ms).
    hop: usize,
    /// The hop being filled, and its samples so far.
    filling: Hop,
    filled: usize,
    /// The last hops.
    hops: VecDeque<Hop>,
}

/// A hop with nothing in it yet.
const EMPTY_HOP: Hop = Hop {
    sum: 0.0,
    counted: true,
    voiced: 0,
};

impl Blocks {
    /// Blocks of samples at `rate` Hz, with their voiced frames when
    /// `voicing` (none otherwise).
    fn new(rate: u32, voicing: bool) -> Blocks {
        Blocks {
            filter: KWeighting::new(rate),
            voicing: voicing.then(|| Voicing::new(rate)),
            hop: ((f64::from(rate) * HOP_SECONDS).round() as usize).max(1),
            filling: EMPTY_HOP,
            filled: 0,
            hops: VecDeque::with_capacity(BLOCK_HOPS),
        }
    }

    /// Filters `mono`; `block` gets the mean square and the voiced frames
    /// of every block made only of counted samples.
    fn push(&mut self, mono: &[f32], counted: bool, mut block: impl FnMut(f64, usize)) {
        for &x in mono {
            let y = f64::from(self.filter.process(x));
            if let Some(true) = self.voicing.as_mut().and_then(|voicing| voicing.push(x)) {
                self.filling.voiced += 1;
            }
            self.filling.sum += y * y;
            self.filling.counted &= counted;
            self.filled += 1;
            if self.filled == self.hop {
                if let Some((mean_square, voiced)) = self.end_hop() {
                    block(mean_square, voiced);
                }
            }
        }
    }

    fn end_hop(&mut self) -> Option<(f64, usize)> {
        if self.hops.len() == BLOCK_HOPS {
            self.hops.pop_front();
        }
        self.hops.push_back(self.filling);
        self.filling = EMPTY_HOP;
        self.filled = 0;
        if self.hops.len() < BLOCK_HOPS || !self.hops.iter().all(|hop| hop.counted) {
            return None;
        }
        let sum: f64 = self.hops.iter().map(|hop| hop.sum).sum();
        let voiced = self.hops.iter().map(|hop| hop.voiced).sum();
        Some((sum / (BLOCK_HOPS * self.hop) as f64, voiced))
    }
}

/// Loudness of the voice over a sliding window of about 3 minutes of
/// speech.
#[derive(Debug, Clone)]
pub struct VoiceLoudness {
    blocks: Blocks,
    /// The noise floor, read from every counted block.
    floor: NoiseFloor,
    run: Run,
    /// Mean squares of the voiced blocks of the phrase being heard, waiting
    /// for a pause; at most [`PHRASE_BLOCKS`], allocated once.
    phrase: Vec<f64>,
    /// Mean squares of the blocks of the phrases kept, oldest first.
    window: VecDeque<f64>,
}

impl VoiceLoudness {
    /// An empty window for mono samples at `rate` Hz.
    pub fn new(rate: u32) -> VoiceLoudness {
        VoiceLoudness {
            blocks: Blocks::new(rate, true),
            floor: NoiseFloor::new(),
            run: Run::Pause,
            phrase: Vec::with_capacity(PHRASE_BLOCKS),
            window: VecDeque::with_capacity(WINDOW_BLOCKS),
        }
    }

    /// Filters `mono`. Blocks made only of samples pushed with `counted`
    /// move the noise floor and the phrase; the others are filtered (the
    /// filters stay continuous) but left out, and neither end nor drop the
    /// phrase they fall in.
    pub fn push(&mut self, mono: &[f32], counted: bool) {
        let VoiceLoudness {
            blocks,
            floor,
            run,
            phrase,
            window,
        } = self;
        blocks.push(mono, counted, |mean_square, voiced| {
            let loudness = lufs(mean_square);
            let voiced = voiced >= VOICED_FRAMES;
            floor.push(loudness);
            // Only the voiced blocks of a phrase wait to be kept; the others
            // still make it longer.
            *run = match *run {
                Run::Pause if floor.is_speech(loudness) => {
                    if voiced {
                        phrase.push(mean_square);
                    }
                    Run::Phrase {
                        floor: floor.floor().unwrap_or(FLOOR_MIN_LUFS),
                        blocks: 1,
                    }
                }
                Run::Pause => Run::Pause,
                Run::Phrase {
                    floor: began,
                    blocks,
                } if speech_over(began, loudness) => {
                    if blocks == PHRASE_BLOCKS {
                        phrase.clear();
                        Run::Dropped
                    } else {
                        if voiced {
                            phrase.push(mean_square);
                        }
                        Run::Phrase {
                            floor: began,
                            blocks: blocks + 1,
                        }
                    }
                }
                Run::Phrase { .. } => {
                    for kept in phrase.drain(..) {
                        if window.len() == WINDOW_BLOCKS {
                            window.pop_front();
                        }
                        window.push_back(kept);
                    }
                    Run::Pause
                }
                Run::Dropped if floor.is_speech(loudness) => Run::Dropped,
                Run::Dropped => Run::Pause,
            };
        });
    }

    /// The samples now come at `rate` Hz, or after a gap: the filters and
    /// the block being cut start again, and the phrase they cut is dropped
    /// (its end was not heard), with its rest heard after the gap until a
    /// pause (its start was lost: a steady noise gets no new 15 s); the
    /// window and the floor stay.
    pub fn set_rate(&mut self, rate: u32) {
        self.blocks = Blocks::new(rate, true);
        self.phrase.clear();
        if !matches!(self.run, Run::Pause) {
            self.run = Run::Dropped;
        }
    }

    /// The loudness of the voice in LUFS, `None` before 20 s of speech.
    pub fn estimate(&self) -> Option<f32> {
        if self.speech_seconds() < MIN_SPEECH_SECONDS {
            return None;
        }
        gated_lufs(self.window.iter().copied())
    }

    /// Speech in the window, in seconds (one hop per block).
    pub fn speech_seconds(&self) -> f32 {
        (self.window.len() as f64 * HOP_SECONDS) as f32
    }
}
