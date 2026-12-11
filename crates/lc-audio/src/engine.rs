//! The engine's core: one [`Core::tick`] per wake-up of the overlay's
//! mixing thread (every few milliseconds, MMCSS priority), with the OS parts
//! left to the caller: the ring's [`View`] (the APO's shared section), the
//! headphones as a [`MonitorSink`] (WASAPI), the clocks, the push-to-talk
//! key (`SendInput`).
//!
//! Who sets the pace, in order:
//!
//! 1. the microphones, when applications read them through the APO: every
//!    reader of the section (one per processing mode of each microphone)
//!    has its own ring, [`FillController`] and [`MicResampler`] at its own
//!    rate; the mix is rendered once, when a reader asks for more, and goes
//!    to all of them, so each gets the whole sound and the slowest lags by
//!    at most [`MAX_BACKLOG_MS`]. The mix rendered for them also feeds the
//!    monitor buffer, and the [`DriftController`] keeps that buffer level
//!    against the headphones' clock;
//! 2. else the headphones: the mix is rendered as the device asks for it;
//! 3. else the wall clock, so sounds still move on and end.
//!
//! Every mixed block also goes to the recorder's tap, when one is attached,
//! stamped with the time it was mixed: the frames of one tick are spread
//! over the time before it, and stamps run on frame by frame as long as
//! they stay within [`TAP_REANCHOR_MS`] of that clock. When the engine has
//! nothing left to do, the block being filled ends with silence and goes
//! out, so no block holds the end of one sound and the start of the next.
//!
//! Previews ([`Core::preview`], the settings' test sound) play in a mixer of
//! their own: they reach the headphones at their gain, even when the sounds
//! are not monitored ([`Settings::monitor`]), and nothing else: never the
//! ring, the tap, the voice's mute or push-to-talk. Their level counts in
//! [`Core::sound_level`] as if they went to the microphone, and they keep
//! [`Core::is_audible`] up. While only a preview plays, the headphones (or
//! the wall clock) set the pace.

use std::collections::VecDeque;
use std::sync::Arc;

use lc_mic_ring::{
    beat, produce, set_gain, set_voice_muted, LiveSlot, SlotTrouble, SlotWatch, View,
    MAX_GAIN as MIC_MAX_GAIN,
};

use crate::drift::DriftController;
use crate::fill::{FillController, MAX_LEAD_MS};
use crate::levels::{mic_rms_dbfs, LevelCell};
use crate::mixer::{Mixer, Mode, MAX_GAIN};
use crate::ptt::{PttAction, PttMachine};
use crate::stream::{MicResampler, MonitorResampler};
use crate::tap::{frames_to_qpc, TapWriter};
use crate::{CHANNELS, RATE};

/// Frames rendered at a time (5 ms).
pub const RENDER_FRAMES: usize = 240;
/// Level the monitor buffer is kept at while the microphone sets the pace.
pub const MONITOR_LEAD_MS: u32 = 30;
/// Most of the mix the monitor buffer holds (an absent or stalled device).
pub const MONITOR_MAX_MS: u32 = 500;
/// Longest wall-clock step rendered at once (after a sleep or a stall).
pub const MAX_CLOCK_STEP_MS: u64 = 100;
/// The rings keep being fed (silence) this long after the last sound, so
/// the end of the sound leaves the microphone resamplers; longer by how far
/// the slowest reader lags behind the fastest.
pub const MIC_LINGER_MS: u64 = 40;
/// Most of the mix a reader's resampler holds for it: a reader whose clock
/// runs slower than the others' falls behind them, and past this its
/// oldest samples go (after two minutes of sound with clocks 2 000 ppm
/// apart, or as soon as its stream stops reading for that long).
pub const MAX_BACKLOG_MS: u32 = 2 * MAX_LEAD_MS;
/// Largest gap between the tap's running stamps and the clock before they
/// start again from the clock.
pub const TAP_REANCHOR_MS: u64 = 20;
/// Renders in a row that give the microphone resampler nothing before a
/// sample counts as silence (never with a working resampler).
const MAX_EMPTY_RENDERS: usize = 8;

