//! The pure parts of the capture threads: where lane A1 comes from (the
//! Windows default microphone, read from the APO's tap when the tap carries
//! it) and how that microphone is held, the microphone read from
//! the tap and the stamp of its blocks, the packets of a microphone (A1),
//! the soundboard's mix read from its engine's tap (A2), the packets of an
//! application (A3–A8), the captures to start and stop, the lane key and
//! label of an application, the delay before a capture that failed is
//! tried again, and where a replay ends.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use lc_audio::tap::MixTap;
use lc_mic_ring::{View, MAX_RATE, MIN_RATE};
use lc_recorder::{
    qpc_to_ticks, Clock, Recorder, Resampler, StreamId, SAMPLE_RATE, TOLERANCE_FRAMES,
};

/// Ticks of the performance counter per second, as WASAPI stamps packets.
pub const TICKS_PER_SECOND: u64 = 10_000_000;
/// A capture that failed to start is not tried again before this long.
pub const RETRY_MS: u64 = 30_000;
/// A replay ends this many frames (100 ms) before the moment it is saved:
/// the newest packets of every source have arrived by then.
pub const END_MARGIN_FRAMES: u64 = 4_800;
/// Channels of an application's packets and of the soundboard's mix
/// (stereo, as the loopback and the engine's tap give).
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
    /// Samples fetched and not placed yet, their rate, and whether samples
    /// were lost before them.
    read: Vec<f32>,
    rate: u32,
    lost: bool,
    resampled: Vec<f32>,
}

impl Default for MicTap {
    fn default() -> MicTap {
        MicTap {
            from: u64::MAX,
            resampler: None,
            read: Vec::new(),
            rate: 0,
            lost: false,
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
        self.read.clear();
    }

    /// Takes what the tap received since the last fetch and says how many
    /// samples that is. A rate out of the section's bounds (a section
    /// written by something else) gives none.
    pub fn fetch(&mut self, view: &View<'_>) -> usize {
        self.read.clear();
        let tap = lc_mic_ring::read_tap(view, self.from, &mut self.read);
        self.from = tap.next;
        if !(MIN_RATE..=MAX_RATE).contains(&tap.rate) {
            self.read.clear();
        }
        self.rate = tap.rate;
        self.lost = tap.lost != 0;
        self.read.len()
    }

    /// Moves the samples fetched last to `recorder`; `now` is the
    /// performance counter (100 ns units) right after the fetch. Samples
    /// were lost, or the rate changed: the microphone starts a new stream,
    /// placed on its own stamp.
    pub fn place(&mut self, now: u64, clock: Clock, recorder: &mut Recorder) {
        if self.read.is_empty() {
            return;
        }
        let rate = self.rate;
        let continuous = !self.lost
            && self
                .resampler
                .as_ref()
                .is_some_and(|current| current.input_rate() == rate);
        if !continuous {
            self.resampler = None;
            recorder.end_stream(StreamId::Mic);
        }
        let resampler = self
            .resampler
            .get_or_insert_with(|| Resampler::new(rate, SAMPLE_RATE));
        self.resampled.clear();
        resampler.process(&self.read, &mut self.resampled);
        let stamp = clock.frame(block_start(now, self.read.len(), rate));
        recorder.push_mic(stamp, &self.resampled);
        self.read.clear();
    }
}

/// A section the component's copy is read from: the APO's, or one in
/// memory in the tests.
pub trait CopySection {
    fn view(&self) -> View<'_>;
}

/// A1: the copy of the soundboard's microphone its component writes (the
/// APO's tap), in a section opened when needed.
pub struct CopyReader<S> {
    section: Option<S>,
    tap: MicTap,
    /// The section is not looked for again before then (ms).
    next_open: Option<u64>,
}

impl<S> Default for CopyReader<S> {
    fn default() -> Self {
        CopyReader {
            section: None,
            tap: MicTap::default(),
            next_open: None,
        }
    }
}

impl<S: CopySection> CopyReader<S> {
    /// The section at `now_ms`, opened with `open` when missing (`None`:
    /// not there), looked for again every [`COPY_RETRY_MS`]. A section
    /// found is read from its newest sample.
    fn section(&mut self, now_ms: u64, open: impl FnOnce() -> Option<S>) -> Option<&S> {
        if self.section.is_none() {
            if self.next_open.is_some_and(|at| now_ms < at) {
                return None;
            }
            match open() {
                Some(opened) => {
                    self.section = Some(opened);
                    self.tap.restart();
                    self.next_open = None;
                }
                None => {
                    self.next_open = Some(now_ms.saturating_add(COPY_RETRY_MS));
                    return None;
                }
            }
        }
        self.section.as_ref()
    }

    /// The microphone the copy carries ([`lc_mic_ring::tap_endpoint`]); 0
    /// while its section is missing.
    pub fn copied(&mut self, now_ms: u64, open: impl FnOnce() -> Option<S>) -> u64 {
        self.section(now_ms, open)
            .map_or(0, |section| lc_mic_ring::tap_endpoint(&section.view()))
    }

    /// Takes what the copy gave since the last call ([`MicTap::fetch`]):
    /// none while its section is missing.
    pub fn fetch(&mut self, now_ms: u64, open: impl FnOnce() -> Option<S>) -> usize {
        if self.section(now_ms, open).is_none() {
            return 0;
        }
        self.section
            .as_ref()
            .map_or(0, |section| self.tap.fetch(&section.view()))
    }

    /// Moves what [`Self::fetch`] took to `recorder` ([`MicTap::place`]).
    pub fn place(&mut self, now: u64, clock: Clock, recorder: &mut Recorder) {
        self.tap.place(now, clock, recorder);
    }

    /// Lane A1 leaves the copy: back on it, the copy is read from its
    /// newest sample, as a new stream.
    pub fn pause(&mut self) {
        self.tap.restart();
    }
}

/// Where lane A1 comes from: the Windows default microphone (an endpoint
/// ID), held open while the recorder runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicSource {
    /// The soundboard's microphone, the one its component's copy carries:
    /// held open so the component keeps running, and read from that copy,
    /// the voice before the soundboard's sounds.
    Tap(String),
    /// Another microphone, recorded as Windows gives it.
    Device(String),
}

impl MicSource {
    /// The microphone's endpoint ID.
    fn id(&self) -> &str {
        match self {
            MicSource::Tap(id) | MicSource::Device(id) => id,
        }
    }
}

/// The source of lane A1 for the default microphone `default` (`None`:
/// Windows has none), the component's copy carrying the microphone
/// `copied` names ([`lc_mic_ring::tap_endpoint`]: the one the soundboard
/// follows, its default when it is equipped; 0: none named, or no section).
/// The soundboard's microphone is read from the copy: as Windows gives it,
/// it would carry the soundboard's sounds, already on lane A2. A copy of
/// another microphone, or of one not named, is never read (an endpoint key
/// is never 0): A1 would hold another voice.
pub fn mic_source(default: Option<&str>, copied: u64) -> Option<MicSource> {
    let id = default?.to_owned();
    Some(if lc_mic_ring::endpoint_key(&id) == copied {
        MicSource::Tap(id)
    } else {
        MicSource::Device(id)
    })
}

