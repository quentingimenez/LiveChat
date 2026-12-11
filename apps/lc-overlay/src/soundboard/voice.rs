//! The loudness of the user's voice, learned from the microphone APO's tap
//! (the clean microphone it writes while an application uses it), for the
//! microphone gain's voice mode.
//!
//! [`VoiceTracker`] measures what the tap gives ([`VoiceLoudness`]) and
//! says when the estimate is worth saving; [`VoiceTap`] reads the tap
//! beside the replay recorder, from its newest sample on; [`learn`] runs
//! them on what a [`VoiceIo`] gives. The thread that runs it ([`start`]) is
//! Windows-only (the APO's section): elsewhere nothing is learned. Only the
//! number is kept: no sample outlives the 400 ms block being measured.
//!
//! The voice is learned from one microphone: the one « Suivre ma voix »
//! follows ([`super::mic_setup::voice_mic`]). The thread asks the tap for
//! it ([`lc_mic_ring::set_tap_endpoint`]), whatever order the applications
//! opened the microphones in, looks at the microphones again after each
//! change ([`MicFollow`]), and learns nothing while none is followed.
//! Windows' default microphone wins while an APO stream runs on it
//! ([`VoiceChoice`], read again every second): before the helper first
//! answers, after it failed and when the default changes before its next
//! answer; the replay recorder then reads that default from the tap from
//! its first look.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lc_audio::levels::{rms_dbfs, LevelCell};
use lc_audio::loudness::VoiceLoudness;
use lc_mic_ring::{TapRead, View, MAX_RATE, MIN_RATE};
use tauri::{AppHandle, Manager, Wry};

use crate::state::AppState;

/// The tap is read this often.
pub const POLL: Duration = Duration::from_millis(100);
/// The APO's section is looked for again this often while it is missing.
pub const RETRY: Duration = Duration::from_secs(2);
/// The level shown is the RMS of the last 100 ms.
const LEVEL_MS: u32 = 100;
/// Without samples for this long, there is no level.
const LEVEL_LAPSE_MS: u64 = 300;
/// A new estimate is saved once it moved this far from the saved one…
const SAVE_STEP_DB: f32 = 0.5;
/// …and this long after the last save.
const SAVE_INTERVAL_MS: u64 = 60_000;
/// At the end, the estimate is saved when it differs this much.
const FINAL_STEP_DB: f32 = 0.05;
/// Slack for the comparisons of values rounded to 0.1.
const EPSILON_DB: f32 = 1e-3;
/// How often a stopping thread checks its flag.
const STOP_CHECK: Duration = Duration::from_millis(20);
/// A look at the microphones that failed (the helper did) is made again
/// this long after.
pub const MIC_RETRY_MS: u64 = 30_000;

/// `lufs` rounded to 0.1, as it is saved.
fn rounded(lufs: f32) -> f32 {
    (lufs * 10.0).round() / 10.0
}

/// When an estimate is saved: the first at once, then on a change of
/// [`SAVE_STEP_DB`] at most once per [`SAVE_INTERVAL_MS`].
#[derive(Debug, Default)]
struct SavePolicy {
    /// When the last save was asked for.
    last_ms: Option<u64>,
}

impl SavePolicy {
    fn due(&mut self, estimate: Option<f32>, saved: Option<f32>, now_ms: u64) -> Option<f32> {
        let estimate = rounded(estimate?);
        let changed =
            saved.is_none_or(|saved| (estimate - saved).abs() >= SAVE_STEP_DB - EPSILON_DB);
        let rested = self
            .last_ms
            .is_none_or(|last| now_ms.saturating_sub(last) >= SAVE_INTERVAL_MS);
        if !(changed && rested) {
            return None;
        }
        self.last_ms = Some(now_ms);
        Some(estimate)
    }
}

/// The voice's loudness and level, from the samples of the tap.
#[derive(Debug)]
pub struct VoiceTracker {
    loudness: VoiceLoudness,
    /// Rate of the stream being measured; 0 once it was broken.
    rate: u32,
    /// The last 100 ms, for the level.
    recent: Vec<f32>,
    /// When samples last came.
    heard_ms: Option<u64>,
    saves: SavePolicy,
}

impl Default for VoiceTracker {
    fn default() -> VoiceTracker {
        VoiceTracker::new()
    }
}

impl VoiceTracker {
    pub fn new() -> VoiceTracker {
        VoiceTracker {
            loudness: VoiceLoudness::new(lc_audio::RATE),
            rate: 0,
            recent: Vec::new(),
            heard_ms: None,
            saves: SavePolicy::default(),
        }
    }

    /// The tap was opened again: the next samples start a new stream.
    pub fn restart(&mut self) {
        self.rate = 0;
        self.recent.clear();
    }

    /// Measures `samples` (mono at `rate`, `lost` missing before them),
    /// read at `now_ms`. While a sound of the board is `audible` they keep
    /// the filter going but are not learned.
    pub fn read(&mut self, samples: &[f32], rate: u32, lost: u64, audible: bool, now_ms: u64) {
        // Nothing heard, or samples at a rate out of bounds (a section
        // written by something else): the level lapses.
        if samples.is_empty() || !(MIN_RATE..=MAX_RATE).contains(&rate) {
            if self
                .heard_ms
                .is_none_or(|heard| now_ms.saturating_sub(heard) >= LEVEL_LAPSE_MS)
            {
                self.recent.clear();
            }
            return;
        }
        if rate != self.rate || lost > 0 {
            // A new stream: the filter starts again, what was learned stays.
            self.loudness.set_rate(rate);
            self.rate = rate;
            self.recent.clear();
        }
        self.loudness.push(samples, !audible);
        self.heard_ms = Some(now_ms);
        let keep = (rate * LEVEL_MS / 1000) as usize;
        self.recent.extend_from_slice(samples);
        let excess = self.recent.len().saturating_sub(keep);
        self.recent.drain(..excess);
    }

    /// RMS of the last 100 ms in dBFS; `None` without recent samples.
    pub fn level(&self) -> Option<f32> {
        rms_dbfs(&self.recent)
    }

    /// The loudness of the voice in LUFS, `None` before 20 s of speech.
    pub fn estimate(&self) -> Option<f32> {
        self.loudness.estimate()
    }

    /// The estimate to save now, rounded to 0.1, against the `saved` one:
    /// the first at once, then after a change of 0.5 dB and a minute.
    pub fn pending_save(&mut self, saved: Option<f32>, now_ms: u64) -> Option<f32> {
        self.saves.due(self.estimate(), saved, now_ms)
    }

    /// The estimate to save at the end, when it differs from `saved`.
    pub fn final_save(&self, saved: Option<f32>) -> Option<f32> {
        let estimate = rounded(self.estimate()?);
        saved
            .is_none_or(|saved| (estimate - saved).abs() >= FINAL_STEP_DB - EPSILON_DB)
            .then_some(estimate)
    }
}

/// Reads the APO's tap for the voice, beside the recorder's own reader
/// (reading takes nothing away). It starts at the newest sample: what the
/// microphone said before is never read.
#[derive(Debug)]
pub struct VoiceTap {
    from: u64,
    read: Vec<f32>,
}

impl Default for VoiceTap {
    fn default() -> VoiceTap {
        VoiceTap {
            from: u64::MAX,
            read: Vec::new(),
        }
    }
}

impl VoiceTap {
    /// The section was opened (again): reading starts at its newest sample.
    pub fn restart(&mut self) {
        self.from = u64::MAX;
    }

    /// What the tap received since the last read (until the next one).
    pub fn read(&mut self, view: &View<'_>) -> (TapRead, &[f32]) {
        self.read.clear();
        let tap = lc_mic_ring::read_tap(view, self.from, &mut self.read);
        self.from = tap.next;
        (tap, &self.read)
    }

    /// Hands what the tap received to `tracker`, then forgets it.
    pub fn feed(
        &mut self,
        view: &View<'_>,
        tracker: &mut VoiceTracker,
        audible: bool,
        now_ms: u64,
    ) {
        let (tap, samples) = self.read(view);
        tracker.read(samples, tap.rate, tap.lost, audible, now_ms);
        self.read.clear();
    }
}