/// The headphones.
pub trait MonitorSink {
    /// `(rate, channels)` of the device.
    fn format(&self) -> (u32, usize);
    /// Frames the device takes now.
    fn writable(&mut self) -> usize;
    /// Writes interleaved frames (`frames × channels` samples).
    fn write(&mut self, interleaved: &[f32]);
}

/// The engine's settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub mode: Mode,
    /// Gain of the sounds in the microphone (`0..=2`, applied by the APO).
    pub mic_gain: f32,
    /// Gain of the sounds in the headphones (`0..=2`).
    pub monitor_gain: f32,
    /// Gain of the previews in the headphones (`0..=2`).
    pub preview_gain: f32,
    /// The sounds go to the headphones too (previews always do).
    pub monitor: bool,
    /// Mutes the voice while a sound is audible.
    pub mute_voice: bool,
    /// Holds the push-to-talk key while a sound is audible.
    pub ptt: bool,
    /// How long the key stays down after the last sound.
    pub ptt_release_ms: u64,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            mode: Mode::Cut,
            mic_gain: 1.0,
            monitor_gain: 1.0,
            preview_gain: 1.0,
            monitor: true,
            mute_voice: false,
            ptt: false,
            ptt_release_ms: 300,
        }
    }
}

/// What the caller hands to one tick.
pub struct Tick<'a> {
    /// Milliseconds on the ring's clock (the unbiased interrupt time, the APO's).
    pub now_ms: u64,
    /// QPC time, for the tap's stamps.
    pub now_qpc: u64,
    /// The APO's section, when it is open.
    pub ring: Option<View<'a>>,
    /// The headphones, when a device is open.
    pub monitor: Option<&'a mut dyn MonitorSink>,
    /// The push-to-talk key reads down.
    pub ptt_key_down: bool,
}

/// What one tick did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TickReport {
    /// Press or release the push-to-talk key.
    pub ptt: Option<PttAction>,
    /// Readers of the section fed this tick.
    pub mic_readers: usize,
    /// Device frames written to the headphones.
    pub monitor_frames: usize,
    /// The headphones wanted sound the monitor buffer did not have.
    pub monitor_underrun: bool,
    /// What keeps the slots from a new microphone, when it changed since
    /// the last time it was reported (for the log).
    pub slot_trouble: Option<SlotTrouble>,
}

/// The headphones' side.
struct Monitor {
    resampler: MonitorResampler,
    /// The mix at 48 kHz stereo, at the monitor gain, waiting for the device.
    fifo: VecDeque<f32>,
    drift: DriftController,
    /// The microphone sets the pace and the buffer was brought to its level.
    primed: bool,
}

impl Monitor {
    fn new(resampler: MonitorResampler) -> Monitor {
        Monitor {
            resampler,
            fifo: VecDeque::new(),
            drift: DriftController::new(f64::from(MONITOR_LEAD_MS * RATE / 1000)),
            primed: false,
        }
    }

    fn fifo_frames(&self) -> usize {
        self.fifo.len() / CHANNELS
    }

    /// Frames of the mix (at 48 kHz) not written to the device yet: the
    /// buffer, and what the resampler converted and still holds.
    fn level(&self) -> f64 {
        let (rate, _) = self.resampler.format();
        self.fifo_frames() as f64
            + self.resampler.buffered() as f64 * f64::from(RATE) / f64::from(rate)
    }

    /// Pads the buffer with silence up to a full conversion step (the end of
    /// a sound).
    fn pad_to_step(&mut self) {
        let needed = self.resampler.input_needed();
        let missing = needed.saturating_sub(self.fifo_frames());
        self.fifo
            .extend(std::iter::repeat_n(0.0, missing * CHANNELS));
    }
}

/// One reader of the section: its lead, and the mix at its rate.
struct MicSlot {
    slot: LiveSlot,
    fill: FillController,
    resampler: MicResampler,
}

impl MicSlot {
    /// Milliseconds of the mix converted for it and not written yet.
    fn queued_ms(&self) -> u64 {
        (self.resampler.queued() as u64 * 1000).div_ceil(u64::from(self.slot.rate))
    }
}

/// The recorder's tap and its running stamps.
struct Tap {
    writer: TapWriter,
    /// Stamp of the first frame since the last anchoring, and the frames
    /// written since.
    anchor: Option<(u64, usize)>,
}

