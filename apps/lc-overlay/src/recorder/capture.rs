//! The capture threads of the recorder (Windows): the Windows default
//! microphone, held open while the recorder runs (A1), the soundboard's mix
//! read from its engine's tap (A2) and one process loopback per application
//! with an audio session (A3–A8), every block stamped by the performance
//! counter and placed on the recorder's timeline.
//!
//! The decisions (which microphone and processes to capture, stamps,
//! retries, lanes) are the pure functions of [`super::sources`] and
//! `lc-recorder`; this module only runs them against Windows.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lc_audio::tap::MixTap;
use lc_recorder::{
    plan_captures, qpc_to_ticks, Clock, LaneStatus, Process, Recorder, StreamId, Track,
};
use lc_win_audio::{
    default_capture_endpoint, now_ms, process_path, processes, qpc_frequency, qpc_now,
    render_sessions, MicCapture, MicLink, ProcessLoopback,
};

use super::sources::{
    app_key, app_label, capture_changes, mic_source, replay_end, AppStream, HeldCapture, MicHolder,
    MicStream, MicTap, MixReader, Retry,
};

/// The tap is read this often (it holds about five seconds).
const MIC_POLL: Duration = Duration::from_millis(20);
/// The APO's section is looked for again this often while it is missing.
const MIC_RETRY: Duration = Duration::from_secs(2);
/// The default microphone is checked this often (the microphone the
/// component's copy carries, at each read of that copy).
const MIC_CHECK: Duration = Duration::from_secs(1);
/// The soundboard's tap is read this often (it holds two seconds).
const MIX_POLL: Duration = Duration::from_millis(20);
/// The soundboard is asked for a tap again this often while it has none
/// to give (its engine not started yet, or unavailable).
const MIX_RETRY: Duration = Duration::from_secs(2);
/// The audio sessions are listed this often.
const APPS_POLL: Duration = Duration::from_secs(1);
/// A waiting thread checks for the stop this often.
const STOP_CHECK: Duration = Duration::from_millis(20);

/// The performance counter now, in the clock's 100 ns units.
fn now_ticks() -> u64 {
    qpc_to_ticks(qpc_now(), qpc_frequency())
}

struct Shared {
    recorder: Mutex<Recorder>,
    clock: Clock,
    stop: AtomicBool,
}

impl Shared {
    /// A recorder of the last `seconds` whose timeline starts now.
    fn new(seconds: u32) -> Shared {
        Shared {
            recorder: Mutex::new(Recorder::new(seconds)),
            clock: Clock::new(now_ticks()),
            stop: AtomicBool::new(false),
        }
    }