/// A microphone refused, or one whose capture stopped (unplugged, the audio
/// service restarted), is opened again after this long: a single device,
/// so it is tried far more often than an application.
pub const MIC_RETRY_MS: u64 = 2_000;
/// The default microphone is read again this often; the microphone the
/// component's copy carries, at each look ([`MicHolder::check`]).
pub const MIC_CHECK_MS: u64 = 1_000;
/// The section of the component's copy is looked for again this often
/// while it is missing ([`CopyReader`]).
pub const COPY_RETRY_MS: u64 = 2_000;
/// The component's copy stood still this long while its microphone is
/// held open: the component does not run (switched off, the microphone's
/// enhancements off, a section it cannot share), so it adds no sound of the
/// soundboard either, and lane A1 takes the held microphone's packets.
pub const TAP_STALE_MS: u64 = 2_000;

// A running component takes the copy over from a stream that stopped
// within `READER_TIMEOUT_MS`: until then the copy stands still while the
// held microphone's packets may already carry the soundboard.
const _: () = assert!(TAP_STALE_MS > lc_mic_ring::READER_TIMEOUT_MS);

/// A capture the A1 holder keeps open.
pub trait HeldCapture {
    /// It still runs (it ends when its microphone is unplugged or its
    /// stream fails).
    fn is_running(&self) -> bool;
}

/// A held capture, and whether its packets go to lane A1 (read by its
/// thread, with the recorder locked).
struct Held<C> {
    capture: C,
    record: Arc<AtomicBool>,
}

/// A1: keeps the [`MicSource`] open and picks what feeds lane A1. Another
/// microphone feeds it with its packets. The soundboard's feeds it with the
/// copy its component writes while that copy moves, else with its packets.
/// `restart` (lane A1 starts over) runs whenever the feed changes, once
/// nothing of the old feed can follow.
pub struct MicHolder<C> {
    source: Option<MicSource>,
    held: Option<Held<C>>,
    /// The held microphone's packets feed lane A1.
    packets: bool,
    /// When the copy last moved, or the soundboard's microphone was taken.
    copy_moved: u64,
    retry: Retry<String>,
    /// When the default microphone was last read ([`Self::check`]), and
    /// which one it was.
    checked: Option<u64>,
    default: Option<String>,
}

impl<C> Default for MicHolder<C> {
    fn default() -> Self {
        MicHolder {
            source: None,
            held: None,
            packets: false,
            copy_moved: 0,
            retry: Retry::after(MIC_RETRY_MS),
            checked: None,
            default: None,
        }
    }
}

impl<C: HeldCapture> MicHolder<C> {
    /// Holds `wanted` at `now_ms`: another microphone closes the one held
    /// first. `open` starts a capture whose packets go to lane A1 while the
    /// flag it is given is set. An error says why `open` failed this time.
    pub fn follow(
        &mut self,
        wanted: Option<MicSource>,
        now_ms: u64,
        open: impl FnOnce(&str, Arc<AtomicBool>) -> Result<C, String>,
        restart: &mut impl FnMut(),
    ) -> Result<(), String> {
        if wanted != self.source {
            let packets = matches!(wanted, Some(MicSource::Device(_)));
            let same_mic = matches!(
                (&wanted, &self.source),
                (Some(new), Some(old)) if new.id() == old.id()
            );
            self.copy_moved = now_ms;
            self.source = wanted;
            if same_mic {
                // The same microphone read another way: its capture goes
                // on, only its packets stop or start feeding lane A1.
                self.set_packets(packets, restart);
            } else {
                self.held = None;
                restart();
                self.packets = packets;
            }
        }
        let Some(id) = self.source.as_ref().map(|source| source.id().to_owned()) else {
            return Ok(());
        };
        if self
            .held
            .as_ref()
            .is_some_and(|held| !held.capture.is_running())
        {
            self.held = None;
            if self.packets {
                restart();
            }
            self.retry.failed(id.clone(), now_ms);
        }
        if self.held.is_some() || !self.retry.allows(&id, now_ms) {
            return Ok(());
        }
        let record = Arc::new(AtomicBool::new(self.packets));
        match open(&id, Arc::clone(&record)) {
            Ok(capture) => {
                self.held = Some(Held { capture, record });
                Ok(())
            }
            Err(error) => {
                self.retry.failed(id, now_ms);
                Err(error)
            }
        }
    }

    /// Looks at the source at `now_ms`: the default microphone, read with
    /// `default` every [`MIC_CHECK_MS`], and the microphone the component's
    /// copy carries now, `copied`, at each look. Holds the source they make
    /// ([`mic_source`], [`Self::follow`]) when the default was read or that
    /// source changed: a copy that turns to another microphone leaves lane
    /// A1 at once.
    pub fn check(
        &mut self,
        now_ms: u64,
        default: impl FnOnce() -> Option<String>,
        copied: u64,
        open: impl FnOnce(&str, Arc<AtomicBool>) -> Result<C, String>,
        restart: &mut impl FnMut(),
    ) -> Result<(), String> {
        let due = self
            .checked
            .is_none_or(|at| now_ms.saturating_sub(at) >= MIC_CHECK_MS);
        if due {
            self.checked = Some(now_ms);
            self.default = default();
        }
        let wanted = mic_source(self.default.as_deref(), copied);
        if due || wanted != self.source {
            self.follow(wanted, now_ms, open, restart)
        } else {
            Ok(())
        }
    }

    /// How long after `now_ms` the default is read again (ms).
    pub fn until_check(&self, now_ms: u64) -> u64 {
        self.checked.map_or(0, |at| {
            MIC_CHECK_MS.saturating_sub(now_ms.saturating_sub(at))
        })
    }

    /// Lane A1 reads the component's copy (the soundboard's microphone).
    pub fn reads_copy(&self) -> bool {
        matches!(self.source, Some(MicSource::Tap(_)))
    }

    /// The copy gave `samples` samples at `now_ms`: whether they feed lane
    /// A1. The copy has been still for [`TAP_STALE_MS`]: the held
    /// microphone's packets feed it until the copy moves again.
    pub fn copy(&mut self, samples: usize, now_ms: u64, restart: &mut impl FnMut()) -> bool {
        if !self.reads_copy() {
            return false;
        }
        if samples > 0 {
            self.copy_moved = now_ms;
            if self.packets {
                self.set_packets(false, restart);
            }
            return true;
        }
        if !self.packets && now_ms.saturating_sub(self.copy_moved) >= TAP_STALE_MS {
            self.set_packets(true, restart);
        }
        false
    }

