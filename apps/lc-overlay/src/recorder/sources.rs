//! The pure parts of the capture threads: the microphone read from the
//! APO's tap (A1), the stamp of a microphone block, the packets of an
//! application (A3–A8), the captures to start and stop, the lane key and
//! label of an application, the delay before a capture that failed is
//! tried again, and where a replay ends.

use std::collections::{BTreeMap, BTreeSet};

use lc_mic_ring::{View, MAX_RATE, MIN_RATE};
use lc_recorder::{Clock, Recorder, Resampler, StreamId, SAMPLE_RATE};

/// Ticks of the performance counter per second, as WASAPI stamps packets.
pub const TICKS_PER_SECOND: u64 = 10_000_000;
/// A capture that failed to start is not tried again before this long.
pub const RETRY_MS: u64 = 30_000;
/// A replay ends this many frames (100 ms) before the moment it is saved:
/// the newest packets of every source have arrived by then.
pub const END_MARGIN_FRAMES: u64 = 4_800;
/// Channels of an application's packets (stereo, as the loopback gives).
const APP_CHANNELS: usize = 2;

/// The stamp of the first of `samples` samples at `rate` that were read at
/// `now`, the newest written just before.
pub fn block_start(now: u64, samples: usize, rate: u32) -> u64 {
    if rate == 0 {
        return now;
    }
    let span = samples as u128 * u128::from(TICKS_PER_SECOND) / u128::from(rate);
    now.saturating_sub(u64::try_from(span).unwrap_or(u64::MAX))
}

/// A1: moves the clean microphone the APO writes to its tap onto lane A1,
/// resampled to 48 kHz and placed by the time it was read.
#[derive(Debug)]
pub struct MicTap {
    /// Tap position of the next sample to read; one from the future starts
    /// at the newest sample.
    from: u64,
    resampler: Option<Resampler>,
    read: Vec<f32>,
    resampled: Vec<f32>,
}

impl Default for MicTap {
    fn default() -> MicTap {
        MicTap {
            from: u64::MAX,
            resampler: None,
            read: Vec::new(),
            resampled: Vec::new(),
        }
    }
}

impl MicTap {
    /// A section was opened (again): reading starts at its newest sample,
    /// as a new stream. What the microphone said before is never kept.
    pub fn restart(&mut self) {
        self.from = u64::MAX;
        self.resampler = None;
    }

    /// Moves what the tap received since the last read to `recorder`.
    /// `now` gives the performance counter (100 ns units) once the tap is
    /// read. Samples were lost, or the rate changed: the microphone starts
    /// a new stream, placed on its own stamp. A rate out of the section's
    /// bounds (a section written by something else) is ignored.
    pub fn read(
        &mut self,
        view: &View<'_>,
        now: impl FnOnce() -> u64,
        clock: Clock,
        recorder: &mut Recorder,
    ) {
        self.read.clear();
        let tap = lc_mic_ring::read_tap(view, self.from, &mut self.read);
        let now = now();
        self.from = tap.next;
        if self.read.is_empty() || !(MIN_RATE..=MAX_RATE).contains(&tap.rate) {
            return;
        }
        let continuous = tap.lost == 0
            && self
                .resampler
                .as_ref()
                .is_some_and(|current| current.input_rate() == tap.rate);
        if !continuous {
            self.resampler = None;
            recorder.end_stream(StreamId::Mic);
        }
        let resampler = self
            .resampler
            .get_or_insert_with(|| Resampler::new(tap.rate, SAMPLE_RATE));
        self.resampled.clear();
        resampler.process(&self.read, &mut self.resampled);
        let stamp = clock.frame(block_start(now, self.read.len(), tap.rate));
        recorder.push_mic(stamp, &self.resampled);
    }
}

/// A3–A8: moves the packets of one application's loopback onto its lane.
#[derive(Debug)]
pub struct AppStream {
    pid: u32,
    key: String,
    label: String,
    /// Timeline position right after the previous packet's stamp.
    next: Option<u64>,
}

impl AppStream {
    /// The stream of process `pid`, whose lane key and label are `key` and
    /// `label` ([`app_key`], [`app_label`]).
    pub fn new(pid: u32, key: String, label: String) -> AppStream {
        AppStream {
            pid,
            key,
            label,
            next: None,
        }
    }

