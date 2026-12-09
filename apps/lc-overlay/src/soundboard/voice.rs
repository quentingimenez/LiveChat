//! The loudness of the user's voice, learned from the microphone APO's tap
//! (the clean microphone it writes while an application uses it), for the
//! microphone gain's voice mode.
//!
//! [`VoiceTracker`] measures what the tap gives ([`VoiceLoudness`]) and
//! says when the estimate is worth saving; [`VoiceTap`] reads the tap
//! beside the replay recorder, from its newest sample on. The thread that
//! runs them ([`start`]) is Windows-only (the APO's section): elsewhere
//! nothing is learned. Only the number is kept: no sample outlives the
//! 400 ms block being measured.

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
    /// Waits `duration`, or less once stopping: `false` then.
    pub fn wait(&self, duration: Duration) -> bool {
        let until = Instant::now() + duration;
        while !self.0.load(Ordering::Acquire) {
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

/// Reads the tap every [`POLL`] while the APO's section is there, looks
/// for it every [`RETRY`] otherwise; saves the last estimate when stopped.
#[cfg(windows)]
fn run(app: &AppHandle<Wry>, stop: &Stop, level: &LevelCell) {
    use lc_win_audio::MicLink;

    let started = Instant::now();
    let now_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut link: Option<MicLink> = None;
    let mut tap = VoiceTap::default();
    let mut tracker = VoiceTracker::new();
    // Only this thread writes it: read once, then kept here.
    let mut saved = saved_voice_lufs(app);
    loop {
        if link.is_none() {
            match MicLink::open() {
                Ok(opened) => {
                    link = Some(opened);
                    tap.restart();
                    tracker.restart();
                }
                Err(_) => {
                    level.store(None);
                    if !stop.wait(RETRY) {
                        break;
                    }
                    continue;
                }
            }
        }
        if let Some(open) = &link {
            let audible = app.state::<super::SoundboardState>().is_audible();
            tap.feed(&open.view(), &mut tracker, audible, now_ms());
        }
        level.store(tracker.level());
        if let Some(lufs) = tracker.pending_save(saved, now_ms()) {
            if let Some(written) = save_voice_lufs(app, lufs) {
                saved = written;
            }
        }
        if !stop.wait(POLL) {
            break;
        }
    }
    level.store(None);
    if let Some(lufs) = tracker.final_save(saved) {
        let _written = save_voice_lufs(app, lufs);
    }
}

#[cfg(test)]
mod tests {
    use lc_mic_ring::{process_block, read_tap, OwnedRing, Reader};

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
        let mut reader = Reader::claim(&section.view(), 1_000, RATE, 1).expect("a slot");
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
}