    /// The held microphone's packets feed lane A1 or not: the flag changes
    /// before `restart` locks the recorder, so no packet of the old feed
    /// follows it.
    fn set_packets(&mut self, packets: bool, restart: &mut impl FnMut()) {
        self.packets = packets;
        if let Some(held) = &self.held {
            held.record.store(packets, Ordering::Relaxed);
        }
        restart();
    }
}

/// Where the packets of one WASAPI capture go on the timeline: on the
/// position of their counter time, or right after the previous packet when
/// WASAPI flags that time as wrong. After a discontinuity (frames lost
/// before the packet), the stream starts over on the packet's own time.
#[derive(Debug, Default)]
struct PacketTimes {
    /// Timeline position right after the previous packet's stamp.
    next: Option<u64>,
}

impl PacketTimes {
    /// The position of a packet of `frames` frames stamped `ticks` (100 ns
    /// units; `None` when flagged wrong), or `None` to drop it: its time is
    /// wrong and no packet came before. After a `discontinuity`, `restart`
    /// runs first: the stream starts over.
    fn place(
        &mut self,
        ticks: Option<u64>,
        discontinuity: bool,
        frames: u64,
        clock: Clock,
        restart: impl FnOnce(),
    ) -> Option<u64> {
        if discontinuity {
            self.next = None;
            restart();
        }
        let stamp = ticks.map(|ticks| clock.frame(ticks)).or(self.next)?;
        self.next = Some(stamp.saturating_add(frames));
        Some(stamp)
    }
}

/// A1, from a microphone other than the soundboard's: moves the packets of
/// its capture (mono, 48 kHz) onto lane A1.
#[derive(Debug, Default)]
pub struct MicStream {
    times: PacketTimes,
}

impl MicStream {
    /// Places one packet of mono `samples` at 48 kHz, as
    /// [`AppStream::push`] places an application's.
    pub fn push(
        &mut self,
        ticks: Option<u64>,
        discontinuity: bool,
        samples: &[f32],
        clock: Clock,
        recorder: &mut Recorder,
    ) {
        let frames = samples.len() as u64;
        let restart = || recorder.end_stream(StreamId::Mic);
        if let Some(stamp) = self
            .times
            .place(ticks, discontinuity, frames, clock, restart)
        {
            recorder.push_mic(stamp, samples);
        }
    }

    /// [`MicStream::push`] when the packets feed lane A1 (`record`), else
    /// leaves the packet out: the next one placed no longer follows the
    /// last one placed.
    pub fn offer(
        &mut self,
        record: bool,
        ticks: Option<u64>,
        discontinuity: bool,
        samples: &[f32],
        clock: Clock,
        recorder: &mut Recorder,
    ) {
        if record {
            self.push(ticks, discontinuity, samples, clock, recorder);
        } else {
            self.times = PacketTimes::default();
        }
    }
}

/// A2: moves the soundboard's mix onto lane A2. The engine's tap gives
/// blocks stamped with the counter time of their first frame, and nothing
/// while the soundboard is idle. A block further ahead than the placer's
/// tolerance follows a silence (or blocks the tap lost, at least one block
/// long): it starts the stream over on its own stamp instead of being
/// pulled back against the sound before it.
#[derive(Debug, Default)]
pub struct MixReader {
    /// Timeline position right after the previous block's stamp.
    next: Option<u64>,
}

impl MixReader {
    /// A new tap: what it gives does not follow what came before.
    pub fn restart(&mut self, recorder: &mut Recorder) {
        self.next = None;
        recorder.end_stream(StreamId::Soundboard);
    }

    /// Moves every block `tap` holds to `recorder`.
    pub fn read(&mut self, tap: &mut MixTap, clock: Clock, recorder: &mut Recorder) {
        let frequency = tap.qpc_frequency();
        while let Some(block) = tap.read() {
            let stamp = clock.frame(qpc_to_ticks(block.qpc, frequency));
            if self
                .next
                .is_some_and(|next| stamp > next.saturating_add(TOLERANCE_FRAMES))
            {
                recorder.end_stream(StreamId::Soundboard);
            }
            let frames = (block.samples.len() / APP_CHANNELS) as u64;
            self.next = Some(stamp.saturating_add(frames));
            recorder.push_soundboard(stamp, &block.samples);
        }
    }
}

/// A3–A8: moves the packets of one application's loopback onto its lane.
#[derive(Debug)]
pub struct AppStream {
    pid: u32,
    key: String,
    label: String,
    times: PacketTimes,
}