    /// Places one packet of interleaved stereo `samples`: on the timeline
    /// position of `ticks` (100 ns units), or right after the previous
    /// packet when WASAPI flags its time as wrong (`None`; dropped when no
    /// packet came before). After a `discontinuity` (frames lost before
    /// it), the stream starts over on the packet's own stamp. `now_ms`
    /// orders the applications' activity.
    pub fn push(
        &mut self,
        ticks: Option<u64>,
        discontinuity: bool,
        samples: &[f32],
        clock: Clock,
        now_ms: u64,
        recorder: &mut Recorder,
    ) {
        if discontinuity {
            self.next = None;
            recorder.end_stream(StreamId::Process(self.pid));
        }
        let Some(stamp) = ticks.map(|ticks| clock.frame(ticks)).or(self.next) else {
            return;
        };
        let frames = (samples.len() / APP_CHANNELS) as u64;
        self.next = Some(stamp.saturating_add(frames));
        recorder.push_process(self.pid, &self.key, &self.label, stamp, samples, now_ms);
    }
}

/// Where a replay saved at timeline position `now` ends.
pub fn replay_end(now: u64) -> u64 {
    now.saturating_sub(END_MARGIN_FRAMES)
}

/// The captures to start and those to stop to go from `running` to
/// `wanted`, each in increasing order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub start: Vec<u32>,
    pub stop: Vec<u32>,
}

pub fn capture_changes(running: &BTreeSet<u32>, wanted: &[u32]) -> Changes {
    let wanted: BTreeSet<u32> = wanted.iter().copied().collect();
    Changes {
        start: wanted.difference(running).copied().collect(),
        stop: running.difference(&wanted).copied().collect(),
    }
}

/// The lane key of an application: its executable's path when known, else
/// its file name, case ignored. Processes of one executable share a lane.
pub fn app_key(path: Option<&str>, exe: &str) -> String {
    path.filter(|path| !path.is_empty())
        .unwrap_or(exe)
        .to_lowercase()
}

/// The name of an application's lane: its executable's file name without
/// `.exe` (`Discord`, `chrome`).
pub fn app_label(exe: &str) -> String {
    let name = exe.trim();
    let stem = match name.len().checked_sub(4) {
        Some(cut)
            if name
                .get(cut..)
                .is_some_and(|ext| ext.eq_ignore_ascii_case(".exe")) =>
        {
            name.get(..cut).unwrap_or(name)
        }
        _ => name,
    };
    if stem.trim().is_empty() {
        "Application".to_owned()
    } else {
        stem.to_owned()
    }
}

/// When each capture that failed to start may be tried again.
#[derive(Debug, Clone, Default)]
pub struct Retry {
    failed: BTreeMap<u32, u64>,
}

impl Retry {
    /// A capture of `pid` may be started at `now_ms`.
    pub fn allows(&self, pid: u32, now_ms: u64) -> bool {
        self.failed
            .get(&pid)
            .is_none_or(|failed| now_ms >= failed.saturating_add(RETRY_MS))
    }

    /// The capture of `pid` failed to start at `now_ms`.
    pub fn failed(&mut self, pid: u32, now_ms: u64) {
        self.failed.insert(pid, now_ms);
    }

    /// Forgets the processes no longer wanted (their id may be reused).
    pub fn keep_only(&mut self, wanted: &[u32]) {
        self.failed.retain(|pid, _| wanted.contains(pid));
    }
}

#[cfg(test)]
mod tests {
    use lc_mic_ring::{header_layout, process_block, OwnedRing, Reader};
    use lc_recorder::{Lane, MIC_LABEL};
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn a_block_starts_its_duration_before_it_was_read() {
        // 10 ms at 48 kHz: 100 000 ticks.
        assert_eq!(block_start(50_000_000, 480, 48_000), 49_900_000);
        // 1 s at 44.1 kHz.
        assert_eq!(block_start(50_000_000, 44_100, 44_100), 40_000_000);
        // 1 sample at 44.1 kHz: 226.75 ticks, rounded down.
        assert_eq!(block_start(1_000, 1, 44_100), 774);
        assert_eq!(block_start(50_000_000, 0, 48_000), 50_000_000);
    }