    fn recorder(&self) -> MutexGuard<'_, Recorder> {
        self.recorder.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The engine is stopping.
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Waits `duration`, or less once the engine stops: `false` then.
    fn wait(&self, duration: Duration) -> bool {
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

/// The running recorder; dropping it stops every capture and frees the
/// samples kept.
pub struct Engine {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Engine {
    /// Starts keeping the last `seconds` (bounded by `lc-recorder`).
    /// `mix` asks the soundboard for a tap on its mix (`None` while it has
    /// no engine).
    pub fn start(seconds: u32, mix: impl Fn() -> Option<MixTap> + Send + 'static) -> Engine {
        let shared = Arc::new(Shared::new(seconds));
        let threads = [
            spawn("recorder-mic", &shared, microphone),
            spawn("recorder-mix", &shared, move |shared| {
                soundboard(shared, &mix)
            }),
            spawn("recorder-apps", &shared, apps),
        ]
        .into_iter()
        .flatten()
        .collect();
        Engine { shared, threads }
    }

    pub fn seconds(&self) -> u32 {
        self.shared.recorder().seconds()
    }

    /// The lanes holding sound in the replay ending now.
    pub fn snapshot(&self) -> Vec<Track> {
        let end = replay_end(self.shared.clock.frame(now_ticks()));
        self.shared.recorder().snapshot(end)
    }

    pub fn lanes(&self) -> Vec<LaneStatus> {
        self.shared.recorder().lanes()
    }

    pub fn memory_bytes(&self) -> usize {
        self.shared.recorder().memory_bytes()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            if thread.join().is_err() {
                tracing::warn!("enregistreur : un fil de capture s'est arrêté sur une panique");
            }
        }
    }
}

fn spawn(
    name: &str,
    shared: &Arc<Shared>,
    run: impl FnOnce(&Arc<Shared>) + Send + 'static,
) -> Option<JoinHandle<()>> {
    let shared = Arc::clone(shared);
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || run(&shared))
        .map_err(|error| tracing::warn!(%error, thread = name, "enregistreur : fil non démarré"))
        .ok()
}

/// A1: the Windows default microphone, held open while the recorder runs,
/// whether an application uses it or not ([`MicHolder`]). The soundboard's
/// is read from the copy its component writes, without the soundboard's
/// sounds (holding it open keeps the component writing), or from its
/// packets while that copy stands still; another one is recorded as
/// Windows gives it. The soundboard's is the one the copy carries (the
/// microphone the soundboard follows): the default is checked again every
/// [`MIC_CHECK`], the copy's microphone at each read of the copy, so a
/// copy that turns to another microphone never reaches lane A1.
fn microphone(shared: &Arc<Shared>) {
    let mut holder = MicHolder::<MicCapture>::default();
    let mut copy = CopyReader::default();
    let mut restart = || shared.recorder().end_stream(StreamId::Mic);
    let mut checked: Option<Instant> = None;
    let mut default: Option<String> = None;
    loop {
        let due = checked.is_none_or(|at| at.elapsed() >= MIC_CHECK);
        if due {
            checked = Some(Instant::now());
            default = default_capture_endpoint();
        }
        let wanted = mic_source(default.as_deref(), copy.copied());
        if due || holder.source() != wanted.as_ref() {
            let open = |id: &str, record| start_mic(shared, id, record);
            if let Err(error) = holder.follow(wanted, now_ms(), open, &mut restart) {
                tracing::debug!(%error, "enregistreur : capture du micro refusée");
            }
            if !holder.reads_copy() {
                copy.pause();
            }
        }
        let pause = if holder.reads_copy() {
            let samples = copy.fetch();
            let now = now_ticks();
            if holder.copy(samples, now_ms(), &mut restart) {
                copy.tap.place(now, shared.clock, &mut shared.recorder());
            }
            MIC_POLL
        } else {
            checked.map_or(MIC_CHECK, |at| MIC_CHECK.saturating_sub(at.elapsed()))
        };
        if !shared.wait(pause) {
            return;
        }
    }
}

impl HeldCapture for MicCapture {
    fn is_running(&self) -> bool {
        MicCapture::is_running(self)
    }
}

/// The copy of the soundboard's microphone its component writes (the APO's
/// tap).
#[derive(Default)]
struct CopyReader {
    link: Option<MicLink>,
    tap: MicTap,
    /// The section is not looked for again before then.
    next_open: Option<Instant>,
}

impl CopyReader {
    /// The section, opened when missing: looked for again every
    /// [`MIC_RETRY`].
    fn link(&mut self) -> Option<&MicLink> {
        if self.link.is_none() {
            if self.next_open.is_some_and(|at| Instant::now() < at) {
                return None;
            }
            match MicLink::open() {
                Ok(opened) => {
                    self.link = Some(opened);
                    self.tap.restart();
                    self.next_open = None;
                }
                Err(_) => {
                    self.next_open = Some(Instant::now() + MIC_RETRY);
                    return None;
                }
            }
        }
        self.link.as_ref()
    }

    /// The microphone the copy carries ([`lc_mic_ring::tap_endpoint`]); 0
    /// while its section is missing.
    fn copied(&mut self) -> u64 {
        self.link()
            .map_or(0, |link| lc_mic_ring::tap_endpoint(&link.view()))
    }

    /// Takes what the copy gave since the last call: none while its section
    /// is missing.
    fn fetch(&mut self) -> usize {
        if self.link().is_none() {
            return 0;
        }
        self.link
            .as_ref()
            .map_or(0, |link| self.tap.fetch(&link.view()))
    }