impl AppStream {
    /// The stream of process `pid`, whose lane key and label are `key` and
    /// `label` ([`app_key`], [`app_label`]).
    pub fn new(pid: u32, key: String, label: String) -> AppStream {
        AppStream {
            pid,
            key,
            label,
            times: PacketTimes::default(),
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
        let frames = (samples.len() / APP_CHANNELS) as u64;
        let pid = self.pid;
        let restart = || recorder.end_stream(StreamId::Process(pid));
        let Some(stamp) = self
            .times
            .place(ticks, discontinuity, frames, clock, restart)
        else {
            return;
        };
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

/// When each capture that failed to start may be tried again: the capture
/// of a process (by its id), or of a microphone (by its endpoint ID).
#[derive(Debug, Clone)]
pub struct Retry<K = u32> {
    failed: BTreeMap<K, u64>,
    /// Milliseconds a failed capture waits.
    delay: u64,
}

/// A process waits [`RETRY_MS`].
impl<K> Default for Retry<K> {
    fn default() -> Self {
        Retry::after(RETRY_MS)
    }
}

impl<K> Retry<K> {
    /// A failed capture waits `delay_ms`.
    pub fn after(delay_ms: u64) -> Self {
        Retry {
            failed: BTreeMap::new(),
            delay: delay_ms,
        }
    }
}

impl<K: Ord> Retry<K> {
    /// The capture of `source` may be started at `now_ms`.
    pub fn allows(&self, source: &K, now_ms: u64) -> bool {
        self.failed
            .get(source)
            .is_none_or(|failed| now_ms >= failed.saturating_add(self.delay))
    }

    /// The capture of `source` failed to start at `now_ms`.
    pub fn failed(&mut self, source: K, now_ms: u64) {
        self.failed.insert(source, now_ms);
    }

    /// Forgets the sources no longer wanted (a process id may be reused).
    pub fn keep_only(&mut self, wanted: &[K]) {
        self.failed.retain(|source, _| wanted.contains(source));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use lc_audio::tap::{mix_tap, TapWriter};
    use lc_mic_ring::{
        endpoint_key, header_layout, process_block, set_tap_endpoint, tap_endpoint, OwnedRing,
        Reader, View,
    };
    use lc_recorder::{Lane, MIC_LABEL, SOUNDBOARD_LABEL};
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
        let mut retry = Retry::<u32>::default();
        assert!(retry.allows(&7, 1_000));
        retry.failed(7, 1_000);
        assert!(!retry.allows(&7, 1_000));
        assert!(!retry.allows(&7, 1_000 + RETRY_MS - 1));
        assert!(retry.allows(&7, 1_000 + RETRY_MS));
        // Another process is not held back.
        assert!(retry.allows(&8, 1_000));
        // A clock going back never blocks forever.
        assert!(!retry.allows(&7, 0));
    }

    #[test]
    fn a_process_no_longer_wanted_is_forgotten() {
        let mut retry = Retry::<u32>::default();
        retry.failed(7, 1_000);
        retry.failed(8, 1_000);
        retry.keep_only(&[8]);
        assert!(retry.allows(&7, 1_001));
        assert!(!retry.allows(&8, 1_001));
    }

    /// Microphones as Windows names them (made-up IDs): one with the
    /// soundboard's component, two others.
    const COMPONENT: &str = "{0.0.1.00000000}.{00000000-0000-4000-8000-0000000000c1}";
    const VOICE: &str = "{0.0.1.00000000}.{00000000-0000-4000-8000-0000000000a1}";
    const OTHER: &str = "{0.0.1.00000000}.{00000000-0000-4000-8000-0000000000a2}";

    #[test]
    fn the_default_microphone_is_recorded_unless_it_is_the_soundboards() {
        // The component's copy carries the soundboard's microphone.
        let copied = endpoint_key(COMPONENT);
        // Another microphone is recorded as Windows gives it.
        assert_eq!(
            mic_source(Some(VOICE), copied),
            Some(MicSource::Device(VOICE.to_owned()))
        );
        assert_eq!(
            mic_source(Some(VOICE), 0),
            Some(MicSource::Device(VOICE.to_owned()))
        );
        // The soundboard's: held open, and read from the tap, without the
        // soundboard's sounds, whatever the case of its ID.
        assert_eq!(
            mic_source(Some(COMPONENT), copied),
            Some(MicSource::Tap(COMPONENT.to_owned()))
        );
        let upper = COMPONENT.to_uppercase();
        assert_eq!(
            mic_source(Some(&upper), copied),
            Some(MicSource::Tap(upper.clone()))
        );
        // A copy that names no microphone may carry another one: never
        // read, the default is recorded as Windows gives it.
        assert_eq!(
            mic_source(Some(COMPONENT), 0),
            Some(MicSource::Device(COMPONENT.to_owned()))
        );
        // Windows has no microphone: nothing to hold.
        assert_eq!(mic_source(None, copied), None);
        assert_eq!(mic_source(None, 0), None);
    }

    /// The component is on two microphones, each with its APO reader in the
    /// one section: an application opened the other one first, the
    /// recorder holds the default open second, and the soundboard follows
    /// the default. Lane A1 holds the default's voice, none of the other's.
    #[test]
    fn lane_a1_takes_the_default_microphone_from_the_copy_with_another_one_open() {
        let section = OwnedRing::with_sizes(16, 9_600);
        let view = section.view();
        view.reset();
        let pid = std::process::id();
        let mut other =
            Reader::claim_for(&view, 1_000, pid, endpoint_key(OTHER), 48_000, 1).unwrap();
        let mut default =
            Reader::claim_for(&view, 1_000, pid, endpoint_key(VOICE), 48_000, 1).unwrap();
        set_tap_endpoint(&view, endpoint_key(VOICE));
        assert_eq!(
            mic_source(Some(VOICE), tap_endpoint(&view)),
            Some(MicSource::Tap(VOICE.to_owned()))
        );
        let mut recorder = Recorder::new(5);
        let mut tap = MicTap::default();
        tap.fetch(&view);
        tap.place(0, Clock::new(0), &mut recorder);
        for _ in 0..10 {
            process_block(&view, &mut other, 1_000, &mut [0.25; 480]);
            process_block(&view, &mut default, 1_000, &mut [0.5; 480]);
        }
        tap.fetch(&view);
        tap.place(TICKS_PER_SECOND, Clock::new(0), &mut recorder);
        let a1 = lane_a1(&recorder, 48_000);
        assert_eq!(count(&a1, 16_384), 4_800, "the default's 100 ms");
        assert_eq!(count(&a1, 8_192), 0, "none of the other microphone");
    }

    /// A capture held by the A1 holder in a test: it runs until told, and
    /// says when it was closed. No device is ever opened.
    struct FakeMic {
        running: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
    }

    impl HeldCapture for FakeMic {
        fn is_running(&self) -> bool {
            self.running.load(Ordering::Relaxed)
        }
    }

    impl Drop for FakeMic {
        fn drop(&mut self) {
            self.closed.store(true, Ordering::Relaxed);
        }
    }

    /// One capture the holder opened.
    struct Opened {
        id: String,
        /// Its packets go to lane A1.
        record: Arc<AtomicBool>,
        running: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
    }

    impl Opened {
        fn records(&self) -> bool {
            self.record.load(Ordering::Relaxed)
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Relaxed)
        }
    }

    /// The A1 holder with fake captures.
    #[derive(Default)]
    struct Bench {
        holder: MicHolder<FakeMic>,
        opened: RefCell<Vec<Opened>>,
        refuse: bool,
        /// For each restart of lane A1, the captures still open then.
        restarts: RefCell<Vec<usize>>,
        /// How many times Windows' default was read.
        default_reads: std::cell::Cell<usize>,
    }

    impl Bench {
        fn open_now(&self) -> usize {
            self.opened
                .borrow()
                .iter()
                .filter(|opened| !opened.is_closed())
                .count()
        }

        fn follow(&mut self, wanted: Option<&MicSource>, now: u64) -> Result<(), String> {
            let open = |id: &str, record: Arc<AtomicBool>| {
                if self.refuse {
                    return Err("refused".to_owned());
                }
                let running = Arc::new(AtomicBool::new(true));
                let closed = Arc::new(AtomicBool::new(false));
                self.opened.borrow_mut().push(Opened {
                    id: id.to_owned(),
                    record,
                    running: Arc::clone(&running),
                    closed: Arc::clone(&closed),
                });
                Ok(FakeMic { running, closed })
            };
            let restarts = &self.restarts;
            let opened = &self.opened;
            let mut restart = || {
                let open = opened.borrow().iter().filter(|o| !o.is_closed()).count();
                restarts.borrow_mut().push(open);
            };
            self.holder.follow(wanted.cloned(), now, open, &mut restart)
        }

        fn copy(&mut self, samples: usize, now: u64) -> bool {
            let restarts = &self.restarts;
            let opened = &self.opened;
            let mut restart = || {
                let open = opened.borrow().iter().filter(|o| !o.is_closed()).count();
                restarts.borrow_mut().push(open);
            };
            self.holder.copy(samples, now, &mut restart)
        }

        /// A look at `now`, Windows' default being `default` (counted in
        /// `default_reads` each time it is read) and the copy carrying the
        /// microphone `copied`.
        fn check(&mut self, now: u64, default: Option<&str>, copied: u64) -> Result<(), String> {
            let open = |id: &str, record: Arc<AtomicBool>| {
                let running = Arc::new(AtomicBool::new(true));
                let closed = Arc::new(AtomicBool::new(false));
                self.opened.borrow_mut().push(Opened {
                    id: id.to_owned(),
                    record,
                    running: Arc::clone(&running),
                    closed: Arc::clone(&closed),
                });
                Ok(FakeMic { running, closed })
            };
            let reads = &self.default_reads;
            let read = || {
                reads.set(reads.get() + 1);
                default.map(str::to_owned)
            };
            let restarts = &self.restarts;
            let mut restart = || restarts.borrow_mut().push(0);
            self.holder.check(now, read, copied, open, &mut restart)
        }

        fn last(&self) -> std::cell::Ref<'_, Opened> {
            std::cell::Ref::map(self.opened.borrow(), |opened| opened.last().unwrap())
        }

        fn restarts(&self) -> usize {
            self.restarts.borrow().len()
        }
    }

    fn device(id: &str) -> MicSource {
        MicSource::Device(id.to_owned())
    }

    fn component() -> MicSource {
        tap(COMPONENT)
    }

    fn tap(id: &str) -> MicSource {
        MicSource::Tap(id.to_owned())
    }

    #[test]
    fn the_default_microphone_is_held_open_its_packets_on_lane_a1() {
        let mut bench = Bench::default();
        bench.follow(Some(&device(VOICE)), 0).unwrap();
        assert_eq!(bench.opened.borrow().len(), 1);
        assert_eq!(bench.last().id, VOICE);
        assert!(bench.last().records());
        // Held, not opened again.
        bench.follow(Some(&device(VOICE)), 1_000).unwrap();
        bench.follow(Some(&device(VOICE)), 60_000).unwrap();
        assert_eq!(bench.opened.borrow().len(), 1);
        assert_eq!(bench.open_now(), 1);
        // Windows has no microphone: nothing held.
        let mut none = Bench::default();
        none.follow(None, 0).unwrap();
        assert!(none.opened.borrow().is_empty());
    }

    /// The default is read every second; the microphone the copy carries
    /// at each look, so a copy that turns to another microphone leaves
    /// lane A1 at once.
    #[test]
    fn the_default_is_read_every_second_and_the_copys_microphone_at_each_look() {
        let mut bench = Bench::default();
        let copied = endpoint_key(COMPONENT);
        bench.check(0, Some(COMPONENT), copied).unwrap();
        assert_eq!(bench.default_reads.get(), 1);
        assert!(bench.holder.reads_copy());
        assert_eq!(bench.last().id, COMPONENT);
        // Within the second: Windows' default is not read again.
        bench.check(20, Some(OTHER), copied).unwrap();
        assert_eq!(bench.default_reads.get(), 1);
        assert!(bench.holder.reads_copy());
        assert_eq!(bench.opened.borrow().len(), 1, "held, not opened again");
        assert_eq!(bench.holder.until_check(20), MIC_CHECK_MS - 20);
        // The copy turns to another microphone: A1 takes the default's
        // packets at once.
        bench.check(40, Some(OTHER), endpoint_key(VOICE)).unwrap();
        assert_eq!(bench.default_reads.get(), 1);
        assert!(!bench.holder.reads_copy(), "another microphone's copy");
        assert_eq!(bench.last().id, COMPONENT);
        assert!(bench.last().records());
        // A second after the first look: the default read again.
        bench
            .check(MIC_CHECK_MS, Some(OTHER), endpoint_key(VOICE))
            .unwrap();
        assert_eq!(bench.default_reads.get(), 2);
        assert_eq!(bench.last().id, OTHER);
        assert_eq!(bench.holder.until_check(MIC_CHECK_MS), MIC_CHECK_MS);
        assert_eq!(bench.holder.until_check(5 * MIC_CHECK_MS), 0);
    }

    impl CopySection for &OwnedRing {
        fn view(&self) -> View<'_> {
            OwnedRing::view(self)
        }
    }

