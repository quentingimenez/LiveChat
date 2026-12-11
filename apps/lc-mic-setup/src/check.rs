//! The check after an installation: the helper opens each microphone it has
//! just equipped (that makes Windows build the microphone's capture chain)
//! and watches the APO's shared section for a reader of it. Windows runs no
//! effect at all on some microphones (a driver without signal processing
//! modes, as Steam Streaming Microphone): the APO is in their effect list
//! and never loads.
//!
//! [`Watch`] decides, as pure data; [`run`] feeds it what the microphones and
//! the section say, through what the PC gives it (the binary's
//! `win::check`, fakes in the tests), and never waits for a microphone
//! longer than [`Timing`] allows.
//!
//! A reader counts only once the readers of the engine before the restart
//! had time to die out ([`READER_TIMEOUT_MS`] past the first look at the
//! section): a slot of the old engine still looks live that long. A
//! microphone runs when such a reader names it. One is refused only when it
//! was open for a whole [`WAIT_MS`] with no reader of it, while such a
//! reader proves the APO runs in the engine restarted for the check: the
//! reader of a microphone checked, of a witness (a microphone known to run
//! the APO, opened only to show it loads) or of any application's stream.
//! Without that proof the APO may not have loaded
//! at all (its DLL, its section): the microphone is [`Check::Unseen`], never
//! refused. One that could not be opened (unplugged, disabled, kept by
//! Windows' privacy settings or another application), that the helper could
//! not watch (the section closed to it), that may have had no slot to show
//! in (every slot taken) or whose reader may be one naming no microphone is
//! unchecked: nothing proves Windows refuses it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lc_mic_ring::{endpoint_key, MAX_READERS, READER_TIMEOUT_MS};

/// How long, in milliseconds, an open microphone has to show a reader of
/// the APO. Windows starts the APO as the stream starts: the reader shows
/// within a few tens of milliseconds.
pub const WAIT_MS: u64 = 3_000;

/// What became of a microphone the installation was checked on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// A reader of the APO ran on it.
    Runs,
    /// It was open a whole [`WAIT_MS`] and no reader of the APO ran on it,
    /// while the APO ran in the engine.
    Refused,
    /// It was open a whole [`WAIT_MS`] and no reader of the APO ran on it,
    /// and nothing proves the APO ran anywhere in the engine: never refused
    /// for that.
    Unseen,
    /// It could not be checked: why, for the log.
    Unchecked(String),
}

/// What a watched microphone came to, before the end of the watch tells
/// whether its silence proves anything.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Runs,
    /// Open a whole wait without a reader of it.
    Silent,
    Unchecked(String),
}

/// Why a silent microphone stays unchecked when every reader slot of the
/// section was taken: the APO had none to show in.
pub const WHY_CROWDED: &str = "every reader slot of the section was taken";
/// Why it stays unchecked when a reader naming no microphone ran: that
/// reader may be it.
pub const WHY_UNNAMED: &str = "a reader of the APO named no microphone";
/// Why a microphone whose thread did not end in time is unchecked.
pub const WHY_STUCK: &str = "its stream did not stop in time";

/// The microphones being checked, by index, each known by its
/// [`endpoint_key`].
#[derive(Debug)]
pub struct Watch {
    keys: Vec<u64>,
    /// When each was opened (the ring's clock, in milliseconds).
    opened: Vec<Option<u64>>,
    decided: Vec<Option<Seen>>,
    /// The first look at the section (or at its absence).
    began: Option<u64>,
    /// Something proves the APO runs in the engine.
    proof: bool,
    /// Every reader slot was taken at a look.
    crowded: bool,
    /// A reader naming no microphone was live at a look.
    unnamed: bool,
}

impl Watch {
    pub fn new(keys: Vec<u64>) -> Watch {
        let count = keys.len();
        Watch {
            keys,
            opened: vec![None; count],
            decided: vec![None; count],
            began: None,
            proof: false,
            crowded: false,
            unnamed: false,
        }
    }

    fn decide(&mut self, index: usize, seen: Seen) {
        if let Some(slot @ None) = self.decided.get_mut(index) {
            *slot = Some(seen);
        }
    }

    /// Microphone `index` is not opened (`why`: unplugged, disabled…).
    pub fn skip(&mut self, index: usize, why: &str) {
        self.decide(index, Seen::Unchecked(why.to_owned()));
    }

    /// Microphone `index` was opened and started at `now_ms`; opening it
    /// again changes nothing.
    pub fn opened(&mut self, index: usize, now_ms: u64) {
        if let Some(slot @ None) = self.opened.get_mut(index) {
            *slot = Some(now_ms);
        }
    }

    /// Microphone `index` could not be opened.
    pub fn open_failed(&mut self, index: usize, why: &str) {
        self.decide(index, Seen::Unchecked(format!("not opened: {why}")));
    }