/// When the voice thread looks at the microphones again (the helper's
/// view, slow): at its first look, after each change Windows or a change
/// of the component told, and [`MIC_RETRY_MS`] after a look that failed.
#[derive(Debug, Default)]
pub struct MicFollow {
    /// The count of changes the last look was made for.
    seen: Option<u64>,
    /// When a failed look is made again.
    retry_at: Option<u64>,
}

impl MicFollow {
    /// Looks at the microphones with `read` (`None`: it failed) if a look
    /// is due at `now_ms`, the microphones having changed `changes` times
    /// so far; a failed look is made again later.
    pub fn look(
        &mut self,
        changes: u64,
        now_ms: u64,
        read: impl FnOnce() -> Option<u64>,
    ) -> MicLook {
        let due = self.seen != Some(changes) || self.retry_at.is_some_and(|at| now_ms >= at);
        if !due {
            return MicLook::Kept;
        }
        self.seen = Some(changes);
        let key = read();
        self.retry_at = key.is_none().then(|| now_ms.saturating_add(MIC_RETRY_MS));
        key.map_or(MicLook::Failed, MicLook::Found)
    }
}

/// What a look at the microphones gave the voice thread ([`MicFollow`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicLook {
    /// No look was due: what the last one gave holds.
    Kept,
    /// The helper named the microphone « Suivre ma voix » follows: its
    /// [`lc_mic_ring::endpoint_key`], 0 for none.
    Found(u64),
    /// The helper failed: nothing is known of the microphones.
    Failed,
}

/// Windows' default microphone is read again this often, and at once
/// after each answer of the helper ([`VoiceChoice`]).
pub const DEFAULT_CHECK_MS: u64 = 1_000;

/// The microphone the voice thread follows: Windows' default microphone
/// while an APO stream runs on it ([`super::mic_setup::equipped_default`]):
/// the component is on it, so « Suivre ma voix » follows it
/// ([`super::mic_setup::voice_mic`]), whether the helper answered yet or
/// not, and within a second of a change of the default. Else the
/// microphone the helper named last; none before its first answer and
/// after a look that failed.
#[derive(Debug, Default)]
pub struct VoiceChoice {
    /// What the helper named last; `None` before its first answer and
    /// after a failed look.
    found: Option<u64>,
    /// Windows' default microphone, and when it was read.
    default: Option<String>,
    default_read: Option<u64>,
}

impl VoiceChoice {
    /// Takes what a look gave: an answer or a failure has the default read
    /// again at once.
    pub fn take(&mut self, look: MicLook) {
        match look {
            MicLook::Kept => return,
            MicLook::Found(key) => self.found = Some(key),
            MicLook::Failed => self.found = None,
        }
        self.default_read = None;
    }

    /// The microphone to follow at `now_ms`, its key (0: none): the default
    /// `default` reads (again every [`DEFAULT_CHECK_MS`]) if one of the
    /// readers of `view` reads it at `ring_ms`, on the ring's clock; else
    /// the helper's answer.
    pub fn mic(
        &mut self,
        now_ms: u64,
        default: impl FnOnce() -> Option<String>,
        view: &View<'_>,
        ring_ms: u64,
    ) -> u64 {
        if self
            .default_read
            .is_none_or(|at| now_ms.saturating_sub(at) >= DEFAULT_CHECK_MS)
        {
            self.default_read = Some(now_ms);
            self.default = default();
        }
        let live = lc_mic_ring::live_readers(view, ring_ms);
        super::mic_setup::equipped_default(self.default.as_deref(), &live)
            .map_or(self.found.unwrap_or(0), lc_mic_ring::endpoint_key)
    }
}

/// Saves the voice's loudness in the settings (the same lock and file as
/// `settings_set`), then the microphone gain follows it; gives the value
/// saved, or `None` when the write failed.
pub fn save_voice_lufs(app: &AppHandle<Wry>, lufs: f32) -> Option<Option<f32>> {
    match app.state::<AppState>().set_voice_lufs(lufs) {
        Ok(saved) => {
            super::reconfigure(app);
            Some(saved.soundboard.voice_lufs)
        }
        Err(error) => {
            tracing::warn!(%error, "loudness of the voice not saved");
            None
        }
    }
}

/// The voice's loudness in the settings.
pub fn saved_voice_lufs(app: &AppHandle<Wry>) -> Option<f32> {
    app.state::<AppState>()
        .config_snapshot()
        .soundboard
        .voice_lufs
}

/// The stop flag of the voice thread.
#[derive(Debug, Default)]
pub struct Stop(AtomicBool);

impl Stop {
    /// The thread is to stop.
    pub fn stopping(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Waits `duration`, or less once stopping: `false` then.
    pub fn wait(&self, duration: Duration) -> bool {
        let until = Instant::now() + duration;
        while !self.stopping() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(STOP_CHECK));
        }
        false
    }
}

/// The running voice thread.
#[derive(Debug)]
pub struct VoiceThread {
    stop: Arc<Stop>,
    handle: Option<JoinHandle<()>>,
}

impl VoiceThread {
    /// Stops the thread, which saves its last estimate first.
    pub fn stop(mut self) {
        self.stop.0.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                tracing::warn!("voice thread panicked");
            }
        }
    }
}

/// Starts learning the voice: its level goes to `level`. `None` where
/// there is no APO (not Windows), or when the thread cannot start.
pub fn start(app: &AppHandle<Wry>, level: Arc<LevelCell>) -> Option<VoiceThread> {
    #[cfg(windows)]
    {
        let stop = Arc::new(Stop::default());
        let app = app.clone();
        let flag = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("soundboard-voice".into())
            .spawn(move || run(&app, &flag, &level))
            .map_err(|error| tracing::warn!(%error, "voice thread not started"))
            .ok()
            .map(|handle| VoiceThread {
                stop,
                handle: Some(handle),
            })
    }
    #[cfg(not(windows))]
    {
        let _ = app;
        drop(level);
        None
    }
}

/// What the voice thread takes from the system: the APO's section, the
/// board's sounds, the settings, the clock and the stop.
pub trait VoiceIo {
    /// The APO's section, open.
    type Link;
    /// Opens the APO's section; `None` while there is none.
    fn open(&mut self) -> Option<Self::Link>;
    /// The memory of an open section.
    fn view<'a>(&'a self, link: &'a Self::Link) -> View<'a>;
    /// A sound of the board is audible in the microphone.
    fn audible(&self) -> bool;
    /// Saves the voice's loudness in the settings: the value saved, `None`
    /// when the write failed.
    fn save(&mut self, lufs: f32) -> Option<Option<f32>>;
    /// Milliseconds since the thread started.
    fn now_ms(&self) -> u64;
    /// The ring's clock, which the APO's readers beat on (ms).
    fn ring_ms(&self) -> u64;
    /// Windows' default microphone (its endpoint ID), `None` for none.
    fn default_mic(&self) -> Option<String>;
    /// A look at the microphone « Suivre ma voix » follows, when one is due
    /// ([`MicFollow`]).
    fn voice_mic(&mut self) -> MicLook;
    /// Waits `duration`, or less once stopping: `false` then.
    fn wait(&mut self, duration: Duration) -> bool;
}