    /// The copy is read once its section is found, from its newest sample
    /// on; a missing section is looked for again every two seconds, and a
    /// copy left then read again starts at its newest sample.
    #[test]
    fn the_copy_is_read_once_found_from_its_newest_sample() {
        let section = OwnedRing::with_sizes(16, 4_800);
        let view = section.view();
        view.reset();
        let pid = std::process::id();
        let mut voice =
            Reader::claim_for(&view, 1_000, pid, endpoint_key(VOICE), 48_000, 1).unwrap();
        let mut says = |level: f32| process_block(&view, &mut voice, 1_000, &mut [level; 480]);
        let mut copy = CopyReader::<&OwnedRing>::default();
        let looks = std::cell::Cell::new(0);
        let missing = || {
            looks.set(looks.get() + 1);
            None
        };
        assert_eq!(copy.copied(0, missing), 0, "no section");
        assert_eq!(copy.fetch(COPY_RETRY_MS - 1, missing), 0);
        assert_eq!(looks.get(), 1, "not looked for again before two seconds");
        set_tap_endpoint(&view, endpoint_key(VOICE));
        says(0.25);
        let found = COPY_RETRY_MS;
        assert_eq!(copy.copied(found, || Some(&section)), endpoint_key(VOICE));
        assert_eq!(copy.fetch(found, missing), 0, "said before it was found");
        says(0.5);
        assert_eq!(copy.fetch(found + 20, missing), 480);
        let mut recorder = Recorder::new(5);
        copy.place(TICKS_PER_SECOND, Clock::new(0), &mut recorder);
        assert_eq!(count(&lane_a1(&recorder, 48_000), 16_384), 480);
        // Lane A1 leaves the copy, then comes back.
        copy.pause();
        says(0.25);
        assert_eq!(copy.fetch(found + 40, missing), 0, "said while left");
        says(0.5);
        assert_eq!(copy.fetch(found + 60, missing), 480);
        assert_eq!(looks.get(), 1, "the section found is kept");
    }

    #[test]
    fn the_soundboards_microphone_is_held_for_its_copy_only() {
        let mut bench = Bench::default();
        bench.follow(Some(&component()), 0).unwrap();
        assert_eq!(bench.last().id, COMPONENT);
        assert!(!bench.last().records(), "its packets carry the soundboard");
    }

    /// The copy turns to the default microphone A1 already holds (the
    /// soundboard named it after the recorder opened it), or away from it:
    /// the same capture goes on, only its packets stop or start feeding
    /// lane A1, which starts over once.
    #[test]
    fn the_same_microphone_read_another_way_keeps_its_capture() {
        let mut bench = Bench::default();
        bench.follow(Some(&device(VOICE)), 0).unwrap();
        assert!(bench.last().records());
        let before = bench.restarts();
        bench.follow(Some(&tap(VOICE)), 1_000).unwrap();
        assert_eq!(bench.opened.borrow().len(), 1, "opened again");
        assert_eq!(bench.open_now(), 1);
        assert!(!bench.last().records(), "its packets carry the soundboard");
        assert!(bench.holder.reads_copy());
        assert_eq!(bench.restarts(), before + 1);
        // Its copy is waited for from the change on, not from the open.
        assert!(!bench.copy(0, 1_000 + TAP_STALE_MS - 1));
        assert!(!bench.last().records(), "the copy taken for still");
        // Back to its packets.
        bench.follow(Some(&device(VOICE)), 5_000).unwrap();
        assert_eq!(bench.opened.borrow().len(), 1);
        assert!(bench.last().records());
        assert_eq!(bench.restarts(), before + 2);
    }