    #[test]
    fn a_block_stamp_never_goes_below_zero_nor_divides_by_zero() {
        assert_eq!(block_start(1_000, 48_000, 48_000), 0);
        assert_eq!(block_start(1_000, 480, 0), 1_000);
        assert_eq!(block_start(u64::MAX, usize::MAX, 1), 0);
    }

    #[test]
    fn a_replay_ends_a_hundred_milliseconds_before_it_is_saved() {
        assert_eq!(replay_end(48_000), 43_200);
        assert_eq!(replay_end(4_800), 0);
        assert_eq!(replay_end(10), 0);
    }

    #[test]
    fn the_captures_follow_the_processes_wanted() {
        let running = BTreeSet::from([1, 2, 3]);
        assert_eq!(
            capture_changes(&running, &[4, 3, 2, 4]),
            Changes {
                start: vec![4],
                stop: vec![1],
            }
        );
        assert_eq!(capture_changes(&running, &[3, 1, 2]), Changes::default());
        assert_eq!(
            capture_changes(&running, &[]),
            Changes {
                start: vec![],
                stop: vec![1, 2, 3],
            }
        );
        assert_eq!(
            capture_changes(&BTreeSet::new(), &[9, 7, 8]),
            Changes {
                start: vec![7, 8, 9],
                stop: vec![],
            }
        );
    }

    #[test]
    fn an_application_is_keyed_by_its_path_case_ignored() {
        assert_eq!(
            app_key(
                Some(r"C:\Users\Me\AppData\Local\Discord\Discord.exe"),
                "Discord.exe"
            ),
            r"c:\users\me\appdata\local\discord\discord.exe"
        );
        assert_eq!(app_key(None, "Game.EXE"), "game.exe");
        assert_eq!(app_key(Some(""), "Game.exe"), "game.exe");
    }

    #[test]
    fn an_application_is_shown_by_its_executable_name() {
        assert_eq!(app_label("Discord.exe"), "Discord");
        assert_eq!(app_label("chrome.EXE"), "chrome");
        assert_eq!(app_label("obs64.exe"), "obs64");
        assert_eq!(app_label("tool.v2.exe"), "tool.v2");
        assert_eq!(app_label("player"), "player");
        assert_eq!(app_label(".exe"), "Application");
        assert_eq!(app_label(""), "Application");
        assert_eq!(app_label("  "), "Application");
    }

    #[test]
    fn a_failed_capture_waits_before_it_is_tried_again() {
        let mut retry = Retry::default();
        assert!(retry.allows(7, 1_000));
        retry.failed(7, 1_000);
        assert!(!retry.allows(7, 1_000));
        assert!(!retry.allows(7, 1_000 + RETRY_MS - 1));
        assert!(retry.allows(7, 1_000 + RETRY_MS));
        // Another process is not held back.
        assert!(retry.allows(8, 1_000));
        // A clock going back never blocks forever.
        assert!(!retry.allows(7, 0));
    }

    #[test]
    fn a_process_no_longer_wanted_is_forgotten() {
        let mut retry = Retry::default();
        retry.failed(7, 1_000);
        retry.failed(8, 1_000);
        retry.keep_only(&[8]);
        assert!(retry.allows(7, 1_001));
        assert!(!retry.allows(8, 1_001));
    }

    proptest! {
        /// Applying the changes to the running set gives the wanted set.
        #[test]
        fn the_changes_lead_to_the_wanted_set(
            running in prop::collection::btree_set(0u32..20, 0..12),
            wanted in prop::collection::vec(0u32..20, 0..12),
        ) {
            let changes = capture_changes(&running, &wanted);
            let mut after = running;
            for pid in &changes.stop {
                prop_assert!(after.remove(pid));
            }
            for pid in &changes.start {
                prop_assert!(after.insert(*pid));
            }
            prop_assert_eq!(after, wanted.iter().copied().collect::<BTreeSet<_>>());
            prop_assert!(changes.start.windows(2).all(|w| w[0] < w[1]));
            prop_assert!(changes.stop.windows(2).all(|w| w[0] < w[1]));
        }

        /// A block always ends at the moment it was read, to the tick.
        #[test]
        fn a_block_ends_when_it_was_read(
            now in 10_000_000_000u64..20_000_000_000,
            samples in 0usize..96_000,
            rate in prop::sample::select(vec![8_000u32, 16_000, 44_100, 48_000, 96_000]),
        ) {
            let start = block_start(now, samples, rate);
            let span = now - start;
            let exact = samples as u128 * u128::from(TICKS_PER_SECOND);
            prop_assert!(u128::from(span) * u128::from(rate) <= exact);
            prop_assert!(u128::from(span + 1) * u128::from(rate) > exact);
        }
    }