/// The voice thread: reads the tap every [`POLL`] while the APO's section
/// is there, looks for it every [`RETRY`] otherwise, and stores the
/// voice's level in `level`; saves the estimate when due against `saved`
/// (the settings' value: only this thread writes it), and the last one
/// when stopped. The tap is asked for the microphone [`VoiceChoice`] picks
/// at each read, before the look at the microphones ([`VoiceIo::voice_mic`],
/// which may wait for the helper) and after it; while it picks none,
/// nothing is learned nor shown.
pub fn learn<I: VoiceIo>(io: &mut I, mut saved: Option<f32>, level: &LevelCell) {
    let mut link: Option<I::Link> = None;
    let mut tap = VoiceTap::default();
    let mut tracker = VoiceTracker::new();
    let mut choice = VoiceChoice::default();
    let mut followed = 0u64;
    // Follows microphone `mic`: another one than the followed one starts a
    // new stream (what the tap holds is the former's); what was learned
    // stays. The tap is asked for it at once.
    let mut follow = |mic: u64, view: &View<'_>, tap: &mut VoiceTap, tracker: &mut VoiceTracker| {
        if mic != followed {
            followed = mic;
            tap.restart();
            tracker.restart();
        }
        // Every read: a section created again starts with none.
        lc_mic_ring::set_tap_endpoint(view, followed);
        followed
    };
    loop {
        if link.is_none() {
            match io.open() {
                Some(opened) => {
                    link = Some(opened);
                    tap.restart();
                    tracker.restart();
                }
                None => {
                    level.store(None);
                    if !io.wait(RETRY) {
                        break;
                    }
                    continue;
                }
            }
        }
        if let Some(open) = &link {
            // Before the look, which may wait for the helper: the tap
            // carries the equipped default from the first read on.
            let view = io.view(open);
            let mic = choice.mic(io.now_ms(), || io.default_mic(), &view, io.ring_ms());
            follow(mic, &view, &mut tap, &mut tracker);
            choice.take(io.voice_mic());
            let view = io.view(open);
            let mic = choice.mic(io.now_ms(), || io.default_mic(), &view, io.ring_ms());
            if follow(mic, &view, &mut tap, &mut tracker) != 0 {
                let audible = io.audible();
                tap.feed(&view, &mut tracker, audible, io.now_ms());
            }
        }
        level.store(tracker.level());
        if let Some(lufs) = tracker.pending_save(saved, io.now_ms()) {
            if let Some(written) = io.save(lufs) {
                saved = written;
            }
        }
        if !io.wait(POLL) {
            break;
        }
    }
    level.store(None);
    if let Some(lufs) = tracker.final_save(saved) {
        let _written = io.save(lufs);
    }
}

/// The voice thread's system on Windows.
#[cfg(windows)]
struct WinVoiceIo<'a> {
    app: &'a AppHandle<Wry>,
    stop: &'a Stop,
    started: Instant,
    /// The setup helper, which tells the microphones the APO is on.
    helper: Option<std::path::PathBuf>,
    follow: MicFollow,
}

#[cfg(windows)]
impl VoiceIo for WinVoiceIo<'_> {
    type Link = lc_win_audio::MicLink;

    fn open(&mut self) -> Option<lc_win_audio::MicLink> {
        lc_win_audio::MicLink::open().ok()
    }

    fn view<'a>(&'a self, link: &'a lc_win_audio::MicLink) -> View<'a> {
        link.view()
    }

    fn audible(&self) -> bool {
        self.app.state::<super::SoundboardState>().is_audible()
    }

    fn save(&mut self, lufs: f32) -> Option<Option<f32>> {
        save_voice_lufs(self.app, lufs)
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn ring_ms(&self) -> u64 {
        lc_win_audio::now_ms()
    }

    fn default_mic(&self) -> Option<String> {
        lc_win_audio::default_capture_endpoint()
    }

    fn voice_mic(&mut self) -> MicLook {
        let changes = self
            .app
            .state::<super::SoundboardState>()
            .microphone_changes();
        let now_ms = self.now_ms();
        let (helper, stop) = (self.helper.as_deref(), self.stop);
        self.follow
            .look(changes, now_ms, || voice_key_of(helper, stop))
    }

    fn wait(&mut self, duration: Duration) -> bool {
        self.stop.wait(duration)
    }
}

/// The key of the microphone « Suivre ma voix » follows, by the helper
/// (`None`: it failed); given up once `stop` is set, so that a helper
/// that hangs never holds the thread's stop.
#[cfg(windows)]
fn voice_key_of(helper: Option<&std::path::Path>, stop: &Stop) -> Option<u64> {
    let view = super::mic_setup::read_view_until(helper, &|| stop.stopping());
    if stop.stopping() {
        // Given up for the stop, or answered just before it: no matter.
        return None;
    }
    let key = super::mic_setup::voice_key(&view);
    match key {
        Some(_) => tracing::info!(endpoint = ?view.voice_endpoint, "micro de la voix"),
        None => tracing::warn!(reason = ?view.unavailable_reason, "micro de la voix inconnu"),
    }
    key
}

