//! The soundboard mixer: the sounds playing, summed into interleaved stereo
//! at [`crate::RATE`].
//!
//! - [`Mode::Cut`]: a new sound stops the others; [`Mode::Overlap`]: they
//!   play together (at most [`MAX_VOICES`], the oldest goes first). In both
//!   modes a sound played again restarts: its older voice fades out.
//! - Stopping, cutting and pausing fade the sound out over [`FADE_FRAMES`],
//!   resuming fades it back in, so nothing clicks. A sound starts as it is.
//! - [`Mixer::replay`] starts the last sound played again from its start.
//! - The output is always finite and within `[-1, 1]`.
//!
//! Fades are computed from frame counters, never accumulated, so the mix
//! does not depend on how the caller splits its renders.

use std::sync::Arc;

use crate::decode::{sanitize, Clip};
use crate::{CHANNELS, RATE};

/// Fade length of a stop, a cut, a pause and a resume (5 ms).
pub const FADE_FRAMES: usize = 240;
/// Sounds playing at once in [`Mode::Overlap`].
pub const MAX_VOICES: usize = 16;
/// Highest gain of one sound (200 %).
pub const MAX_GAIN: f32 = 2.0;

/// What a new sound does to the ones playing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// It stops them.
    #[default]
    Cut,
    /// It plays with them.
    Overlap,
}

/// One sound of [`Mixer::playback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceState {
    pub item_id: String,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub paused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Playing,
    /// Fading in after a pause.
    Resuming,
    /// Fading out before a pause.
    Pausing,
    Paused,
    /// Fading out before it goes.
    Stopping,
}

#[derive(Debug, Clone)]
struct Voice {
    item_id: String,
    clip: Arc<Clip>,
    gain: f32,
    /// Next frame of the clip.
    position: usize,
    state: State,
    /// Level the current fade started from and goes to.
    fade_from: f32,
    fade_to: f32,
    /// Frames of the current fade done.
    fade_done: usize,
}

impl Voice {
    fn level(&self) -> f32 {
        match self.state {
            State::Playing => 1.0,
            State::Paused => 0.0,
            State::Resuming | State::Pausing | State::Stopping => {
                let progress = self.fade_done as f32 / FADE_FRAMES as f32;
                self.fade_from + (self.fade_to - self.fade_from) * progress
            }
        }
    }

    /// Starts a fade towards `state` from the current level.
    fn fade(&mut self, state: State, to: f32) {
        self.fade_from = self.level();
        self.fade_to = to;
        self.fade_done = 0;
        self.state = state;
    }

    fn live(&self) -> bool {
        self.state != State::Stopping
    }

    fn running(&self) -> bool {
        matches!(self.state, State::Playing | State::Resuming)
    }
}

#[derive(Debug, Clone)]
struct Last {
    item_id: String,
    clip: Arc<Clip>,
    gain: f32,
}

/// The sounds playing.
#[derive(Debug, Default)]
pub struct Mixer {
    mode: Mode,
    voices: Vec<Voice>,
    last: Option<Last>,
}

fn bounded_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(0.0, MAX_GAIN)
    } else {
        0.0
    }
}