    /// The section cannot be read (closed to the helper, another layout):
    /// the microphones not seen yet stay unchecked.
    pub fn section_failed(&mut self, why: &str) {
        for index in 0..self.keys.len() {
            self.decide(index, Seen::Unchecked(format!("section: {why}")));
        }
    }

    /// The thread holding microphone `index` did not end in time: whatever
    /// was seen of it, it is unchecked.
    pub fn stuck(&mut self, index: usize) {
        if let Some(slot) = self.decided.get_mut(index) {
            *slot = Some(Seen::Unchecked(WHY_STUCK.to_owned()));
        }
    }

    /// The microphones open a whole [`WAIT_MS`] by `now_ms` and still
    /// undecided are silent.
    fn silent_by(&mut self, now_ms: u64) {
        let silent: Vec<usize> = self
            .opened
            .iter()
            .enumerate()
            .filter(|(_, opened)| opened.is_some_and(|at| now_ms > at.saturating_add(WAIT_MS)))
            .map(|(index, _)| index)
            .collect();
        for index in silent {
            self.decide(index, Seen::Silent);
        }
    }

    /// The section at `now_ms`: `live`, the endpoint keys of its live
    /// readers, one per live slot. Once the readers of the engine before
    /// are gone, a microphone read runs; one open a whole [`WAIT_MS`] by
    /// now without a reader is silent.
    pub fn readers(&mut self, now_ms: u64, live: impl IntoIterator<Item = u64>) {
        let live: Vec<u64> = live.into_iter().collect();
        let began = *self.began.get_or_insert(now_ms);
        self.crowded |= live.len() >= MAX_READERS;
        self.unnamed |= live.contains(&0);
        // Until then, a live slot may be one of the engine before the
        // restart: it proves nothing of the one checked.
        if now_ms > began.saturating_add(READER_TIMEOUT_MS) {
            self.proof |= !live.is_empty();
            let read: Vec<usize> = self
                .keys
                .iter()
                .enumerate()
                .filter(|(_, key)| live.contains(key))
                .map(|(index, _)| index)
                .collect();
            for index in read {
                self.decide(index, Seen::Runs);
            }
        }
        self.silent_by(now_ms);
    }

    /// No section at `now_ms`: no APO made it. A microphone open a whole
    /// [`WAIT_MS`] by now is silent.
    pub fn no_section(&mut self, now_ms: u64) {
        self.began.get_or_insert(now_ms);
        self.silent_by(now_ms);
    }

    /// Every microphone is decided.
    pub fn done(&self) -> bool {
        self.decided.iter().all(Option::is_some)
    }

    /// One answer per microphone, in order; one still undecided (the
    /// helper gave up waiting) is unchecked. A silent microphone is refused
    /// only with the proof that the APO ran, and while no reader could have
    /// been it unseen.
    pub fn finish(self) -> Vec<Check> {
        let (proof, crowded, unnamed) = (self.proof, self.crowded, self.unnamed);
        self.decided
            .into_iter()
            .map(|seen| match seen {
                Some(Seen::Runs) => Check::Runs,
                Some(Seen::Silent) if crowded => Check::Unchecked(WHY_CROWDED.to_owned()),
                Some(Seen::Silent) if unnamed => Check::Unchecked(WHY_UNNAMED.to_owned()),
                Some(Seen::Silent) if proof => Check::Refused,
                Some(Seen::Silent) => Check::Unseen,
                Some(Seen::Unchecked(why)) => Check::Unchecked(why),
                None => Check::Unchecked("no answer in time".to_owned()),
            })
            .collect()
    }
}

// ------------------------------------------------------------ the run

/// How long each step of [`run`] may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// How long a microphone may take to open: the engine has just
    /// restarted.
    pub open_wait: Duration,
    /// Pause between two attempts to open a microphone.
    pub open_retry: Duration,
    /// How often the section is read.
    pub poll: Duration,
    /// How often a held microphone's packets are thrown away.
    pub drain: Duration,
    /// The whole watch gives up after this long.
    pub give_up: Duration,
    /// How long the microphones' threads have to end once told to; one
    /// still running then is left behind, its microphone unchecked.
    pub join_wait: Duration,
}

/// The timing of the check on a PC: every microphone has its opening time
/// and a whole wait, with a second to spare.
pub const TIMING: Timing = Timing {
    open_wait: Duration::from_secs(2),
    open_retry: Duration::from_millis(100),
    poll: Duration::from_millis(50),
    drain: Duration::from_millis(20),
    give_up: Duration::from_millis(2_000 + WAIT_MS + 1_000),
    join_wait: Duration::from_secs(2),
};

/// A microphone [`run`] holds open: its packets are thrown away while it
/// is held, and dropping it closes it.
pub trait Held {
    fn drain(&mut self);
}

/// Opens a microphone by its endpoint ID, or says why not. Called on the
/// microphone's own thread.
pub type Opener<M> = Arc<dyn Fn(&str) -> Result<M, String> + Send + Sync>;