    /// The APO's side of a section in memory. What it writes to the tap is
    /// what an application's microphone gave it: here a constant level,
    /// never real sound.
    struct Apo {
        section: OwnedRing,
        reader: Reader,
    }

    impl Apo {
        fn new(tap_samples: usize, rate: u32) -> Apo {
            let section = OwnedRing::with_sizes(16, tap_samples);
            section.view().reset();
            let reader = Reader::claim(&section.view(), 1_000, rate, 1).unwrap();
            Apo { section, reader }
        }

        /// The microphone gives `frames` samples at `level`.
        fn hears(&mut self, level: f32, frames: usize) {
            let mut block = vec![level; frames];
            process_block(&self.section.view(), &mut self.reader, 1_000, &mut block);
        }

        /// The device moves to another rate: a new stream of the APO.
        fn switch_to(&mut self, rate: u32) {
            self.reader.release(&self.section.view());
            self.reader = Reader::claim(&self.section.view(), 1_000, rate, 1).unwrap();
        }

        /// Something else rewrites the tap's rate.
        fn scramble_rate(&self, rate: u32) {
            let view = self.section.view();
            let index = header_layout()
                .iter()
                .position(|(name, _)| *name == "tap_rate")
                .unwrap();
            view.fields()[index].store(u64::from(rate));
        }
    }

    /// The recorder reads the tap at `ticks` (the clock starts at 0).
    fn read_at(tap: &mut MicTap, apo: &Apo, ticks: u64, recorder: &mut Recorder) {
        tap.read(&apo.section.view(), || ticks, Clock::new(0), recorder);
    }

    /// Lane A1 of the replay ending at `end`, from position 0.
    fn lane_a1(recorder: &Recorder, end: u64) -> Vec<i16> {
        let tracks = recorder.snapshot(end);
        let track = tracks.iter().find(|track| track.lane == Lane::MIC).unwrap();
        assert_eq!((track.channels, track.label.as_str()), (1, MIC_LABEL));
        assert_eq!(track.samples.len() as u64, end);
        track.samples.clone()
    }

    fn count(samples: &[i16], level: i16) -> usize {
        samples.iter().filter(|sample| **sample == level).count()
    }

    #[test]
    fn the_microphone_reaches_lane_a1_from_the_first_read_on() {
        let mut apo = Apo::new(4_800, 48_000);
        let mut recorder = Recorder::new(5);
        let mut tap = MicTap::default();
        // Said before the recorder read the tap for the first time.
        apo.hears(0.25, 480);
        read_at(&mut tap, &apo, TICKS_PER_SECOND / 2, &mut recorder);
        assert!(recorder.lanes().is_empty());
        // 10 ms said, read one second in: they end at the read.
        apo.hears(0.5, 480);
        read_at(&mut tap, &apo, TICKS_PER_SECOND, &mut recorder);
        let a1 = lane_a1(&recorder, 48_000);
        assert_eq!(count(&a1[47_520..], 16_384), 480);
        assert!(a1[..47_520].iter().all(|sample| *sample == 0));
    }

    #[test]
    fn a_section_opened_again_starts_at_its_newest_sample() {
        let mut apo = Apo::new(4_800, 16_000);
        let mut recorder = Recorder::new(5);
        let mut tap = MicTap::default();
        read_at(&mut tap, &apo, 0, &mut recorder);
        apo.hears(0.5, 160);
        read_at(&mut tap, &apo, TICKS_PER_SECOND, &mut recorder);
        // Said while the section was lost, then found again.
        apo.hears(0.25, 160);
        tap.restart();
        read_at(&mut tap, &apo, 2 * TICKS_PER_SECOND, &mut recorder);
        apo.hears(0.75, 160);
        read_at(&mut tap, &apo, 3 * TICKS_PER_SECOND, &mut recorder);
        let a1 = lane_a1(&recorder, 144_000);
        assert_eq!(count(&a1, 8_192), 0, "nothing said while it was lost");
        // A new stream: nothing of the block before blends into it.
        assert_eq!(count(&a1[48_000..], 16_384), 0);
        assert_eq!(count(&a1[143_520..], 24_575), 477);
    }