impl Mixer {
    pub fn new(mode: Mode) -> Mixer {
        Mixer {
            mode,
            voices: Vec::new(),
            last: None,
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Applies to the next sounds; the ones playing keep playing.
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    /// Starts `clip` from its start, at `gain` (bounded to `0..=MAX_GAIN`).
    pub fn play(&mut self, item_id: &str, clip: Arc<Clip>, gain: f32) {
        let gain = bounded_gain(gain);
        let cut = self.mode == Mode::Cut;
        self.stop_where(|voice| cut || voice.item_id == item_id);
        self.voices.push(Voice {
            item_id: item_id.to_owned(),
            clip: Arc::clone(&clip),
            gain,
            position: 0,
            state: State::Playing,
            fade_from: 1.0,
            fade_to: 1.0,
            fade_done: 0,
        });
        // Over the cap: the oldest fade out.
        let live = self.voices.iter().filter(|voice| voice.live()).count();
        let extra = live.saturating_sub(MAX_VOICES);
        for voice in self
            .voices
            .iter_mut()
            .filter(|voice| voice.live())
            .take(extra)
        {
            voice.fade(State::Stopping, 0.0);
        }
        self.drop_silent();
        self.last = Some(Last {
            item_id: item_id.to_owned(),
            clip,
            gain,
        });
    }

    /// Fades out the live voices `which` selects (a paused one just goes).
    fn stop_where(&mut self, which: impl Fn(&Voice) -> bool) {
        for voice in self.voices.iter_mut().filter(|voice| voice.live()) {
            if which(voice) {
                voice.fade(State::Stopping, 0.0);
            }
        }
        self.drop_silent();
    }

    /// Drops the voices that fade out from silence.
    fn drop_silent(&mut self) {
        self.voices
            .retain(|voice| !(voice.state == State::Stopping && voice.fade_from == 0.0));
    }

    /// Fades every sound out.
    pub fn stop(&mut self) {
        self.stop_where(|_| true);
    }

    /// Fades out the sounds of `item_id` and forgets it as the last sound
    /// (it left the soundboard).
    pub fn forget(&mut self, item_id: &str) {
        self.stop_where(|voice| voice.item_id == item_id);
        if self
            .last
            .as_ref()
            .is_some_and(|last| last.item_id == item_id)
        {
            self.last = None;
        }
    }

    /// Pauses every sound playing, or resumes the paused ones when none is
    /// playing.
    pub fn pause_toggle(&mut self) {
        if self.voices.iter().any(Voice::running) {
            for voice in self.voices.iter_mut().filter(|voice| voice.running()) {
                voice.fade(State::Pausing, 0.0);
            }
        } else {
            for voice in &mut self.voices {
                if matches!(voice.state, State::Paused | State::Pausing) {
                    voice.fade(State::Resuming, 1.0);
                }
            }
        }
    }

    /// Starts the last sound played again from its start (as [`Mixer::play`]
    /// would); `false` when no sound was played yet.
    pub fn replay(&mut self) -> bool {
        let Some(last) = self.last.clone() else {
            return false;
        };
        self.play(&last.item_id, last.clip, last.gain);
        true
    }

    /// The last sound started.
    pub fn last_item(&self) -> Option<&str> {
        self.last.as_ref().map(|last| last.item_id.as_str())
    }

    /// Writes the next `out.len() / 2` frames of the mix into `out`.
    pub fn render(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        for voice in &mut self.voices {
            let samples = voice.clip.samples();
            for frame in out.as_chunks_mut::<CHANNELS>().0.iter_mut() {
                if voice.state == State::Paused {
                    break;
                }
                let at = voice.position * CHANNELS;
                let (Some(&left), Some(&right)) = (samples.get(at), samples.get(at + 1)) else {
                    break;
                };
                let gain = voice.gain * voice.level();
                frame[0] += left * gain;
                frame[1] += right * gain;
                voice.position += 1;
                if voice.state != State::Playing {
                    voice.fade_done += 1;
                    if voice.fade_done >= FADE_FRAMES {
                        voice.state = match voice.state {
                            State::Resuming => State::Playing,
                            State::Pausing => State::Paused,
                            other => other,
                        };
                        if voice.state == State::Stopping {
                            break;
                        }
                    }
                }
            }
        }
        self.voices.retain(|voice| {
            let ended = voice.position >= voice.clip.frames();
            let stopped = voice.state == State::Stopping && voice.fade_done >= FADE_FRAMES;
            !(ended || stopped)
        });
        for sample in out.iter_mut() {
            *sample = sanitize(*sample);
        }
    }

    /// A sound is audible (playing, or fading in or out).
    pub fn is_active(&self) -> bool {
        self.voices.iter().any(|voice| voice.state != State::Paused)
    }

    /// The sounds playing or paused, oldest first (the ones fading out
    /// after a stop or a cut are left out).
    pub fn playback(&self) -> Vec<VoiceState> {
        self.voices
            .iter()
            .filter(|voice| voice.live())
            .map(|voice| VoiceState {
                item_id: voice.item_id.clone(),
                position_ms: voice.position as u64 * 1000 / u64::from(RATE),
                duration_ms: voice.clip.duration_ms(),
                paused: matches!(voice.state, State::Paused | State::Pausing),
            })
            .collect()
    }
}