    /// Lane A1 leaves the copy: back on it, the copy is read from its
    /// newest sample, as a new stream.
    fn pause(&mut self) {
        self.tap.restart();
    }
}

/// Opens microphone `id`. Its packets go to lane A1 while `record` is set,
/// read with the recorder locked; else the stream only keeps the
/// soundboard's component running.
fn start_mic(
    shared: &Arc<Shared>,
    id: &str,
    record: Arc<AtomicBool>,
) -> Result<MicCapture, String> {
    let mut stream = MicStream::default();
    let sink = Arc::clone(shared);
    MicCapture::start(id, move |packet| {
        let mut recorder = sink.recorder();
        stream.offer(
            record.load(Ordering::Relaxed),
            packet.ticks,
            packet.discontinuity,
            packet.samples,
            sink.clock,
            &mut recorder,
        );
    })
}

/// A2: the soundboard's mix, read from its engine's tap. A tap is asked for
/// again while the soundboard has none to give, and once the engine dropped
/// the one read (it stopped, or a newer tap replaced it).
fn soundboard(shared: &Arc<Shared>, attach: &dyn Fn() -> Option<MixTap>) {
    let mut tap: Option<MixTap> = None;
    let mut mix = MixReader::default();
    loop {
        if !tap.as_ref().is_some_and(MixTap::is_attached) {
            tap = attach();
            mix.restart(&mut shared.recorder());
        }
        if let Some(tap) = tap.as_mut() {
            mix.read(tap, shared.clock, &mut shared.recorder());
        }
        let pause = if tap.is_some() { MIX_POLL } else { MIX_RETRY };
        if !shared.wait(pause) {
            return;
        }
    }
}

/// The processes to capture and their executable's file name.
struct Wanted {
    pids: Vec<u32>,
    exes: BTreeMap<u32, String>,
}

/// One capture per application with an audio session, never the overlay
/// (its board's media are not an application of the user).
fn wanted_captures(own: u32) -> Option<Wanted> {
    let sessions = render_sessions()
        .map_err(|error| tracing::debug!(%error, "enregistreur : sessions audio illisibles"))
        .ok()?;
    let list = processes()
        .map_err(|error| tracing::debug!(%error, "enregistreur : processus illisibles"))
        .ok()?;
    let mut audio: Vec<u32> = sessions.iter().map(|session| session.pid).collect();
    audio.sort_unstable();
    audio.dedup();
    let tree: Vec<Process> = list
        .iter()
        .map(|entry| Process {
            pid: entry.pid,
            parent: entry.parent,
            key: app_key(None, &entry.exe),
        })
        .collect();
    let pids = plan_captures(&tree, &audio, own);
    let exes = list
        .into_iter()
        .filter(|entry| pids.contains(&entry.pid))
        .map(|entry| (entry.pid, entry.exe))
        .collect();
    Some(Wanted { pids, exes })
}

/// A3–A8: follows the audio sessions, one process loopback per application.
fn apps(shared: &Arc<Shared>) {
    let own = std::process::id();
    let mut captures: BTreeMap<u32, ProcessLoopback> = BTreeMap::new();
    let mut retry = Retry::default();
    loop {
        if let Some(wanted) = wanted_captures(own) {
            let now = now_ms();
            // A capture ends by itself when its process exits or its stream
            // fails: it is tried again later if still wanted.
            let ended: Vec<u32> = captures
                .iter()
                .filter(|(_, capture)| !capture.is_running())
                .map(|(pid, _)| *pid)
                .collect();
            for pid in ended {
                captures.remove(&pid);
                shared.recorder().end_stream(StreamId::Process(pid));
                retry.failed(pid, now);
            }
            retry.keep_only(&wanted.pids);
            let running: BTreeSet<u32> = captures.keys().copied().collect();
            let changes = capture_changes(&running, &wanted.pids);
            for pid in changes.stop {
                captures.remove(&pid);
                shared.recorder().end_stream(StreamId::Process(pid));
            }
            for pid in changes.start {
                // A start may wait for Windows for seconds: a stop asked
                // meanwhile does not wait for the others.
                if shared.stopping() {
                    return;
                }
                if !retry.allows(&pid, now) {
                    continue;
                }
                let exe = wanted.exes.get(&pid).map_or("", String::as_str);
                match start_capture(shared, pid, exe) {
                    Ok(capture) => {
                        captures.insert(pid, capture);
                    }
                    Err(error) => {
                        tracing::debug!(pid, %error, "enregistreur : capture refusée");
                        retry.failed(pid, now);
                    }
                }
            }
        }
        if !shared.wait(APPS_POLL) {
            // Dropping the captures stops each one and waits for it.
            return;
        }
    }
}

fn start_capture(shared: &Arc<Shared>, pid: u32, exe: &str) -> Result<ProcessLoopback, String> {
    let mut stream = AppStream::new(
        pid,
        app_key(process_path(pid).as_deref(), exe),
        app_label(exe),
    );
    let sink = Arc::clone(shared);
    ProcessLoopback::start(pid, move |packet| {
        stream.push(
            packet.ticks,
            packet.discontinuity,
            packet.samples,
            sink.clock,
            now_ms(),
            &mut sink.recorder(),
        );
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use lc_audio::tap::mix_tap;
    use lc_recorder::Lane;

    use super::*;

    #[test]
    fn the_clock_runs_in_100_ns_units() {
        let start = now_ticks();
        let clock = Instant::now();
        std::thread::sleep(Duration::from_millis(50));
        let ticks = now_ticks() - start;
        let elapsed = u64::try_from(clock.elapsed().as_nanos() / 100).unwrap();
        assert!(
            ticks.abs_diff(elapsed) < 20_000,
            "{ticks} ticks for {elapsed}"
        );
    }

    /// Runs the A2 thread on a new recorder, with taps from `attach`, until
    /// `done` holds (at most five seconds); then stops it. Whether `done`
    /// held, and the recorder.
    fn run_mix(
        attach: impl Fn() -> Option<MixTap> + Send + 'static,
        done: impl Fn(&Shared) -> bool,
    ) -> (bool, Arc<Shared>) {
        let shared = Arc::new(Shared::new(5));
        let thread = spawn("test-mix", &shared, move |shared| {
            soundboard(shared, &attach);
        })
        .unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        let mut held = done(&shared);
        while !held && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
            held = done(&shared);
        }
        shared.stop.store(true, Ordering::Relaxed);
        thread.join().unwrap();
        (held, shared)
    }

    #[test]
    fn the_mix_of_the_engines_tap_reaches_lane_a2() {
        let (mut writer, tap) = mix_tap(200, qpc_frequency());
        // 10 ms at a constant level, never real sound.
        writer.write(qpc_now(), &[0.5; 960]);
        let tap = Mutex::new(Some(tap));
        let (held, _) = run_mix(
            move || tap.lock().unwrap().take(),
            |shared| {
                shared
                    .recorder()
                    .lanes()
                    .iter()
                    .any(|lane| lane.lane == Lane::SOUNDBOARD)
            },
        );
        drop(writer);
        assert!(held, "nothing reached lane A2");
    }

    #[test]
    fn a_tap_the_engine_dropped_is_asked_for_again() {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let (writer, tap) = mix_tap(4, qpc_frequency());
        drop(writer);
        let tap = Mutex::new(Some(tap));
        let (held, _) = run_mix(
            move || {
                count.fetch_add(1, Ordering::Relaxed);
                tap.lock().unwrap().take()
            },
            |_| asked.load(Ordering::Relaxed) >= 2,
        );
        assert!(held, "asked {} time(s)", asked.load(Ordering::Relaxed));
    }

    #[test]
    fn a_soundboard_without_a_tap_is_asked_again_every_two_seconds() {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let started = Instant::now();
        let second = Mutex::new(None);
        let (held, _) = run_mix(
            move || {
                count.fetch_add(1, Ordering::Relaxed);
                None
            },
            |_| {
                let asked = asked.load(Ordering::Relaxed);
                if asked >= 2 {
                    second.lock().unwrap().get_or_insert(started.elapsed());
                }
                asked >= 2
            },
        );
        assert!(held, "asked once only");
        let second = second.lock().unwrap().unwrap();
        assert!(
            second >= MIX_RETRY - Duration::from_millis(100),
            "{second:?}"
        );
    }

    #[test]
    fn the_mix_of_a_new_tap_starts_over_on_its_own_stamps() {
        let frequency = qpc_frequency();
        let (mut first_writer, first) = mix_tap(200, frequency);
        let (mut second_writer, second) = mix_tap(200, frequency);
        // Levels, never real sound, a moment ahead of the recorder's start.
        let start = qpc_now() + frequency / 10;
        first_writer.write(start, &[0.5; 960]);
        // 600 frames after the first block's start: within the placer's
        // tolerance of its end, yet from another tap.
        second_writer.write(start + 600 * frequency / 48_000, &[0.25; 960]);
        // The engine dropped the first tap: it is read, then replaced.
        drop(first_writer);
        let taps = Mutex::new(vec![second, first]);
        let at = |shared: &Shared| shared.clock.frame(qpc_to_ticks(start, frequency));
        let (held, shared) = run_mix(
            move || taps.lock().unwrap().pop(),
            |shared| {
                let end = at(shared) + 1_000;
                shared
                    .recorder()
                    .lanes()
                    .iter()
                    .any(|lane| lane.lane == Lane::SOUNDBOARD && lane.head >= end)
            },
        );
        drop(second_writer);
        assert!(held, "the second tap never reached lane A2");
        let at = usize::try_from(at(&shared)).unwrap();
        let tracks = shared
            .recorder()
            .snapshot(u64::try_from(at + 2_000).unwrap());
        let track = tracks
            .iter()
            .find(|track| track.lane == Lane::SOUNDBOARD)
            .unwrap();
        let left: Vec<i16> = track.samples.iter().step_by(2).copied().collect();
        assert!(left[at..at + 480].iter().all(|sample| *sample == 16_384));
        assert!(left[at + 480..at + 599].iter().all(|sample| *sample == 0));
        let second = left[at + 599..at + 1_100]
            .iter()
            .filter(|sample| **sample == 8_192);
        assert_eq!(second.count(), 480);
    }
}