    #[test]
    fn a_microphone_at_another_rate_is_resampled_and_a_new_rate_starts_over() {
        let mut apo = Apo::new(4_800, 16_000);
        let mut recorder = Recorder::new(5);
        let mut tap = MicTap::default();
        read_at(&mut tap, &apo, 0, &mut recorder);
        // 10 ms at 16 kHz: 160 samples, close to 480 at 48 kHz (the
        // resampler keeps the last one for the next block).
        apo.hears(0.5, 160);
        read_at(&mut tap, &apo, TICKS_PER_SECOND, &mut recorder);
        let resampled = count(&lane_a1(&recorder, 48_000), 16_384);
        assert!((475..=480).contains(&resampled), "{resampled}");
        // The device moves to 48 kHz: its samples go as they are.
        apo.switch_to(48_000);
        apo.hears(0.25, 480);
        read_at(&mut tap, &apo, TICKS_PER_SECOND * 51 / 50, &mut recorder);
        // Read past their end: none was stretched by the old rate.
        let a1 = lane_a1(&recorder, 50_400);
        assert_eq!(count(&a1[48_480..], 8_192), 480);
    }

    #[test]
    fn samples_lost_in_the_tap_start_a_new_stream_on_its_stamp() {
        let mut apo = Apo::new(480, 48_000);
        let mut recorder = Recorder::new(5);
        let mut tap = MicTap::default();
        read_at(&mut tap, &apo, 0, &mut recorder);
        apo.hears(0.5, 480);
        read_at(&mut tap, &apo, TICKS_PER_SECOND, &mut recorder);
        // 20 ms said before the next read; the tap kept the last 10 ms,
        // which end at that read, 20 ms after the first.
        apo.hears(0.25, 960);
        read_at(&mut tap, &apo, TICKS_PER_SECOND * 51 / 50, &mut recorder);
        let a1 = lane_a1(&recorder, 48_960);
        assert_eq!(count(&a1[47_520..48_000], 16_384), 480);
        assert!(
            a1[48_000..48_480].iter().all(|sample| *sample == 0),
            "the 10 ms lost stay silent"
        );
        assert_eq!(count(&a1[48_480..], 8_192), 480);
    }

    /// Ticks of timeline position `frame` (the clock starts at 0).
    fn ticks_of(frame: u64) -> u64 {
        Clock::new(0).ticks(frame)
    }

    /// `frames` stereo frames at `level`, never real sound.
    fn level(level: f32, frames: usize) -> Vec<f32> {
        vec![level; frames * 2]
    }

    /// Lane A3's left channel in the replay ending at `end`, from 0.
    fn lane_a3(recorder: &Recorder, end: u64) -> Vec<i16> {
        let tracks = recorder.snapshot(end);
        let track = tracks
            .iter()
            .find(|track| track.lane == Lane::from_index(2).unwrap())
            .unwrap();
        assert_eq!((track.channels, track.label.as_str()), (2, "game"));
        track.samples.iter().step_by(2).copied().collect()
    }

    fn game() -> AppStream {
        AppStream::new(42, r"c:\game\game.exe".to_owned(), "game".to_owned())
    }

    #[test]
    fn a_packet_goes_to_the_lane_of_its_application_at_its_stamp() {
        let mut recorder = Recorder::new(5);
        let mut stream = game();
        stream.push(
            Some(ticks_of(48_000)),
            false,
            &level(0.5, 480),
            Clock::new(0),
            1,
            &mut recorder,
        );
        let a3 = lane_a3(&recorder, 49_000);
        assert_eq!(count(&a3[48_000..48_480], 16_384), 480);
        assert_eq!(count(&a3, 0), 49_000 - 480);
        assert_eq!(recorder.lanes()[0].label, "game");
    }

