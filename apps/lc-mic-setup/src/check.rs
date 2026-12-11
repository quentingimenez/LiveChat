//! The check after an installation, as pure data ([`Watch`]): the helper
//! opens each microphone it has just equipped (that makes Windows build the
//! microphone's capture chain) and watches the APO's shared section for a
//! reader of it. Windows runs no effect at all on some microphones (a
//! driver without signal processing modes, as Steam Streaming Microphone):
//! the APO is in their effect list and never loads.
//!
//! A microphone is refused only when it was open for a whole [`WAIT_MS`] and
//! no reader of it showed up. One that could not be opened (unplugged,
//! disabled, kept by Windows' privacy settings or another application), or
//! that the helper could not watch (the section closed to it), is
//! unchecked: nothing proves Windows refuses it.

/// How long, in milliseconds, an open microphone has to show a reader of
/// the APO. Windows starts the APO as the stream starts: the reader shows
/// within a few tens of milliseconds.
pub const WAIT_MS: u64 = 3_000;

/// What became of a microphone the installation was checked on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// A reader of the APO ran on it.
    Runs,
    /// It was open a whole [`WAIT_MS`] and no reader of the APO ran on it.
    Refused,
    /// It could not be checked: why, for the log.
    Unchecked(String),
}

/// The microphones being checked, by index, each known by its
/// `lc_mic_ring::endpoint_key`.
#[derive(Debug)]
pub struct Watch {
    keys: Vec<u64>,
    /// When each was opened (the ring's clock, in milliseconds).
    opened: Vec<Option<u64>>,
    decided: Vec<Option<Check>>,
}

impl Watch {
    pub fn new(keys: Vec<u64>) -> Watch {
        let count = keys.len();
        Watch {
            keys,
            opened: vec![None; count],
            decided: vec![None; count],
        }
    }

    fn decide(&mut self, index: usize, check: Check) {
        if let Some(slot @ None) = self.decided.get_mut(index) {
            *slot = Some(check);
        }
    }

    /// Microphone `index` is not opened (`why`: unplugged, disabled…).
    pub fn skip(&mut self, index: usize, why: &str) {
        self.decide(index, Check::Unchecked(why.to_owned()));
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
        self.decide(index, Check::Unchecked(format!("not opened: {why}")));
    }

    /// The section cannot be read (closed to the helper, another layout):
    /// the microphones not seen yet stay unchecked.
    pub fn section_failed(&mut self, why: &str) {
        for index in 0..self.keys.len() {
            self.decide(index, Check::Unchecked(format!("section: {why}")));
        }
    }

    /// The section at `now_ms`: `live`, the endpoint keys of its live
    /// readers. A microphone read runs; one open a whole [`WAIT_MS`] by now
    /// without a reader is refused.
    pub fn readers(&mut self, now_ms: u64, live: impl IntoIterator<Item = u64>) {
        let live: Vec<u64> = live.into_iter().collect();
        let checks: Vec<(usize, Check)> = self
            .keys
            .iter()
            .zip(&self.opened)
            .enumerate()
            .filter_map(|(index, (key, opened))| {
                if live.contains(key) {
                    Some((index, Check::Runs))
                } else if opened.is_some_and(|at| now_ms > at.saturating_add(WAIT_MS)) {
                    Some((index, Check::Refused))
                } else {
                    None
                }
            })
            .collect();
        for (index, check) in checks {
            self.decide(index, check);
        }
    }

    /// Every microphone is decided.
    pub fn done(&self) -> bool {
        self.decided.iter().all(Option::is_some)
    }

    /// One answer per microphone, in order; one still undecided (the
    /// helper gave up waiting) is unchecked.
    pub fn finish(self) -> Vec<Check> {
        self.decided
            .into_iter()
            .map(|check| check.unwrap_or_else(|| Check::Unchecked("no answer in time".to_owned())))
            .collect()
    }
}