/// [`learn`] on the APO's section, with the settings of `app`.
#[cfg(windows)]
fn run(app: &AppHandle<Wry>, stop: &Stop, level: &LevelCell) {
    let mut io = WinVoiceIo {
        app,
        stop,
        started: Instant::now(),
        helper: super::mic_setup::find_helper(app.path().resource_dir().ok().as_deref()),
        follow: MicFollow::default(),
    };
    learn(&mut io, saved_voice_lufs(app), level);
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use lc_mic_ring::{endpoint_key, process_block, read_tap, OwnedRing, Reader};

    use crate::recorder::sources::{HeldCapture, MicHolder};

    use super::*;

    const RATE: u32 = 48_000;

    /// Amplitude of a 1 kHz sine read at `lufs` (−23 LUFS at 0.1).
    fn amplitude(lufs: f32) -> f32 {
        0.1 * 10f32.powf((lufs + 23.0) / 20.0)
    }

    /// The voice, as the tap gives it: `seconds` of a 1 kHz sine at `lufs`
    /// at `rate`, read every 100 ms from `*now` on, in phrases of 9.5 s,
    /// each followed by a 0.5 s pause, the last 0.5 s a pause too (a phrase
    /// is learned only once a pause ends it).
    fn speak(
        tracker: &mut VoiceTracker,
        rate: u32,
        lufs: f32,
        seconds: u32,
        audible: bool,
        now: &mut u64,
    ) {
        let reads = seconds * 10;
        let pause = |read: u32| read % 100 >= 95 || read + 5 >= reads;
        sine_reads(tracker, rate, lufs, reads, pause, audible, now);
    }

    /// The same sine with no pause: only its level is read.
    fn tone(
        tracker: &mut VoiceTracker,
        rate: u32,
        lufs: f32,
        seconds: u32,
        audible: bool,
        now: &mut u64,
    ) {
        sine_reads(tracker, rate, lufs, seconds * 10, |_| false, audible, now);
    }

    /// `reads` reads of 100 ms of a 1 kHz sine at `lufs`, silence for the
    /// reads `pause` picks.
    fn sine_reads(
        tracker: &mut VoiceTracker,
        rate: u32,
        lufs: f32,
        reads: u32,
        pause: impl Fn(u32) -> bool,
        audible: bool,
        now: &mut u64,
    ) {
        let peak = amplitude(lufs);
        let read = (rate / 10) as usize;
        let mut i = 0u64;
        for index in 0..reads {
            let samples: Vec<f32> = (0..read)
                .map(|k| {
                    let t = (i + k as u64) as f64 / f64::from(rate);
                    let sample = peak * (std::f64::consts::TAU * 1000.0 * t).sin() as f32;
                    if pause(index) {
                        0.0
                    } else {
                        sample
                    }
                })
                .collect();
            i += read as u64;
            *now += 100;
            tracker.read(&samples, rate, 0, audible, *now);
        }
    }

    fn assert_near(value: Option<f32>, expected: f32, tolerance: f32, what: &str) {
        let value = value.unwrap_or_else(|| panic!("{what}: no value"));
        assert!(
            (value - expected).abs() <= tolerance,
            "{what}: {value} should be {expected} ± {tolerance}"
        );
    }

    fn is_rounded(value: f32) -> bool {
        ((value * 10.0) - (value * 10.0).round()).abs() < 1e-3
    }

    #[test]
    fn sound_audible_blocks_are_not_learned() {
        let mut tracker = VoiceTracker::new();
        let mut now = 0;
        speak(&mut tracker, RATE, -30.0, 30, false, &mut now);
        // A sound of the board, far louder, comes back into the microphone.
        speak(&mut tracker, RATE, -10.0, 30, true, &mut now);
        assert_near(tracker.estimate(), -30.0, 0.3, "the voice alone");
    }

    #[test]
    fn the_level_is_the_last_100_ms_and_lapses_without_samples() {
        let mut tracker = VoiceTracker::new();
        let mut now = 0;
        assert_eq!(tracker.level(), None);
        tone(&mut tracker, RATE, -30.0, 1, false, &mut now);
        let quiet = tracker.level().expect("a level");
        // A sine of peak `a` has an RMS of a/√2.
        let expected = 20.0 * (amplitude(-30.0) / 2f32.sqrt()).log10();
        assert_near(Some(quiet), expected, 0.1, "level of the voice");
        // Audible or not, the level is the microphone's.
        tone(&mut tracker, RATE, -10.0, 1, true, &mut now);
        assert_near(tracker.level(), quiet + 20.0, 0.1, "20 dB louder");
        // Reads without samples: the level lapses.
        now += 100;
        tracker.read(&[], RATE, 0, false, now);
        assert!(tracker.level().is_some(), "one empty read is jitter");
        now += LEVEL_LAPSE_MS;
        tracker.read(&[], RATE, 0, false, now);
        assert_eq!(tracker.level(), None);
        // Samples at a rate out of bounds (a section written by something
        // else) are not the voice: the level lapses all the same.
        tone(&mut tracker, RATE, -30.0, 1, false, &mut now);
        assert!(tracker.level().is_some());
        for _ in 0..3 {
            now += 100;
            tracker.read(&[0.5; 4_800], 1, 0, false, now);
        }
        assert_eq!(tracker.level(), None, "no frozen meter");
    }

    #[test]
    fn first_estimate_is_saved_then_only_on_a_half_db_change_after_a_minute() {
        let mut tracker = VoiceTracker::new();
        let mut now = 0;
        speak(&mut tracker, RATE, -30.0, 10, false, &mut now);
        assert_eq!(tracker.pending_save(None, now), None, "10 s is not enough");
        speak(&mut tracker, RATE, -30.0, 15, false, &mut now);
        let first = tracker.pending_save(None, now);
        assert_near(first, -30.0, 0.3, "the first estimate, at once");
        let saved = first.unwrap_or_default();
        assert!(is_rounded(saved), "{saved}");
        assert_eq!(
            tracker.pending_save(Some(saved), now),
            None,
            "already saved"
        );
        // The voice gets louder: the estimate moves at once, the save waits
        // for a minute after the last.
        speak(&mut tracker, RATE, -20.0, 20, false, &mut now);
        let moved = tracker.estimate().unwrap_or_default();
        assert!(moved - saved >= 0.5, "{moved} moved from {saved}");
        assert_eq!(tracker.pending_save(Some(saved), now), None, "20 s after");
        speak(&mut tracker, RATE, -20.0, 41, false, &mut now);
        let second = tracker.pending_save(Some(saved), now).expect("61 s after");
        assert!(is_rounded(second), "{second}");
        assert_near(tracker.estimate(), second, 0.05, "the estimate, rounded");
        assert_eq!(tracker.pending_save(Some(second), now), None);
    }

    #[test]
    fn a_saved_loudness_from_before_is_kept_while_the_estimate_agrees() {
        let mut tracker = VoiceTracker::new();
        let mut now = 0;
        speak(&mut tracker, RATE, -30.0, 25, false, &mut now);
        let estimate = rounded(tracker.estimate().expect("an estimate"));
        // Within 0.5 dB of what the last session saved: nothing to write.
        assert_eq!(tracker.pending_save(Some(estimate + 0.4), now), None);
        // Further away: the first estimate replaces it at once.
        assert_eq!(
            tracker.pending_save(Some(estimate + 2.0), now),
            Some(estimate)
        );
    }

    #[test]
    fn an_estimate_hovering_around_the_threshold_is_saved_once_a_minute_at_most() {
        let mut policy = SavePolicy::default();
        let mut saved = None;
        let mut saves = Vec::new();
        // Every second the estimate swings 0.6 dB from the saved value.
        for second in 0..600u64 {
            let estimate = if second % 2 == 0 { -30.0 } else { -30.6 };
            let now = second * 1000;
            if let Some(lufs) = policy.due(Some(estimate), saved, now) {
                saved = Some(lufs);
                saves.push(now);
            }
        }
        assert_eq!(saves.first(), Some(&0), "the first at once");
        assert!(
            saves.windows(2).all(|pair| pair[1] - pair[0] >= 60_000),
            "{saves:?}"
        );
        assert!(saves.len() >= 9, "it still follows: {saves:?}");
        // A swing under 0.5 dB is never saved after the first.
        let mut policy = SavePolicy::default();
        let mut saved = None;
        let mut count = 0;
        for second in 0..600u64 {
            let estimate = if second % 2 == 0 { -30.0 } else { -30.4 };
            if let Some(lufs) = policy.due(Some(estimate), saved, second * 1000) {
                saved = Some(lufs);
                count += 1;
            }
        }
        assert_eq!(count, 1);
        assert_eq!(policy.due(None, saved, 10_000_000), None, "no estimate");
    }

    #[test]
    fn final_save_writes_the_last_estimate_when_it_differs() {
        let mut tracker = VoiceTracker::new();
        let mut now = 0;
        assert_eq!(tracker.final_save(None), None, "nothing learned");
        assert_eq!(tracker.final_save(Some(-24.0)), None, "nothing learned");
        speak(&mut tracker, RATE, -30.0, 25, false, &mut now);
        let last = tracker.final_save(None).expect("the estimate");
        assert!(is_rounded(last), "{last}");
        assert_near(tracker.estimate(), last, 0.05, "rounded estimate");
        assert_eq!(tracker.final_save(Some(last)), None, "already saved");
        // Even a change too small for the minute's rule is written at the end.
        assert_eq!(tracker.final_save(Some(last + 0.1)), Some(last));
        assert_eq!(tracker.final_save(Some(last - 0.1)), Some(last));
    }

    #[test]
    fn a_rate_change_keeps_what_was_learned() {
        let mut tracker = VoiceTracker::new();
        let mut now = 0;
        speak(&mut tracker, RATE, -30.0, 25, false, &mut now);
        let learned = tracker.estimate();
        assert_near(learned, -30.0, 0.3, "at 48 kHz");
        // The device moves to 16 kHz: what was learned stays.
        speak(&mut tracker, 16_000, -30.0, 1, false, &mut now);
        assert_near(tracker.estimate(), -30.0, 0.3, "after the switch");
        // Samples were lost: still there.
        tracker.read(&[0.0; 1_600], 16_000, 5_000, false, now);
        assert_near(tracker.estimate(), -30.0, 0.3, "after a loss");
        // The filter follows the new rate: a louder voice reads right.
        speak(&mut tracker, 16_000, -20.0, 200, false, &mut now);
        assert_near(tracker.estimate(), -20.0, 0.3, "200 s at 16 kHz");
        // So does a reopened tap.
        tracker.restart();
        speak(&mut tracker, RATE, -20.0, 1, false, &mut now);
        assert_near(tracker.estimate(), -20.0, 0.3, "after a restart");
        // A rate out of bounds (a section written by something else) is
        // ignored.
        tracker.read(&[1.0; 4_800], 1, 0, false, now);
        assert_near(tracker.estimate(), -20.0, 0.3, "bad rate ignored");
    }

    /// The APO's side of a section in memory: what it writes to the tap is
    /// a ramp, never real sound.
    fn apo_hears(
        section: &OwnedRing,
        reader: &mut Reader,
        first: usize,
        frames: usize,
    ) -> Vec<f32> {
        let said: Vec<f32> = (first..first + frames)
            .map(|i| i as f32 / 10_000.0)
            .collect();
        let mut block = said.clone();
        process_block(&section.view(), reader, 1_000, &mut block);
        said
    }

    #[test]
    fn two_readers_of_the_tap_get_the_same_samples() {
        let section = OwnedRing::with_sizes(16, 4_800);
        section.view().reset();
        let mut reader =
            Reader::claim(&section.view(), 1_000, std::process::id(), RATE, 1).expect("a slot");
        // The recorder reads the tap from the start.
        let mut recorder_from = u64::MAX;
        let mut recorded = Vec::new();
        recorder_from = read_tap(&section.view(), recorder_from, &mut recorded).next;
        let before = apo_hears(&section, &mut reader, 0, 480);
        recorder_from = read_tap(&section.view(), recorder_from, &mut recorded).next;
        assert_eq!(recorded, before);
        // The voice opens the tap later: it never reads what was said before.
        let mut voice = VoiceTap::default();
        let (tap, samples) = voice.read(&section.view());
        assert!(samples.is_empty());
        assert_eq!((tap.rate, tap.lost), (RATE, 0));
        // The next block reaches both: reading takes nothing away.
        let said = apo_hears(&section, &mut reader, 480, 960);
        let (tap, samples) = voice.read(&section.view());
        assert_eq!((samples, tap.rate, tap.lost), (said.as_slice(), RATE, 0));
        recorded.clear();
        read_tap(&section.view(), recorder_from, &mut recorded);
        assert_eq!(recorded, said);
        // Fed to the tracker, the voice's samples give its level, and the
        // tap keeps none of them.
        let more = apo_hears(&section, &mut reader, 1_440, 480);
        let mut tracker = VoiceTracker::new();
        voice.feed(&section.view(), &mut tracker, false, 100);
        assert_eq!(tracker.level(), rms_dbfs(&more));
        assert!(voice.read.is_empty());
    }

    #[test]
    fn a_reopened_tap_is_read_from_its_newest_sample() {
        let section = OwnedRing::with_sizes(16, 4_800);
        section.view().reset();
        let mut reader =
            Reader::claim(&section.view(), 1_000, std::process::id(), RATE, 1).expect("a slot");
        let mut voice = VoiceTap::default();
        apo_hears(&section, &mut reader, 0, 480);
        assert!(voice.read(&section.view()).1.is_empty());
        let said = apo_hears(&section, &mut reader, 480, 480);
        assert_eq!(voice.read(&section.view()).1, said.as_slice());
        // Closed, then opened again: what was said meanwhile is never read.
        apo_hears(&section, &mut reader, 960, 480);
        voice.restart();
        assert!(
            voice.read(&section.view()).1.is_empty(),
            "read what was said while the tap was closed"
        );
        let said = apo_hears(&section, &mut reader, 1_440, 480);
        assert_eq!(voice.read(&section.view()).1, said.as_slice());
    }

    /// 100 ms of a 1 kHz sine at `lufs`, from sample `first` on.
    fn sine_from(lufs: f32, first: usize) -> Vec<f32> {
        let peak = amplitude(lufs);
        (first..first + 4_800)
            .map(|k| {
                let t = k as f64 / f64::from(RATE);
                peak * (std::f64::consts::TAU * 1000.0 * t).sin() as f32
            })
            .collect()
    }

    #[test]
    fn a_phrase_cut_by_a_reopened_tap_or_lost_samples_is_not_learned() {
        for lost in [false, true] {
            let mut tracker = VoiceTracker::new();
            let mut now = 0;
            speak(&mut tracker, RATE, -30.0, 25, false, &mut now);
            let learned = tracker.estimate().expect("an estimate");
            // A louder phrase, cut in its middle: its end was not heard (a
            // tap opened again, or samples lost), its start may be a noise's.
            tone(&mut tracker, RATE, -20.0, 2, false, &mut now);
            now += 100;
            if lost {
                tracker.read(&sine_from(-20.0, 0), RATE, 4_800, false, now);
            } else {
                tracker.restart();
            }
            tone(&mut tracker, RATE, -20.0, 3, false, &mut now);
            speak(&mut tracker, RATE, -20.0, 1, false, &mut now);
            assert_near(
                tracker.estimate(),
                learned,
                0.05,
                if lost { "lost samples" } else { "tap reopened" },
            );
        }
    }

    #[test]
    fn the_level_is_the_rms_of_the_last_100_ms_across_reads() {
        let mut tracker = VoiceTracker::new();
        let mut now = 0;
        tone(&mut tracker, RATE, -30.0, 1, false, &mut now);
        // 10 ms 20 dB louder: the last 100 ms are 90 ms of the one and
        // 10 ms of the other (whole periods of each).
        let loud = sine_from(-10.0, 0);
        now += 10;
        tracker.read(&loud[..480], RATE, 0, false, now);
        let (quiet, loud) = (amplitude(-30.0), amplitude(-10.0));
        let mean_square = (0.9 * quiet * quiet + 0.1 * loud * loud) / 2.0;
        assert_near(
            tracker.level(),
            10.0 * mean_square.log10(),
            0.1,
            "the last 100 ms",
        );
    }

    #[test]
    fn the_save_thresholds_hold_at_their_exact_value() {
        // Estimates are rounded to 0.1: 0.5 dB, the smallest move saved
        // during the run, is.
        assert_eq!(
            SavePolicy::default().due(Some(-30.5), Some(-30.0), 0),
            Some(-30.5)
        );
        assert_eq!(SavePolicy::default().due(Some(-30.4), Some(-30.0), 0), None);
        // At the end, 0.05 dB from the value saved, which may not be one of
        // ours (an older build, a hand edit), is written.
        let mut tracker = VoiceTracker::new();
        let mut now = 0;
        speak(&mut tracker, RATE, -30.0, 25, false, &mut now);
        let last = tracker.final_save(None).expect("an estimate");
        assert_eq!(tracker.final_save(Some(last + 0.05)), Some(last));
        assert_eq!(tracker.final_save(Some(last - 0.05)), Some(last));
        assert_eq!(tracker.final_save(Some(last + 0.04)), None);
    }

    #[test]
    fn a_wait_lasts_its_time_unless_stopping() {
        let stop = Stop::default();
        let started = Instant::now();
        assert!(
            stop.wait(Duration::from_millis(30)),
            "stopping, not stopped"
        );
        assert!(started.elapsed() >= Duration::from_millis(30), "short wait");
        // Stopped during a wait: it ends then.
        let stop = Arc::new(Stop::default());
        let flag = Arc::clone(&stop);
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            flag.0.store(true, Ordering::Release);
        });
        let started = Instant::now();
        assert!(!stop.wait(Duration::from_secs(10)), "not told of the stop");
        assert!(started.elapsed() < Duration::from_secs(5), "waited on");
        stopper.join().expect("the stopper");
        // Stopped already: no wait.
        let started = Instant::now();
        assert!(!stop.wait(Duration::from_secs(10)));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn stopping_the_voice_thread_waits_for_its_end() {
        let stop = Arc::new(Stop::default());
        let flag = Arc::clone(&stop);
        let ended = Arc::new(AtomicBool::new(false));
        let end = Arc::clone(&ended);
        let handle = std::thread::spawn(move || {
            while flag.wait(STOP_CHECK) {}
            end.store(true, Ordering::Release);
        });
        VoiceThread {
            stop,
            handle: Some(handle),
        }
        .stop();
        assert!(ended.load(Ordering::Acquire), "stopped before its end");
    }

    /// A voice: a 1 kHz sine at `lufs` in phrases of 9.5 s, each followed
    /// by a 0.5 s pause.
    fn phrases(lufs: f32, sample: u64) -> f32 {
        if sample % 480_000 >= 456_000 {
            return 0.0;
        }
        let t = sample as f64 / f64::from(RATE);
        amplitude(lufs) * (std::f64::consts::TAU * 1000.0 * t).sin() as f32
    }

    /// The microphone « Suivre ma voix » follows, and another one an
    /// application opened, as the tap names them.
    const HEADSET: u64 = 0x4845_4144;
    const WEBCAM: u64 = 0x5745_4243;

    /// The voice thread's system in memory: the APO's section shows up
    /// after `missing` looks; once open, each APO reader writes the next
    /// 100 ms of [`phrases`] at its microphone's loudness at each wait of
    /// [`POLL`] (the tap keeps one of them); the thread is stopped by its
    /// `polls`-th wait.
    struct FakeVoiceIo {
        section: OwnedRing,
        /// The APO's readers in the order they were claimed, each with its
        /// microphone and how loud it hears the user (LUFS).
        apos: Vec<(Reader, u64, f32)>,
        /// What each look at the microphones gives, in turn; no look once
        /// they run out.
        mics: VecDeque<MicLook>,
        /// The microphone the tap was asked for, at each wait.
        tapped: Vec<u64>,
        /// The microphone the tap was asked for while each look ran (the
        /// helper, slow).
        looked: Vec<u64>,
        /// Windows' default microphone.
        default: Option<String>,
        /// The replay recorder's lane A1, looking at the copy at each look.
        a1: Option<A1Probe>,
        missing: usize,
        open: bool,
        said: u64,
        now: u64,
        polls: usize,
        waits: Vec<Duration>,
        stopped: bool,
        audible: bool,
        save_fails: bool,
        /// The section is set up again at the end of this wait (counted from 1).
        reset_at: Option<usize>,
        /// Windows takes this default microphone at the end of this wait.
        default_at: Option<(usize, String)>,
        /// Each save asked for, and whether the thread was stopped then.
        saves: Vec<(f32, bool)>,
        /// The level stored, at each wait.
        level: Arc<LevelCell>,
        levels: Vec<Option<f32>>,
    }

    impl FakeVoiceIo {
        /// The headset alone, heard at −30 LUFS, and followed.
        fn new(missing: usize, polls: usize, level: &Arc<LevelCell>) -> FakeVoiceIo {
            let section = OwnedRing::new();
            section.view().reset();
            FakeVoiceIo {
                section,
                apos: Vec::new(),
                mics: VecDeque::from([MicLook::Found(HEADSET)]),
                tapped: Vec::new(),
                looked: Vec::new(),
                default: None,
                a1: None,
                missing,
                open: false,
                said: 0,
                now: 0,
                polls,
                waits: Vec::new(),
                stopped: false,
                audible: false,
                save_fails: false,
                reset_at: None,
                default_at: None,
                saves: Vec::new(),
                level: Arc::clone(level),
                levels: Vec::new(),
            }
            .hearing(&[(HEADSET, -30.0)])
        }

        /// The APO readers of `mics` (microphone, loudness), claimed in
        /// that order, instead of the headset alone.
        fn hearing(mut self, mics: &[(u64, f32)]) -> FakeVoiceIo {
            self.apos = mics
                .iter()
                .map(|&(mic, lufs)| {
                    let view = self.section.view();
                    let reader = Reader::claim_for(&view, 1, std::process::id(), mic, RATE, 1)
                        .expect("a slot");
                    (reader, mic, lufs)
                })
                .collect();
            self
        }

        /// The tap's microphone, as the APO reads it in the section.
        fn tap_endpoint(&self) -> u64 {
            let index = lc_mic_ring::header_layout()
                .iter()
                .position(|(name, _)| *name == "tap_endpoint")
                .expect("the field");
            self.section.view().fields()[index].load()
        }
    }

    impl VoiceIo for FakeVoiceIo {
        type Link = ();

        fn open(&mut self) -> Option<()> {
            if self.missing > 0 {
                self.missing -= 1;
                return None;
            }
            self.open = true;
            Some(())
        }

        fn view<'a>(&'a self, _link: &'a ()) -> View<'a> {
            self.section.view()
        }

        fn audible(&self) -> bool {
            self.audible
        }

        fn save(&mut self, lufs: f32) -> Option<Option<f32>> {
            self.saves.push((lufs, self.stopped));
            (!self.save_fails).then_some(Some(lufs))
        }

        fn now_ms(&self) -> u64 {
            self.now
        }

        fn ring_ms(&self) -> u64 {
            self.now
        }

        fn default_mic(&self) -> Option<String> {
            self.default.clone()
        }

        fn voice_mic(&mut self) -> MicLook {
            self.looked.push(self.tap_endpoint());
            if let Some(a1) = &mut self.a1 {
                a1.look(self.now, &self.section.view());
            }
            self.mics.pop_front().unwrap_or(MicLook::Kept)
        }

        fn wait(&mut self, duration: Duration) -> bool {
            self.levels.push(self.level.load());
            self.tapped.push(self.tap_endpoint());
            self.waits.push(duration);
            for _ in 0..duration.as_millis() / 10 {
                self.now += 10;
                if self.open {
                    let view = self.section.view();
                    for (reader, _, lufs) in &mut self.apos {
                        let lufs = *lufs;
                        let mut block: Vec<f32> = (self.said..self.said + 480)
                            .map(|sample| phrases(lufs, sample))
                            .collect();
                        process_block(&view, reader, self.now, &mut block);
                    }
                    self.said += 480;
                }
            }
            if self.reset_at == Some(self.waits.len()) {
                // The APO sets the section up again: no microphone named,
                // its readers claim their slots anew.
                let view = self.section.view();
                view.reset();
                for (reader, mic, _) in &mut self.apos {
                    *reader = Reader::claim_for(&view, self.now, std::process::id(), *mic, RATE, 1)
                        .expect("a slot");
                }
            }
            if let Some((at, default)) = &self.default_at {
                if *at == self.waits.len() {
                    self.default = Some(default.clone());
                }
            }
            self.stopped = self.waits.len() >= self.polls;
            !self.stopped
        }
    }

    #[test]
    fn the_voice_thread_waits_for_the_section_then_learns_and_saves_once() {
        let level = Arc::new(LevelCell::default());
        let mut io = FakeVoiceIo::new(3, 400, &level);
        learn(&mut io, None, &level);
        // Looked for every 2 s while missing, then read every 100 ms.
        assert_eq!(io.waits[..3], [RETRY; 3]);
        assert!(io.waits[3..].iter().all(|&wait| wait == POLL));
        assert_eq!(io.levels[..3], [None; 3], "a level without a section");
        assert!(
            io.levels
                .iter()
                .any(|level| level.is_some_and(|dbfs| dbfs > -40.0)),
            "the voice's level never shown"
        );
        assert_eq!(level.load(), None, "a level left once stopped");
        // Its first estimate saved at once, and once: it never moved.
        let [(saved, false)] = io.saves[..] else {
            panic!("{:?}", io.saves);
        };
        assert!((saved + 30.0).abs() < 0.3, "{saved}");
        // The value in the settings is the one compared with.
        let mut io = FakeVoiceIo::new(0, 400, &level);
        learn(&mut io, Some(saved), &level);
        assert!(io.saves.is_empty(), "saved again: {:?}", io.saves);
    }

    #[test]
    fn the_voice_thread_saves_its_estimate_when_stopped_if_no_save_went_through() {
        let level = Arc::new(LevelCell::default());
        let mut io = FakeVoiceIo::new(0, 400, &level);
        io.save_fails = true;
        learn(&mut io, None, &level);
        let [(during, false), (last, true)] = io.saves[..] else {
            panic!("{:?}", io.saves);
        };
        assert_eq!(during, last);
    }

    #[test]
    fn the_voice_thread_learns_nothing_while_a_sound_is_audible() {
        let level = Arc::new(LevelCell::default());
        let mut io = FakeVoiceIo::new(0, 400, &level);
        io.audible = true;
        learn(&mut io, None, &level);
        assert!(io.saves.is_empty(), "{:?}", io.saves);
        // Its level is still the microphone's.
        assert!(io.levels.iter().any(Option::is_some));
    }

    /// The highest level shown over `levels`, in dBFS.
    fn loudest(levels: &[Option<f32>]) -> f32 {
        levels.iter().flatten().copied().fold(f32::MIN, f32::max)
    }

    // Discord opened the webcam first, and it hears the user far louder:
    // the voice is still learned from the headset « Suivre ma voix »
    // follows (Windows' default microphone when it is equipped).
    #[test]
    fn the_voice_thread_learns_the_followed_microphone_even_opened_second() {
        let level = Arc::new(LevelCell::default());
        let mut io = FakeVoiceIo::new(0, 400, &level).hearing(&[(WEBCAM, -10.0), (HEADSET, -30.0)]);
        learn(&mut io, None, &level);
        assert!(
            io.tapped.iter().all(|&mic| mic == HEADSET),
            "{:?}",
            io.tapped
        );
        let [(saved, false)] = io.saves[..] else {
            panic!("{:?}", io.saves);
        };
        assert!((saved + 30.0).abs() < 0.3, "learned {saved} LUFS");
        assert!(loudest(&io.levels) < -25.0, "the webcam's level shown");
    }

    #[test]
    fn a_change_of_the_followed_microphone_changes_what_is_heard() {
        let level = Arc::new(LevelCell::default());
        let mut io = FakeVoiceIo::new(0, 200, &level).hearing(&[(WEBCAM, -10.0), (HEADSET, -30.0)]);
        // The webcam first, then the headset from the 50th look on (it was
        // plugged in and became Windows' default), in the middle of a
        // phrase: what the webcam heard just before is never shown.
        io.mics = std::iter::once(MicLook::Found(WEBCAM))
            .chain(std::iter::repeat_n(MicLook::Kept, 49))
            .chain([MicLook::Found(HEADSET)])
            .collect();
        learn(&mut io, None, &level);
        assert!(
            io.tapped[..50].iter().all(|&mic| mic == WEBCAM),
            "{:?}",
            io.tapped
        );
        assert!(
            io.tapped[50..].iter().all(|&mic| mic == HEADSET),
            "{:?}",
            io.tapped
        );
        assert!(loudest(&io.levels[..50]) > -15.0, "the webcam never heard");
        assert!(
            loudest(&io.levels[50..]) < -25.0,
            "the webcam heard after the change"
        );
        assert!(loudest(&io.levels[50..]) > -35.0, "the headset never heard");
    }

    #[test]
    fn without_a_followed_microphone_nothing_is_learned_nor_shown() {
        for mics in [vec![], vec![MicLook::Found(0)]] {
            let level = Arc::new(LevelCell::default());
            let mut io = FakeVoiceIo::new(0, 400, &level);
            io.mics = mics.into();
            learn(&mut io, None, &level);
            assert!(io.saves.is_empty(), "{:?}", io.saves);
            assert!(io.levels.iter().all(Option::is_none), "{:?}", io.levels);
            // The tap carries any microphone, for the replays.
            assert!(io.tapped.iter().all(|&mic| mic == 0), "{:?}", io.tapped);
        }
    }

    #[test]
    fn the_microphone_is_looked_at_first_then_after_each_change_or_a_failed_look() {
        let mut follow = MicFollow::default();
        let mut looks = 0;
        // Looks with `found` at `now` after `changes`: what the voice
        // thread gets, and whether the helper was asked.
        let mut look = |changes: u64, now: u64, found: Option<u64>| -> (MicLook, bool) {
            let before = looks;
            let got = follow.look(changes, now, || {
                looks += 1;
                found
            });
            (got, looks > before)
        };
        assert_eq!(
            look(0, 0, Some(HEADSET)),
            (MicLook::Found(HEADSET), true),
            "first"
        );
        assert_eq!(
            look(0, 100_000, Some(WEBCAM)),
            (MicLook::Kept, false),
            "no change"
        );
        assert_eq!(
            look(1, 100_000, Some(WEBCAM)),
            (MicLook::Found(WEBCAM), true),
            "a change"
        );
        assert_eq!(look(1, 200_000, Some(HEADSET)), (MicLook::Kept, false));
        // A failed look (the helper failed): looked at again a while
        // later, not at each poll.
        assert_eq!(look(2, 200_000, None), (MicLook::Failed, true));
        let retry = 200_000 + MIC_RETRY_MS;
        assert_eq!(
            look(2, retry - 1, Some(0)),
            (MicLook::Kept, false),
            "too soon"
        );
        assert_eq!(
            look(2, retry, Some(0)),
            (MicLook::Found(0), true),
            "looked again"
        );
        assert_eq!(
            look(2, 200_000 + 3 * MIC_RETRY_MS, Some(1)),
            (MicLook::Kept, false),
            "found since"
        );
        // A change while a failed look waits: looked at at once.
        assert_eq!(look(3, 300_000, None), (MicLook::Failed, true));
        assert_eq!(
            look(4, 300_001, Some(HEADSET)),
            (MicLook::Found(HEADSET), true)
        );
    }

    /// Windows' default microphone and another one, by ID: the APO keys
    /// its readers with them.
    const DEFAULT_ID: &str = "{0.0.1.00000000}.{default}";
    const OTHER_ID: &str = "{0.0.1.00000000}.{other}";
    /// A microphone the component is not on (no APO stream reads it).
    const BARE_ID: &str = "{0.0.1.00000000}.{bare}";

    /// A capture lane A1 holds in these tests: it never stops.
    struct StillOpen;

    impl HeldCapture for StillOpen {
        fn is_running(&self) -> bool {
            true
        }
    }

    /// The replay recorder's lane A1, Windows' default being
    /// [`DEFAULT_ID`]: whether it reads the copy at each of its looks, and
    /// how many times it opened the microphone.
    #[derive(Default)]
    struct A1Probe {
        holder: MicHolder<StillOpen>,
        copy: Vec<bool>,
        opens: usize,
    }

    impl A1Probe {
        fn look(&mut self, now: u64, view: &View<'_>) {
            let opens = &mut self.opens;
            let open = |_: &str, _: Arc<AtomicBool>| {
                *opens += 1;
                Ok(StillOpen)
            };
            let default = || Some(DEFAULT_ID.to_owned());
            let copied = lc_mic_ring::tap_endpoint(view);
            self.holder
                .check(now, default, copied, open, &mut || {})
                .expect("opened");
            self.copy.push(self.holder.reads_copy());
        }
    }

    /// The headset as Windows' default (Discord opened the webcam first):
    /// both with an APO stream.
    fn default_and_other(polls: usize, level: &Arc<LevelCell>) -> FakeVoiceIo {
        let mut io = FakeVoiceIo::new(0, polls, level).hearing(&[
            (endpoint_key(OTHER_ID), -10.0),
            (endpoint_key(DEFAULT_ID), -30.0),
        ]);
        io.default = Some(DEFAULT_ID.to_owned());
        io
    }

    /// The default microphone is equipped (an APO stream runs on it):
    /// before the helper answers, the tap already carries it, so lane A1
    /// reads it from its first look and never opens it again.
    #[test]
    fn before_the_helper_answers_the_tap_carries_the_equipped_default() {
        let default = endpoint_key(DEFAULT_ID);
        let level = Arc::new(LevelCell::default());
        let mut io = default_and_other(100, &level);
        io.mics = [MicLook::Found(default)].into();
        io.a1 = Some(A1Probe::default());
        learn(&mut io, None, &level);
        assert_eq!(io.looked[0], default, "while the helper ran");
        assert!(
            io.tapped.iter().all(|&mic| mic == default),
            "{:?}",
            io.tapped
        );
        let a1 = io.a1.take().expect("the probe");
        assert!(a1.copy.iter().all(|&copy| copy), "{:?}", a1.copy);
        assert_eq!(a1.opens, 1);
    }

    /// The helper failed: the voice is followed on the equipped default all
    /// the same, lane A1 included.
    #[test]
    fn after_the_helper_failed_the_tap_carries_the_equipped_default() {
        let default = endpoint_key(DEFAULT_ID);
        let level = Arc::new(LevelCell::default());
        let mut io = default_and_other(400, &level);
        io.mics = [MicLook::Failed].into();
        io.a1 = Some(A1Probe::default());
        learn(&mut io, None, &level);
        assert!(
            io.looked.iter().all(|&mic| mic == default),
            "{:?}",
            io.looked
        );
        assert!(
            io.tapped.iter().all(|&mic| mic == default),
            "{:?}",
            io.tapped
        );
        let a1 = io.a1.take().expect("the probe");
        assert!(a1.copy.iter().all(|&copy| copy), "{:?}", a1.copy);
        assert_eq!(a1.opens, 1);
        let [(saved, false)] = io.saves[..] else {
            panic!("{:?}", io.saves);
        };
        assert!((saved + 30.0).abs() < 0.3, "learned {saved} LUFS");
    }

    /// No APO stream runs on the default microphone (the component is not
    /// on it) and the helper failed: no microphone is named, nothing is
    /// learned nor shown; and so once a look fails after the helper named
    /// one.
    #[test]
    fn with_the_default_not_equipped_a_failed_helper_names_no_microphone() {
        let other = endpoint_key(OTHER_ID);
        let level = Arc::new(LevelCell::default());
        let mut io = FakeVoiceIo::new(0, 400, &level).hearing(&[(other, -10.0)]);
        io.default = Some(DEFAULT_ID.to_owned());
        io.mics = [MicLook::Failed].into();
        learn(&mut io, None, &level);
        assert!(io.looked.iter().all(|&mic| mic == 0), "{:?}", io.looked);
        assert!(io.tapped.iter().all(|&mic| mic == 0), "{:?}", io.tapped);
        assert!(io.saves.is_empty(), "{:?}", io.saves);
        assert!(io.levels.iter().all(Option::is_none), "{:?}", io.levels);
        // The other one named, then a look failed: none any more.
        let mut io = FakeVoiceIo::new(0, 60, &level).hearing(&[(other, -10.0)]);
        io.default = Some(DEFAULT_ID.to_owned());
        io.mics = std::iter::once(MicLook::Found(other))
            .chain(std::iter::repeat_n(MicLook::Kept, 29))
            .chain([MicLook::Failed])
            .collect();
        learn(&mut io, None, &level);
        assert!(
            io.tapped[..30].iter().all(|&mic| mic == other),
            "{:?}",
            io.tapped
        );
        assert!(
            io.tapped[30..].iter().all(|&mic| mic == 0),
            "{:?}",
            io.tapped
        );
    }

    /// The helper answers late, naming the default followed until then: the
    /// stream goes on, so what is heard and saved is what it would be with
    /// the answer from the start.
    #[test]
    fn the_helpers_answer_of_the_followed_microphone_keeps_the_stream() {
        let default = endpoint_key(DEFAULT_ID);
        let run = |mics: Vec<MicLook>| {
            let level = Arc::new(LevelCell::default());
            let mut io = default_and_other(400, &level);
            io.mics = mics.into();
            learn(&mut io, None, &level);
            (io.levels, io.saves, io.tapped)
        };
        let at_once = run(vec![MicLook::Found(default)]);
        let late = run(std::iter::once(MicLook::Failed)
            .chain(std::iter::repeat_n(MicLook::Kept, 29))
            .chain([MicLook::Found(default)])
            .collect());
        assert_eq!(at_once.1.len(), 1, "{:?}", at_once.1);
        assert_eq!(late, at_once);
    }

    /// Windows' default turns to a microphone the component is not on, and
    /// the helper names another, equipped one: the tap turns to it at the
    /// answer (the default is read again then, not up to a second later),
    /// and what is shown with it.
    #[test]
    fn the_helpers_answer_of_another_microphone_turns_the_tap_to_it() {
        let default = endpoint_key(DEFAULT_ID);
        let other = endpoint_key(OTHER_ID);
        let level = Arc::new(LevelCell::default());
        let mut io = default_and_other(200, &level);
        io.mics = std::iter::once(MicLook::Found(default))
            .chain(std::iter::repeat_n(MicLook::Kept, 54))
            .chain([MicLook::Found(other)])
            .collect();
        io.default_at = Some((55, BARE_ID.to_owned()));
        learn(&mut io, None, &level);
        assert!(
            io.tapped[..55].iter().all(|&mic| mic == default),
            "{:?}",
            io.tapped
        );
        assert!(
            io.tapped[55..].iter().all(|&mic| mic == other),
            "{:?}",
            io.tapped
        );
        assert!(loudest(&io.levels[..55]) < -25.0, "the other heard before");
        assert!(loudest(&io.levels[55..]) > -15.0, "the other never heard");
    }

    /// Windows' default turns to another equipped microphone (an APO stream
    /// runs on it) and the helper says nothing more: the tap carries it
    /// within the second, never the former one with the board's sounds in
    /// lane A1 until the helper answers.
    #[test]
    fn a_new_equipped_default_is_followed_within_a_second_without_the_helper() {
        let default = endpoint_key(DEFAULT_ID);
        let other = endpoint_key(OTHER_ID);
        let level = Arc::new(LevelCell::default());
        let mut io = default_and_other(100, &level);
        io.mics = [MicLook::Found(default)].into();
        io.default_at = Some((45, OTHER_ID.to_owned()));
        learn(&mut io, None, &level);
        let turned = io
            .tapped
            .iter()
            .position(|&mic| mic == other)
            .unwrap_or_else(|| panic!("never turned: {:?}", io.tapped));
        assert!((45..55).contains(&turned), "turned at {turned}");
        assert!(
            io.tapped[..turned].iter().all(|&mic| mic == default),
            "{:?}",
            io.tapped
        );
        assert!(
            io.tapped[turned..].iter().all(|&mic| mic == other),
            "{:?}",
            io.tapped
        );
    }

    /// Windows' default is read once a second, and again at once after each
    /// answer of the helper (or a failed look); while equipped it wins over
    /// the answer, which counts only otherwise.
    #[test]
    fn the_default_is_read_every_second_and_again_after_each_answer() {
        let section = OwnedRing::new();
        let view = section.view();
        view.reset();
        let default_key = endpoint_key(DEFAULT_ID);
        let _apo =
            Reader::claim_for(&view, 1, std::process::id(), default_key, RATE, 1).expect("a slot");
        let reads = std::cell::Cell::new(0);
        let default = || {
            reads.set(reads.get() + 1);
            Some(DEFAULT_ID.to_owned())
        };
        let mut choice = VoiceChoice::default();
        assert_eq!(choice.mic(0, default, &view, 1), default_key);
        assert_eq!(
            choice.mic(DEFAULT_CHECK_MS - 1, default, &view, 1),
            default_key
        );
        assert_eq!(reads.get(), 1, "read again within the second");
        assert_eq!(choice.mic(DEFAULT_CHECK_MS, default, &view, 1), default_key);
        assert_eq!(reads.get(), 2, "not read again after a second");
        let other = endpoint_key(OTHER_ID);
        choice.take(MicLook::Found(other));
        let at = DEFAULT_CHECK_MS + 1;
        assert_eq!(choice.mic(at, default, &view, 1), default_key);
        assert_eq!(reads.get(), 3, "not read again after the answer");
        choice.take(MicLook::Kept);
        assert_eq!(choice.mic(at + 1, default, &view, 1), default_key);
        assert_eq!(reads.get(), 3, "read again with nothing new");
        let at = at + DEFAULT_CHECK_MS;
        assert_eq!(choice.mic(at, default, &view, 1), default_key);
        assert_eq!(reads.get(), 4, "not read every second with an answer");
        choice.take(MicLook::Failed);
        assert_eq!(choice.mic(at + 1, default, &view, 1), default_key);
        assert_eq!(reads.get(), 5, "not read again after a failed look");
        // A default the component is not on, or none: the helper's answer.
        choice.take(MicLook::Found(other));
        let bare = || Some(BARE_ID.to_owned());
        assert_eq!(choice.mic(at + 2, bare, &view, 1), other);
        choice.take(MicLook::Found(other));
        assert_eq!(choice.mic(at + 3, || None, &view, 1), other);
        choice.take(MicLook::Failed);
        assert_eq!(choice.mic(at + 4, || None, &view, 1), 0);
    }

    /// The helper never answers and the thread is stopped: the look gives
    /// up at once, so the stop never waits for the helper.
    #[cfg(windows)]
    #[test]
    fn a_helper_that_never_answers_never_holds_the_stop() {
        let temp = tempfile::tempdir().unwrap();
        let helper = crate::soundboard::mic_setup::stuck_helper(temp.path());
        let stop = Arc::new(Stop::default());
        let flag = Arc::clone(&stop);
        let started = Instant::now();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag.0.store(true, Ordering::Release);
        });
        assert_eq!(voice_key_of(Some(&helper), &stop), None);
        let took = started.elapsed();
        stopper.join().unwrap();
        assert!(took < Duration::from_secs(2), "stopped after {took:?}");
    }

    /// The look gives the key the helper's answer names: 0 for none
    /// equipped, an answer all the same; without the helper, none.
    #[cfg(windows)]
    #[test]
    fn the_voice_look_gives_the_helpers_answer() {
        let temp = tempfile::tempdir().unwrap();
        let lines = ["bundled_version=7", "registered=false", "installed=false"];
        let helper = crate::soundboard::mic_setup::fake_helper(temp.path(), &lines, 4);
        let stop = Stop::default();
        assert_eq!(voice_key_of(Some(&helper), &stop), Some(0), "an answer");
        assert_eq!(voice_key_of(None, &stop), None, "no helper");
    }

    /// The APO set the section up again in the middle (it names no
    /// microphone then): the tap is asked for the followed one again at the
    /// next read, without a change of microphone.
    #[test]
    fn a_section_set_up_again_is_asked_for_the_followed_microphone_at_the_next_read() {
        let level = Arc::new(LevelCell::default());
        let mut io = FakeVoiceIo::new(0, 60, &level);
        io.reset_at = Some(30);
        learn(&mut io, None, &level);
        assert!(
            io.tapped.iter().all(|&mic| mic == HEADSET),
            "{:?}",
            io.tapped
        );
    }
}