    #[test]
    fn a_mistimed_packet_follows_the_one_before() {
        let mut recorder = Recorder::new(5);
        let mut stream = game();
        let clock = Clock::new(0);
        stream.push(
            Some(ticks_of(48_000)),
            false,
            &level(0.5, 480),
            clock,
            1,
            &mut recorder,
        );
        stream.push(None, false, &level(0.25, 480), clock, 2, &mut recorder);
        stream.push(None, false, &level(0.75, 480), clock, 3, &mut recorder);
        let a3 = lane_a3(&recorder, 50_000);
        assert_eq!(count(&a3[48_000..48_480], 16_384), 480);
        assert_eq!(count(&a3[48_480..48_960], 8_192), 480);
        assert_eq!(count(&a3[48_960..49_440], 24_575), 480);
        assert!(a3[49_440..].iter().all(|sample| *sample == 0));
    }

    #[test]
    fn a_mistimed_first_packet_has_nowhere_to_go() {
        let mut recorder = Recorder::new(5);
        let mut stream = game();
        let clock = Clock::new(0);
        stream.push(None, false, &level(0.5, 480), clock, 1, &mut recorder);
        assert!(recorder.lanes().is_empty());
        // The next stamped packet goes to its stamp.
        stream.push(
            Some(ticks_of(48_000)),
            false,
            &level(0.25, 480),
            clock,
            2,
            &mut recorder,
        );
        let a3 = lane_a3(&recorder, 49_000);
        assert_eq!(count(&a3[48_000..48_480], 8_192), 480);
        assert_eq!(count(&a3, 16_384), 0);
    }

    #[test]
    fn after_lost_frames_the_stream_starts_over_on_its_stamp() {
        let mut recorder = Recorder::new(5);
        let mut stream = game();
        let clock = Clock::new(0);
        stream.push(
            Some(ticks_of(48_000)),
            false,
            &level(0.5, 480),
            clock,
            1,
            &mut recorder,
        );
        // 4 000 frames lost: too few for the placer to re-anchor at once,
        // enough to blur the stream for a while if it smoothed them.
        stream.push(
            Some(ticks_of(52_480)),
            true,
            &level(0.25, 480),
            clock,
            2,
            &mut recorder,
        );
        let a3 = lane_a3(&recorder, 54_000);
        assert_eq!(count(&a3[48_000..48_480], 16_384), 480);
        assert!(a3[48_480..52_480].iter().all(|sample| *sample == 0));
        assert_eq!(count(&a3[52_480..52_960], 8_192), 480);
    }

    #[test]
    fn a_mistimed_packet_after_lost_frames_has_nowhere_to_go() {
        let mut recorder = Recorder::new(5);
        let mut stream = game();
        let clock = Clock::new(0);
        stream.push(
            Some(ticks_of(48_000)),
            false,
            &level(0.5, 480),
            clock,
            1,
            &mut recorder,
        );
        stream.push(None, true, &level(0.25, 480), clock, 2, &mut recorder);
        stream.push(None, false, &level(0.75, 480), clock, 3, &mut recorder);
        let a3 = lane_a3(&recorder, 50_000);
        assert_eq!(count(&a3, 8_192) + count(&a3, 24_575), 0);
        assert_eq!(count(&a3[48_000..48_480], 16_384), 480);
    }

    #[test]
    fn a_tap_rate_out_of_the_section_bounds_is_skipped() {
        for rate in [MIN_RATE - 1, MAX_RATE + 1] {
            let mut apo = Apo::new(4_800, 48_000);
            let mut recorder = Recorder::new(5);
            let mut tap = MicTap::default();
            read_at(&mut tap, &apo, 0, &mut recorder);
            apo.hears(0.5, 480);
            apo.scramble_rate(rate);
            read_at(&mut tap, &apo, TICKS_PER_SECOND, &mut recorder);
            assert!(recorder.lanes().is_empty(), "{rate} Hz");
            // Skipped, not kept for later.
            apo.scramble_rate(48_000);
            read_at(&mut tap, &apo, 2 * TICKS_PER_SECOND, &mut recorder);
            assert!(recorder.lanes().is_empty(), "{rate} Hz");
        }
    }
}