/// One read of the APO's section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Section {
    /// No section: no APO made it.
    Missing,
    /// The section cannot be read: why.
    Unreadable(String),
    /// The endpoint keys of its live readers, one per live slot.
    Readers(Vec<u64>),
}

/// What a microphone's thread tells.
enum Told {
    Opened(usize),
    Failed(usize, String),
}

/// Opens `id` (retrying for `timing.open_wait`, or until `stop`) and holds
/// it until `stop`.
fn hold<M: Held>(
    index: usize,
    id: &str,
    open: &Opener<M>,
    stop: &AtomicBool,
    tell: &mpsc::Sender<Told>,
    timing: &Timing,
) {
    let until = Instant::now() + timing.open_wait;
    let mut mic = loop {
        match open(id) {
            Ok(mic) => break mic,
            Err(error) if Instant::now() >= until || stop.load(Ordering::Acquire) => {
                let _told = tell.send(Told::Failed(index, error));
                return;
            }
            Err(_) => std::thread::sleep(timing.open_retry),
        }
    };
    let _told = tell.send(Told::Opened(index));
    while !stop.load(Ordering::Acquire) {
        mic.drain();
        std::thread::sleep(timing.drain);
    }
}

/// How often [`join_by`] looks at the threads.
const JOIN_POLL: Duration = Duration::from_millis(5);

/// Waits for `threads` until `wait` has passed, then leaves the ones still
/// running to end on their own: their indexes.
pub fn join_by(threads: Vec<(usize, JoinHandle<()>)>, wait: Duration) -> Vec<usize> {
    let until = Instant::now() + wait;
    let mut stuck = Vec::new();
    for (index, thread) in threads {
        while !thread.is_finished() && Instant::now() < until {
            std::thread::sleep(JOIN_POLL);
        }
        if thread.is_finished() {
            let _joined = thread.join();
        } else {
            stuck.push(index);
        }
    }
    stuck
}

/// Checks the microphones `ids` (endpoint IDs): one answer each, in order.
/// `witnesses`: microphones the APO is known to run on, opened beside them
/// so that a reader shows the APO loads in the engine, never judged nor
/// waited for. `listed`: the capture microphones Windows lists, by ID,
/// with whether each is active, or why they could not be listed. Each
/// active one is opened by `open` and held on a thread of its own while
/// `section` is read every `timing.poll`, at a time of `now_ms` (the
/// ring's clock), until all of `ids` are decided or `timing.give_up`.
/// Returns within `timing.give_up` plus `timing.join_wait` whatever the
/// microphones do.
pub fn run<M: Held + 'static>(
    ids: &[String],
    witnesses: &[String],
    listed: Result<Vec<(String, bool)>, String>,
    open: &Opener<M>,
    section: &mut dyn FnMut(u64) -> Section,
    now_ms: &dyn Fn() -> u64,
    timing: &Timing,
) -> Vec<Check> {
    let mut watch = Watch::new(ids.iter().map(|id| endpoint_key(id)).collect());
    let listed = match listed {
        Ok(listed) => listed,
        Err(error) => {
            for index in 0..ids.len() {
                watch.skip(index, &format!("microphones not listed: {error}"));
            }
            return watch.finish();
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (tell, told) = mpsc::channel();
    let mut threads = Vec::new();
    // A witness's index is past the microphones checked: the watch ignores
    // what is told of it.
    for (index, id) in ids.iter().chain(witnesses).enumerate() {
        let active = listed
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(id))
            .map(|(_, active)| *active);
        match active {
            None => {
                watch.skip(index, "not listed by Windows");
                continue;
            }
            Some(false) => {
                watch.skip(index, "not active in Windows");
                continue;
            }
            Some(true) => {}
        }
        let (id, open, stop, tell) = (
            id.clone(),
            Arc::clone(open),
            Arc::clone(&stop),
            tell.clone(),
        );
        let timing = *timing;
        match std::thread::Builder::new()
            .name("lc-mic-setup-check".into())
            .spawn(move || hold(index, &id, &open, &stop, &tell, &timing))
        {
            Ok(thread) => threads.push((index, thread)),
            Err(error) => watch.open_failed(index, &error.to_string()),
        }
    }
    drop(tell);

    let until = Instant::now() + timing.give_up;
    while !watch.done() && Instant::now() < until {
        while let Ok(told) = told.try_recv() {
            match told {
                Told::Opened(index) => watch.opened(index, now_ms()),
                Told::Failed(index, why) => watch.open_failed(index, &why),
            }
        }
        let now = now_ms();
        match section(now) {
            Section::Missing => watch.no_section(now),
            Section::Unreadable(why) => watch.section_failed(&why),
            Section::Readers(live) => watch.readers(now, live),
        }
        std::thread::sleep(timing.poll);
    }
    stop.store(true, Ordering::Release);
    for index in join_by(threads, timing.join_wait) {
        watch.stuck(index);
    }
    watch.finish()
}