    #[test]
    fn another_microphone_closes_the_one_held_before_lane_a1_starts_over() {
        let mut bench = Bench::default();
        bench.follow(Some(&device(VOICE)), 0).unwrap();
        let before = bench.restarts();
        bench.follow(Some(&device(OTHER)), 1_000).unwrap();
        assert!(bench.opened.borrow()[0].is_closed());
        assert_eq!(bench.restarts(), before + 1);
        // Lane A1 starts over once nothing of the old one can follow.
        assert_eq!(bench.restarts.borrow().last(), Some(&0));
        assert_eq!(bench.last().id, OTHER);
        assert!(bench.last().records());
        // To the soundboard's: its copy, not its packets.
        bench.follow(Some(&component()), 2_000).unwrap();
        assert!(bench.opened.borrow()[1].is_closed());
        assert!(!bench.last().records());
        // No microphone any more: nothing held, lane A1 over.
        let before = bench.restarts();
        bench.follow(None, 3_000).unwrap();
        assert_eq!(bench.open_now(), 0);
        assert_eq!(bench.restarts(), before + 1);
    }

    #[test]
    fn a_microphone_refused_is_tried_again_after_a_few_seconds() {
        let mut bench = Bench {
            refuse: true,
            ..Bench::default()
        };
        assert!(bench.follow(Some(&device(VOICE)), 1_000).is_err());
        bench.refuse = false;
        bench
            .follow(Some(&device(VOICE)), 1_000 + MIC_RETRY_MS - 1)
            .unwrap();
        assert!(bench.opened.borrow().is_empty());
        bench
            .follow(Some(&device(VOICE)), 1_000 + MIC_RETRY_MS)
            .unwrap();
        assert_eq!(bench.open_now(), 1);
        // Another microphone is not held back by this one.
        let mut other = Bench {
            refuse: true,
            ..Bench::default()
        };
        assert!(other.follow(Some(&device(VOICE)), 0).is_err());
        other.refuse = false;
        other.follow(Some(&device(OTHER)), 1).unwrap();
        assert_eq!(other.open_now(), 1);
    }

    #[test]
    fn a_microphone_that_stops_is_closed_then_opened_again_after_a_few_seconds() {
        let mut bench = Bench::default();
        bench.follow(Some(&device(VOICE)), 0).unwrap();
        bench.opened.borrow()[0]
            .running
            .store(false, Ordering::Relaxed);
        let before = bench.restarts();
        bench.follow(Some(&device(VOICE)), 1_000).unwrap();
        assert!(bench.opened.borrow()[0].is_closed());
        // Its packets were on lane A1: the next ones start over.
        assert_eq!(bench.restarts(), before + 1);
        assert_eq!(bench.opened.borrow().len(), 1);
        bench
            .follow(Some(&device(VOICE)), 1_000 + MIC_RETRY_MS)
            .unwrap();
        assert_eq!(bench.opened.borrow().len(), 2);
        assert_eq!(bench.open_now(), 1);
        // Held for the copy only, it leaves lane A1 alone when it stops.
        let mut held = Bench::default();
        held.follow(Some(&component()), 0).unwrap();
        held.opened.borrow()[0]
            .running
            .store(false, Ordering::Relaxed);
        let before = held.restarts();
        held.follow(Some(&component()), 1_000).unwrap();
        assert!(held.opened.borrow()[0].is_closed());
        assert_eq!(held.restarts(), before);
    }

    #[test]
    fn the_copy_feeds_lane_a1_while_it_moves_else_the_held_microphone_does() {
        let mut bench = Bench::default();
        bench.follow(Some(&component()), 0).unwrap();
        let start = bench.restarts();
        // The component is given time to start writing.
        assert!(!bench.copy(0, TAP_STALE_MS - 1));
        assert!(!bench.last().records());
        assert!(bench.copy(480, 500));
        assert!(!bench.last().records());
        assert!(!bench.copy(0, 500 + TAP_STALE_MS - 1));
        assert!(!bench.last().records());
        assert_eq!(bench.restarts(), start);
        // Still: the component does not run, so the stream carries no
        // sound of the soundboard either; lane A1 takes it.
        assert!(!bench.copy(0, 500 + TAP_STALE_MS));
        assert!(bench.last().records());
        assert_eq!(bench.restarts(), start + 1);
        assert!(!bench.copy(0, 9_000));
        assert_eq!(bench.restarts(), start + 1);
        // The copy moves again: back to it, lane A1 over.
        assert!(bench.copy(480, 10_000));
        assert!(!bench.last().records());
        assert_eq!(bench.restarts(), start + 2);
    }

    #[test]
    fn the_copy_never_feeds_lane_a1_for_another_microphone() {
        let mut bench = Bench::default();
        bench.follow(Some(&device(VOICE)), 0).unwrap();
        let start = bench.restarts();
        assert!(!bench.copy(480, 100));
        assert!(!bench.copy(0, 60_000));
        assert!(bench.last().records());
        assert_eq!(bench.restarts(), start);
        let mut none = Bench::default();
        assert!(!none.copy(480, 0));
    }