/// The engine, without its OS parts.
pub struct Core {
    settings: Settings,
    mixer: Mixer,
    /// The previews: heard in the headphones only.
    preview: Mixer,
    ptt: PttMachine,
    mics: Vec<MicSlot>,
    slots: SlotWatch,
    monitor: Option<Monitor>,
    tap: Option<Tap>,
    qpc_frequency: u64,
    last_ms: Option<u64>,
    /// The ring is fed until then (see [`MIC_LINGER_MS`]).
    linger_until: u64,
    /// One rendered block.
    block: Vec<f32>,
    /// Everything mixed during the current tick.
    mixed: Vec<f32>,
    /// One rendered block of the previews.
    preview_block: Vec<f32>,
    /// The previews mixed during the current tick.
    preview_mixed: Vec<f32>,
    /// The device's frames of the current tick.
    device: Vec<f32>,
    /// Level of the sounds sent to the microphone (after its gain).
    sound_level: Arc<LevelCell>,
    /// A sound is audible in the microphone (its linger included), or a
    /// preview in the headphones.
    audible: bool,
}

/// A gain bounded to `0..=max` (not finite: 0).
fn bounded_to(gain: f32, max: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(0.0, max)
    } else {
        0.0
    }
}

/// The microphone gain, up to the APO's bound (+12 dB).
fn bounded_mic(gain: f32) -> f32 {
    bounded_to(gain, MIC_MAX_GAIN)
}

/// The headphones' gain, up to the mixer's bound (+6 dB).
fn bounded_monitor(gain: f32) -> f32 {
    bounded_to(gain, MAX_GAIN)
}

/// Renders the next `block.len() / 2` frames and keeps a copy for the tap.
fn render_block(mixer: &mut Mixer, block: &mut [f32], mixed: &mut Vec<f32>) {
    mixer.render(block);
    mixed.extend_from_slice(block);
}

impl Core {
    /// `qpc_frequency`: QPC ticks per second (the tap's stamps).
    pub fn new(settings: Settings, qpc_frequency: u64) -> Core {
        Core {
            mixer: Mixer::new(settings.mode),
            preview: Mixer::new(Mode::Cut),
            ptt: PttMachine::new(settings.ptt_release_ms),
            settings,
            mics: Vec::new(),
            slots: SlotWatch::default(),
            monitor: None,
            tap: None,
            qpc_frequency,
            last_ms: None,
            linger_until: 0,
            block: vec![0.0; RENDER_FRAMES * CHANNELS],
            mixed: Vec::new(),
            preview_block: vec![0.0; RENDER_FRAMES * CHANNELS],
            preview_mixed: Vec::new(),
            device: Vec::new(),
            sound_level: Arc::new(LevelCell::default()),
            audible: false,
        }
    }

    /// The level, in dBFS, of the sounds sent to the microphone, after its
    /// gain: the RMS of the mono mix of what the last tick mixed, previews
    /// included as if they were sent there. `None` when nothing is audible or the gain is 0.
    pub fn sound_level(&self) -> Arc<LevelCell> {
        Arc::clone(&self.sound_level)
    }

    /// Publishes the level in `cell` instead of in the engine's own.
    pub fn share_sound_level(&mut self, cell: Arc<LevelCell>) {
        self.sound_level = cell;
    }

    /// A sound is audible in the microphone as of the last tick (the end of
    /// it still leaving included), or a preview in the headphones (whose
    /// leak into the microphone is not the voice).
    pub fn is_audible(&self) -> bool {
        self.audible
    }