    #[test]
    fn each_microphone_taken_starts_on_its_own_feed() {
        let mut bench = Bench::default();
        bench.follow(Some(&component()), 0).unwrap();
        bench.copy(0, TAP_STALE_MS);
        assert!(bench.last().records());
        // Another microphone: its packets.
        bench.follow(Some(&device(VOICE)), 5_000).unwrap();
        assert!(bench.last().records());
        // The soundboard's again: its copy first, with time to start.
        bench.follow(Some(&component()), 6_000).unwrap();
        assert!(!bench.last().records());
        assert!(!bench.copy(0, 6_000 + TAP_STALE_MS - 1));
        assert!(!bench.last().records());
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
            let reader =
                Reader::claim(&section.view(), 1_000, std::process::id(), rate, 1).unwrap();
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
            self.reader =
                Reader::claim(&self.section.view(), 1_000, std::process::id(), rate, 1).unwrap();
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
        tap.fetch(&apo.section.view());
        tap.place(ticks, Clock::new(0), recorder);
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

    #[test]
    fn the_copy_says_how_many_samples_it_gave() {
        let mut apo = Apo::new(4_800, 48_000);
        let mut tap = MicTap::default();
        // The first read starts at the newest sample.
        apo.hears(0.5, 480);
        assert_eq!(tap.fetch(&apo.section.view()), 0);
        apo.hears(0.5, 480);
        assert_eq!(tap.fetch(&apo.section.view()), 480);
        assert_eq!(tap.fetch(&apo.section.view()), 0);
        // A rate out of bounds: written by something else, nothing taken.
        apo.hears(0.5, 480);
        apo.scramble_rate(1);
        assert_eq!(tap.fetch(&apo.section.view()), 0);
        // Nothing fetched: nothing placed.
        let mut recorder = Recorder::new(5);
        tap.place(TICKS_PER_SECOND, Clock::new(0), &mut recorder);
        assert!(recorder.lanes().is_empty());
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
    fn a_mistimed_packet_follows_a_long_one_by_its_whole_length() {
        // 12 000 frames: more than the 200 ms the placer smooths, so a
        // mistimed packet put anywhere but right after it would show.
        let mut recorder = Recorder::new(5);
        let mut stream = game();
        let clock = Clock::new(0);
        stream.push(
            Some(ticks_of(48_000)),
            false,
            &level(0.5, 12_000),
            clock,
            1,
            &mut recorder,
        );
        stream.push(None, false, &level(0.25, 480), clock, 2, &mut recorder);
        let a3 = lane_a3(&recorder, 61_000);
        assert_eq!(count(&a3[48_000..60_000], 16_384), 12_000);
        assert_eq!(count(&a3[60_000..60_480], 8_192), 480);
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
    fn a_mistimed_packet_follows_the_newest_packet_placed() {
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
        // Far ahead: the placer re-anchors on this stamp.
        stream.push(
            Some(ticks_of(96_000)),
            false,
            &level(0.25, 480),
            clock,
            2,
            &mut recorder,
        );
        stream.push(None, false, &level(0.75, 480), clock, 3, &mut recorder);
        let a3 = lane_a3(&recorder, 97_000);
        assert_eq!(count(&a3[48_000..48_480], 16_384), 480);
        assert!(a3[48_480..96_000].iter().all(|sample| *sample == 0));
        assert_eq!(count(&a3[96_000..96_480], 8_192), 480);
        assert_eq!(count(&a3[96_480..96_960], 24_575), 480);
    }

    #[test]
    fn a_packet_of_the_microphone_goes_to_lane_a1_at_its_stamp() {
        let mut recorder = Recorder::new(5);
        let mut stream = MicStream::default();
        stream.push(
            Some(ticks_of(48_000)),
            false,
            &[0.5; 480],
            Clock::new(0),
            &mut recorder,
        );
        let a1 = lane_a1(&recorder, 49_000);
        assert_eq!(a1.len(), 49_000);
        assert_eq!(count(&a1[48_000..48_480], 16_384), 480);
        assert_eq!(count(&a1, 0), 49_000 - 480);
    }

    #[test]
    fn a_mistimed_packet_of_the_microphone_follows_the_one_before() {
        let mut recorder = Recorder::new(5);
        let mut stream = MicStream::default();
        let clock = Clock::new(0);
        // Nowhere to go before a stamped packet.
        stream.push(None, false, &[0.75; 480], clock, &mut recorder);
        assert!(recorder.lanes().is_empty());
        stream.push(
            Some(ticks_of(48_000)),
            false,
            &[0.5; 480],
            clock,
            &mut recorder,
        );
        stream.push(None, false, &[0.25; 480], clock, &mut recorder);
        let a1 = lane_a1(&recorder, 50_000);
        assert_eq!(count(&a1[48_000..48_480], 16_384), 480);
        assert_eq!(count(&a1[48_480..48_960], 8_192), 480);
        assert_eq!(count(&a1, 24_575), 0);
    }

    #[test]
    fn after_lost_frames_the_microphone_starts_over_on_its_stamp() {
        let mut recorder = Recorder::new(5);
        let mut stream = MicStream::default();
        let clock = Clock::new(0);
        stream.push(
            Some(ticks_of(48_000)),
            false,
            &[0.5; 480],
            clock,
            &mut recorder,
        );
        // 4 000 frames lost: the placer would smooth them without the
        // restart.
        stream.push(
            Some(ticks_of(52_480)),
            true,
            &[0.25; 480],
            clock,
            &mut recorder,
        );
        let a1 = lane_a1(&recorder, 54_000);
        assert_eq!(count(&a1[48_000..48_480], 16_384), 480);
        assert!(a1[48_480..52_480].iter().all(|sample| *sample == 0));
        assert_eq!(count(&a1[52_480..52_960], 8_192), 480);
    }

    #[test]
    fn a_mistimed_packet_of_the_microphone_follows_a_long_one_by_its_whole_length() {
        // 12 000 frames: more than the 200 ms the placer smooths.
        let mut recorder = Recorder::new(5);
        let mut stream = MicStream::default();
        let clock = Clock::new(0);
        stream.push(
            Some(ticks_of(48_000)),
            false,
            &[0.5; 12_000],
            clock,
            &mut recorder,
        );
        stream.push(None, false, &[0.25; 480], clock, &mut recorder);
        let a1 = lane_a1(&recorder, 61_000);
        assert_eq!(count(&a1[48_000..60_000], 16_384), 12_000);
        assert_eq!(count(&a1[60_000..60_480], 8_192), 480);
    }

    #[test]
    fn a_packet_left_out_of_lane_a1_makes_the_next_start_over() {
        let mut recorder = Recorder::new(5);
        let mut stream = MicStream::default();
        let clock = Clock::new(0);
        stream.offer(
            true,
            Some(ticks_of(48_000)),
            false,
            &[0.5; 480],
            clock,
            &mut recorder,
        );
        // Lane A1 reads the copy meanwhile: this packet stays out.
        stream.offer(false, None, false, &[0.25; 480], clock, &mut recorder);
        // Back on lane A1, a mistimed packet no longer follows the last one
        // placed: nowhere to go.
        stream.offer(true, None, false, &[0.75; 480], clock, &mut recorder);
        stream.offer(
            true,
            Some(ticks_of(72_000)),
            false,
            &[0.75; 480],
            clock,
            &mut recorder,
        );
        let a1 = lane_a1(&recorder, 73_000);
        assert_eq!(count(&a1, 16_384), 480);
        assert_eq!(count(&a1, 8_192), 0);
        assert_eq!(count(&a1[72_000..72_480], 24_575), 480);
        assert_eq!(count(&a1, 24_575), 480);
    }

    /// Lane A2's left channel in the replay ending at `end`, from 0.
    fn lane_a2(recorder: &Recorder, end: u64) -> Vec<i16> {
        let tracks = recorder.snapshot(end);
        let track = tracks
            .iter()
            .find(|track| track.lane == Lane::SOUNDBOARD)
            .unwrap();
        assert_eq!(
            (track.channels, track.label.as_str()),
            (2, SOUNDBOARD_LABEL)
        );
        track.samples.iter().step_by(2).copied().collect()
    }

    /// Counter time of timeline position `frame` (the clock starts at 0)
    /// for a counter at `frequency`, rounded up.
    fn qpc_of(frame: u64, frequency: u64) -> u64 {
        u64::try_from((u128::from(frame) * u128::from(frequency)).div_ceil(48_000)).unwrap()
    }

    /// The engine mixes `frames` frames at `level` (never real sound) from
    /// timeline position `frame` on.
    fn mixes(writer: &mut TapWriter, frequency: u64, frame: u64, at: f32, frames: usize) {
        writer.write(qpc_of(frame, frequency), &level(at, frames));
    }

    #[test]
    fn the_mix_reaches_lane_a2_at_its_stamp() {
        // The counter's frequency depends on the machine.
        for frequency in [10_000_000, 3_579_545, 24_000_000] {
            let (mut writer, mut tap) = mix_tap(200, frequency);
            let mut recorder = Recorder::new(5);
            let mut mix = MixReader::default();
            mixes(&mut writer, frequency, 48_000, 0.5, 480);
            mix.read(&mut tap, Clock::new(0), &mut recorder);
            let a2 = lane_a2(&recorder, 49_000);
            assert_eq!(count(&a2[48_000..48_480], 16_384), 480, "{frequency} Hz");
            assert_eq!(count(&a2, 0), 49_000 - 480, "{frequency} Hz");
        }
    }

    #[test]
    fn the_blocks_of_a_sound_follow_each_other_without_a_gap() {
        let frequency = 3_579_545;
        let (mut writer, mut tap) = mix_tap(200, frequency);
        let mut recorder = Recorder::new(5);
        let mut mix = MixReader::default();
        // Ten blocks, read in two goes.
        mixes(&mut writer, frequency, 48_000, 0.5, 2_400);
        mix.read(&mut tap, Clock::new(0), &mut recorder);
        mixes(&mut writer, frequency, 50_400, 0.5, 2_400);
        mix.read(&mut tap, Clock::new(0), &mut recorder);
        let a2 = lane_a2(&recorder, 54_000);
        assert_eq!(count(&a2[48_000..52_800], 16_384), 4_800);
        assert_eq!(count(&a2, 0), 54_000 - 4_800);
    }

    #[test]
    fn after_an_idle_gap_the_mix_starts_on_its_stamp() {
        let frequency = TICKS_PER_SECOND;
        let (mut writer, mut tap) = mix_tap(200, frequency);
        let mut recorder = Recorder::new(5);
        let mut mix = MixReader::default();
        let clock = Clock::new(0);
        mixes(&mut writer, frequency, 48_000, 0.5, 480);
        mix.read(&mut tap, clock, &mut recorder);
        // 90 ms of idle (the engine writes nothing), then the next sound:
        // too short for the placer to re-anchor on its own.
        mixes(&mut writer, frequency, 52_800, 0.25, 480);
        mix.read(&mut tap, clock, &mut recorder);
        let a2 = lane_a2(&recorder, 54_000);
        assert_eq!(count(&a2[48_000..48_480], 16_384), 480);
        assert!(a2[48_480..52_800].iter().all(|sample| *sample == 0));
        assert_eq!(count(&a2[52_800..53_280], 8_192), 480);
    }

    #[test]
    fn a_block_up_to_the_tolerance_ahead_or_behind_stays_with_the_sound() {
        let frequency = TICKS_PER_SECOND;
        let (mut writer, mut tap) = mix_tap(200, frequency);
        let mut recorder = Recorder::new(5);
        let mut mix = MixReader::default();
        let clock = Clock::new(0);
        mixes(&mut writer, frequency, 48_000, 0.5, 480);
        // Exactly the tolerance ahead (the engine moved its stamps).
        let ahead = 48_480 + TOLERANCE_FRAMES;
        mixes(&mut writer, frequency, ahead, 0.25, 480);
        // Then 100 frames behind where it should be.
        mixes(&mut writer, frequency, ahead + 480 - 100, 0.75, 480);
        mix.read(&mut tap, clock, &mut recorder);
        let a2 = lane_a2(&recorder, 50_000);
        assert_eq!(count(&a2[48_000..48_480], 16_384), 480);
        assert_eq!(count(&a2[48_480..48_960], 8_192), 480);
        assert_eq!(count(&a2[48_960..49_440], 24_575), 480);
    }

    #[test]
    fn one_frame_past_the_tolerance_starts_the_mix_over() {
        let frequency = TICKS_PER_SECOND;
        let (mut writer, mut tap) = mix_tap(200, frequency);
        let mut recorder = Recorder::new(5);
        let mut mix = MixReader::default();
        mixes(&mut writer, frequency, 48_000, 0.5, 480);
        let ahead = 48_480 + TOLERANCE_FRAMES + 1;
        mixes(&mut writer, frequency, ahead, 0.25, 480);
        mix.read(&mut tap, Clock::new(0), &mut recorder);
        let a2 = lane_a2(&recorder, 50_000);
        let ahead = usize::try_from(ahead).unwrap();
        assert!(a2[48_480..ahead].iter().all(|sample| *sample == 0));
        assert_eq!(count(&a2[ahead..ahead + 480], 8_192), 480);
    }

    #[test]
    fn blocks_the_tap_lost_stay_silent() {
        let frequency = TICKS_PER_SECOND;
        let (mut writer, mut tap) = mix_tap(4, frequency);
        let mut recorder = Recorder::new(5);
        let mut mix = MixReader::default();
        let clock = Clock::new(0);
        mixes(&mut writer, frequency, 48_000, 0.5, 480);
        mix.read(&mut tap, clock, &mut recorder);
        // Six blocks while the recorder looked away: the ring holds four.
        mixes(&mut writer, frequency, 48_480, 0.25, 2_880);
        mix.read(&mut tap, clock, &mut recorder);
        assert_eq!(tap.lost(), 2);
        let a2 = lane_a2(&recorder, 52_000);
        assert_eq!(count(&a2[48_000..48_480], 16_384), 480);
        assert!(a2[48_480..49_440].iter().all(|sample| *sample == 0));
        assert_eq!(count(&a2[49_440..51_360], 8_192), 1_920);
    }

    #[test]
    fn a_new_tap_starts_the_mix_over() {
        let frequency = TICKS_PER_SECOND;
        let (mut writer, mut tap) = mix_tap(200, frequency);
        let mut recorder = Recorder::new(5);
        let mut mix = MixReader::default();
        let clock = Clock::new(0);
        mixes(&mut writer, frequency, 48_000, 0.5, 480);
        mix.read(&mut tap, clock, &mut recorder);
        let (mut writer, mut tap) = mix_tap(200, frequency);
        mix.restart(&mut recorder);
        // Within the tolerance of the old tap's sound, yet a new stream:
        // on its own stamp.
        mixes(&mut writer, frequency, 48_600, 0.25, 480);
        mix.read(&mut tap, clock, &mut recorder);
        let a2 = lane_a2(&recorder, 50_000);
        assert!(a2[48_480..48_600].iter().all(|sample| *sample == 0));
        assert_eq!(count(&a2[48_600..49_080], 8_192), 480);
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