    /// The gain the engine hands to the ring (the APO) for the sounds, and
    /// that the level counts: the setting bounded to `0..=`[`MIC_MAX_GAIN`]
    /// (+12 dB), 0 when it is not a number.
    pub fn mic_gain(&self) -> f32 {
        bounded_mic(self.settings.mic_gain)
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn set_settings(&mut self, settings: Settings) {
        self.mixer.set_mode(settings.mode);
        self.ptt.set_release_delay(settings.ptt_release_ms);
        self.settings = settings;
    }

    pub fn mixer(&mut self) -> &mut Mixer {
        &mut self.mixer
    }

    pub fn mixer_ref(&self) -> &Mixer {
        &self.mixer
    }

    /// The previews (one at a time): heard in the headphones at their gain,
    /// whether the sounds are or not, never sent to the microphone nor to
    /// the tap; their level counts as if they were.
    pub fn preview(&mut self) -> &mut Mixer {
        &mut self.preview
    }

    pub fn preview_ref(&self) -> &Mixer {
        &self.preview
    }

    /// A preview plays, or its end still waits for the headphones (no sound
    /// is mixed then): the caller keeps them open, monitoring on or off.
    pub fn preview_pending(&self) -> bool {
        self.preview.is_active()
            || (!self.mixer.is_active()
                && self
                    .monitor
                    .as_ref()
                    .is_some_and(|monitor| !monitor.fifo.is_empty()))
    }

    /// The headphones' drift correction (input consumed per output frame ×
    /// `1 + c`): about how far the microphone's clock runs from theirs once
    /// it settled; `None` without headphones.
    pub fn monitor_correction(&self) -> Option<f64> {
        self.monitor
            .as_ref()
            .map(|monitor| monitor.drift.correction())
    }

    /// The recorder's tap gets every block mixed from now on (replacing an
    /// older one).
    pub fn attach_tap(&mut self, writer: TapWriter) {
        self.tap = Some(Tap {
            writer,
            anchor: None,
        });
    }

    /// One wake-up of the mixing thread.
    pub fn tick(&mut self, tick: Tick<'_>) -> TickReport {
        let Tick {
            now_ms,
            now_qpc,
            ring,
            monitor,
            ptt_key_down,
        } = tick;
        let mut report = TickReport::default();
        self.mixed.clear();
        let elapsed_ms = self.last_ms.map(|last| now_ms.saturating_sub(last));
        self.last_ms = Some(now_ms);

        let mut mic_paced = false;
        if let Some(view) = ring.as_ref() {
            set_gain(view, self.mic_gain());
            report.mic_readers = self.tick_ring(view, now_ms);
            report.slot_trouble = self.slots.look(view, now_ms);
            mic_paced = report.mic_readers > 0;
        }
        // The microphone sets the pace while a sound goes to it (its end
        // still leaving included); then, and for a preview alone, the
        // headphones do, or the clock: what the microphone sent them and is
        // still queued goes out first, padded to a step, so nothing is
        // dropped.
        let mic_paced = mic_paced && self.sending(now_ms);
        self.preview_mixed.clear();
        let monitored = match monitor {
            Some(sink) => self.tick_monitor(sink, mic_paced, elapsed_ms),
            None => None,
        };
        if mic_paced && monitored.is_none() {
            // No headphones, or none whose format can be served: the
            // previews move on with what the microphone took (with
            // headphones, `tick_monitor` renders them).
            let Core {
                preview,
                preview_mixed,
                mixed,
                ..
            } = self;
            preview_mixed.resize(mixed.len(), 0.0);
            preview.render(preview_mixed);
        }
        match monitored {
            Some((frames, underrun)) => {
                report.monitor_frames = frames;
                report.monitor_underrun = underrun;
            }
            None => {
                self.monitor = None;
                if !mic_paced {
                    self.tick_wall_clock(elapsed_ms);
                }
            }
        }

        // Audible in the microphone until its end left the resampler.
        let audible = self.sending(now_ms);
        let previewing = self.preview.is_active();
        self.audible = audible || previewing;
        self.publish_level(audible || previewing);
        if let Some(view) = ring.as_ref() {
            set_voice_muted(view, self.settings.mute_voice && audible);
        }
        report.ptt = self
            .ptt
            .update(now_ms, audible, self.settings.ptt, ptt_key_down);
        self.write_tap(now_qpc);
        if !self.is_busy(now_ms) {
            // The mixing thread may sleep now: the end of the sound goes out.
            self.end_tap_block();
        }
        report
    }

    /// Stores the level of this tick's mix and previews as the microphone
    /// gets them (mono, `(L + R) / 2`), after its gain. A tick that mixed
    /// nothing keeps the last level while audible.
    fn publish_level(&self, audible: bool) {
        let gain = self.mic_gain();
        if !audible || gain <= 0.0 {
            self.sound_level.store(None);
        } else if !self.mixed.is_empty() || !self.preview_mixed.is_empty() {
            let level = mic_rms_dbfs(&self.mixed, &self.preview_mixed)
                .map(|dbfs| dbfs + 20.0 * gain.log10());
            self.sound_level.store(level);
        }
    }

    /// A sound goes to the microphone at `now_ms`: it plays, or its end is
    /// still leaving (the ring gets [`MIC_LINGER_MS`] of silence after it).
    fn sending(&self, now_ms: u64) -> bool {
        self.mixer.is_active() || now_ms < self.linger_until
    }

    /// The microphones: tops every reader's ring up with the mix, resampled
    /// to its rate. Returns how many readers were fed.
    fn tick_ring(&mut self, view: &View<'_>, now_ms: u64) -> usize {
        let live = beat(view, now_ms);
        // A reader gone, or another one in its slot: its pipeline goes, and
        // a new reader starts afresh.
        self.mics.retain(|mic| live.contains(&Some(mic.slot)));
        for slot in live.into_iter().flatten() {
            if self.mics.iter().any(|mic| mic.slot == slot) {
                continue;
            }
            if let Ok(resampler) = MicResampler::new(slot.rate) {
                self.mics.push(MicSlot {
                    slot,
                    fill: FillController::new(),
                    resampler,
                });
            }
        }
        let playing = self.sending(now_ms);
        let Core {
            mixer,
            mics,
            block,
            mixed,
            ..
        } = self;
        for index in 0..mics.len() {
            let (before, rest) = mics.split_at_mut(index);
            let Some((mic, after)) = rest.split_first_mut() else {
                break;
            };
            let MicSlot {
                slot,
                fill,
                resampler,
            } = mic;
            fill.tick(view, *slot, playing, || {
                for _ in 0..MAX_EMPTY_RENDERS {
                    if let Some(sample) = resampler.pop() {
                        return sample;
                    }
                    // Rendered once for every reader: the others keep it
                    // for their next samples.
                    render_block(mixer, block, mixed);
                    resampler.push(block);
                    for other in before.iter_mut().chain(after.iter_mut()) {
                        other.resampler.push(block);
                    }
                }
                resampler.pop().unwrap_or(0.0)
            });
            if !playing {
                resampler.clear();
            }
        }
        for mic in mics.iter_mut() {
            let most = u64::from(mic.slot.rate) * u64::from(MAX_BACKLOG_MS) / 1000;
            mic.resampler
                .keep_at_most(usize::try_from(most).unwrap_or(usize::MAX));
        }
        if self.mixer.is_active() {
            self.linger_until = now_ms + MIC_LINGER_MS + self.backlog_spread_ms();
        }
        self.mics.len()
    }

    /// How far the slowest reader's mix lags behind the fastest one's: the
    /// end of a sound takes that much longer to reach it.
    fn backlog_spread_ms(&self) -> u64 {
        let queued = self.mics.iter().map(MicSlot::queued_ms);
        let most = queued.clone().max().unwrap_or(0);
        let least = queued.min().unwrap_or(0);
        most - least
    }

    /// The headphones: `None` when the device's format cannot be served.
    fn tick_monitor(
        &mut self,
        sink: &mut dyn MonitorSink,
        mic_paced: bool,
        elapsed_ms: Option<u64>,
    ) -> Option<(usize, bool)> {
        let format = sink.format();
        if self
            .monitor
            .as_ref()
            .map(|monitor| monitor.resampler.format())
            != Some(format)
        {
            self.monitor = MonitorResampler::new(format.0, format.1)
                .ok()
                .map(Monitor::new);
        }
        let Core {
            monitor,
            mixer,
            preview,
            block,
            mixed,
            preview_block,
            preview_mixed,
            device,
            settings,
            ..
        } = self;
        let monitor = monitor.as_mut()?;
        let (rate, channels) = format;
        // The sounds when they are monitored, at the headphones' gain; the
        // previews always, at theirs.
        let sound_gain = if settings.monitor {
            bounded_monitor(settings.monitor_gain)
        } else {
            0.0
        };
        let preview_gain = bounded_monitor(settings.preview_gain);
        let want = sink.writable();
        device.clear();
        device.resize(want * channels, 0.0);
        let mut underrun = false;
        if mic_paced {
            if !monitor.primed && !mixed.is_empty() {
                // Bring the buffer to its level once the device took what
                // it asks for now: the sound starts a little later in the
                // headphones, then never waits. Only when the microphone
                // sends more: what an underrun left (less than a step) waits
                // for it, or every tick would add silence before it.
                let target = (MONITOR_LEAD_MS * RATE / 1000) as usize;
                let asked = want * RATE as usize / rate as usize;
                let pad =
                    (target + asked).saturating_sub(monitor.fifo_frames() + mixed.len() / CHANNELS);
                if preview.is_active() {
                    // A preview playing fills the lead with its next frames,
                    // after those queued: it goes on without a hole.
                    let mut left = pad;
                    while left > 0 {
                        let frames = left.min(RENDER_FRAMES);
                        let chunk = &mut preview_block[..frames * CHANNELS];
                        preview.render(chunk);
                        monitor
                            .fifo
                            .extend(chunk.iter().map(|&preview| preview * preview_gain));
                        left -= frames;
                    }
                } else {
                    for _ in 0..pad * CHANNELS {
                        monitor.fifo.push_front(0.0);
                    }
                }
                monitor.primed = true;
                monitor.drift.reset();
            }
            // The mix made for the microphone, at the microphone's pace, and
            // the previews of as many frames.
            preview_mixed.resize(mixed.len(), 0.0);
            preview.render(preview_mixed);
            monitor.fifo.extend(
                mixed
                    .iter()
                    .zip(preview_mixed.iter())
                    .map(|(&sound, &preview)| sound * sound_gain + preview * preview_gain),
            );
            if monitor.primed {
                let written = monitor.resampler.fill(&mut monitor.fifo, device);
                if written < want {
                    if mixer.is_active() {
                        underrun = true;
                    } else {
                        // The end of the sound went out in whole steps: what
                        // is left, less than a step, is the silence fed to
                        // the microphone after it (MIC_LINGER_MS), and the
                        // device's frames past `written` are silent already.
                        monitor.fifo.clear();
                    }
                    monitor.primed = false;
                    monitor.drift.reset();
                }
            }
            if monitor.primed {
                if let Some(elapsed) = elapsed_ms {
                    let correction = monitor
                        .drift
                        .update(monitor.level(), elapsed as f64 / 1000.0);
                    monitor.resampler.set_correction(correction);
                }
            }
        } else {
            // The headphones set the pace: nothing to correct, and the
            // buffer is brought to its level again when the microphone
            // takes over.
            monitor.primed = false;
            monitor.drift.reset();
            monitor.resampler.set_correction(0.0);
            // Mix what they ask for. Each turn writes, mixes one more block,
            // flushes the end of the sound or stops, so the loop ends with
            // the sound at the latest.
            let mut written = 0;
            loop {
                written += monitor
                    .resampler
                    .fill(&mut monitor.fifo, &mut device[written * channels..]);
                if written >= want {
                    break;
                }
                if mixer.is_active() || preview.is_active() {
                    if mixer.is_active() {
                        render_block(mixer, block, mixed);
                    } else {
                        block.fill(0.0);
                    }
                    preview.render(preview_block);
                    preview_mixed.extend_from_slice(preview_block);
                    monitor.fifo.extend(
                        block
                            .iter()
                            .zip(preview_block.iter())
                            .map(|(&sound, &preview)| sound * sound_gain + preview * preview_gain),
                    );
                } else if !monitor.fifo.is_empty() {
                    // The end of the sound: flush it.
                    monitor.pad_to_step();
                    let rest = &mut device[written * channels..];
                    written += monitor.resampler.fill(&mut monitor.fifo, rest);
                    monitor.fifo.clear();
                } else {
                    break;
                }
            }
        }
        let max = (MONITOR_MAX_MS * RATE / 1000) as usize * CHANNELS;
        if monitor.fifo.len() > max {
            let extra = monitor.fifo.len() - max;
            monitor.fifo.drain(..extra);
        }
        sink.write(device);
        Some((want, underrun))
    }

    /// No output: the sounds move on with the clock.
    fn tick_wall_clock(&mut self, elapsed_ms: Option<u64>) {
        let Some(elapsed) = elapsed_ms else {
            return;
        };
        let mut frames = (elapsed.min(MAX_CLOCK_STEP_MS) * u64::from(RATE) / 1000) as usize;
        while frames > 0 && (self.mixer.is_active() || self.preview.is_active()) {
            let n = frames.min(RENDER_FRAMES);
            if self.mixer.is_active() {
                render_block(
                    &mut self.mixer,
                    &mut self.block[..n * CHANNELS],
                    &mut self.mixed,
                );
            }
            if self.preview.is_active() {
                render_block(
                    &mut self.preview,
                    &mut self.preview_block[..n * CHANNELS],
                    &mut self.preview_mixed,
                );
            }
            frames -= n;
        }
    }

    /// Hands what this tick mixed to the tap.
    fn write_tap(&mut self, now_qpc: u64) {
        let Some(tap) = self.tap.as_mut() else {
            return;
        };
        let frames = self.mixed.len() / CHANNELS;
        if frames == 0 {
            return;
        }
        let clock = now_qpc.saturating_sub(frames_to_qpc(frames, self.qpc_frequency));
        let tolerance = frames_to_qpc(
            (TAP_REANCHOR_MS * u64::from(RATE) / 1000) as usize,
            self.qpc_frequency,
        );
        let running = tap
            .anchor
            .map(|(first, since)| first.saturating_add(frames_to_qpc(since, self.qpc_frequency)))
            .filter(|&stamp| stamp.abs_diff(clock) <= tolerance);
        let stamp = match running {
            Some(stamp) => stamp,
            None => {
                // The sound goes on: its block keeps filling, only the
                // stamps of the next blocks jump.
                tap.anchor = Some((clock, 0));
                clock
            }
        };
        tap.writer.write(stamp, &self.mixed);
        if let Some((_, since)) = tap.anchor.as_mut() {
            *since += frames;
        }
    }

    /// Something is left to do at `now_ms`: a sound or a preview audible,
    /// the end of one still leaving for the microphone or the headphones, or
    /// the push-to-talk key held. The mixing thread may sleep otherwise.
    ///
    /// Asked right after the tick at the same `now_ms`: that tick already
    /// told the APO the sound ended, so stopping there leaves no producer
    /// marked playing over an empty ring.
    pub fn is_busy(&self, now_ms: u64) -> bool {
        self.sending(now_ms)
            || self.preview.is_active()
            || self.ptt.is_pressed()
            || self
                .monitor
                .as_ref()
                .is_some_and(|monitor| !monitor.fifo.is_empty())
    }

    /// Leaves the microphones as the APO would without the overlay: voice
    /// unmuted, producer idle for every reader; releases the push-to-talk
    /// key if held.
    pub fn shutdown(&mut self, ring: Option<View<'_>>, now_ms: u64) -> Option<PttAction> {
        if let Some(view) = ring.as_ref() {
            set_voice_muted(view, false);
            for slot in beat(view, now_ms).into_iter().flatten() {
                produce(view, slot, 0, false, || 0.0);
            }
        }
        self.mics.clear();
        self.linger_until = 0;
        self.audible = false;
        self.sound_level.store(None);
        self.end_tap_block();
        self.ptt.release_now()
    }

    /// Publishes the tap's partial block (ended with silence); the next
    /// frames are stamped afresh.
    fn end_tap_block(&mut self) {
        if let Some(tap) = self.tap.as_mut() {
            tap.writer.flush();
            tap.anchor = None;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_monitor_level_counts_the_mix_not_heard_yet() {
        // At 96 kHz a conversion step makes 480 device frames of 240 of the
        // mix: a device taking less leaves part of the step converted.
        let mut monitor = Monitor::new(MonitorResampler::new(96_000, 2).unwrap());
        let given = 4_800;
        monitor
            .fifo
            .extend(std::iter::repeat_n(0.25, given * CHANNELS));
        assert!((monitor.level() - given as f64).abs() < 1e-9);
        let mut device = vec![0.0; 100 * 2];
        assert_eq!(monitor.resampler.fill(&mut monitor.fifo, &mut device), 100);
        assert!(monitor.resampler.buffered() > 0);
        // 100 frames at 96 kHz were heard, 50 of the mix: the rest counts,
        // what the resampler holds included.
        let heard = 100.0 * f64::from(RATE) / 96_000.0;
        let level = monitor.level();
        assert!(
            (level - (given as f64 - heard)).abs() < 4.0,
            "level {level} for {} not heard",
            given as f64 - heard
        );
    }
}
