//! When the mixing thread opens and closes the microphone ring and the
//! headphones, apart from the OS calls that open them ([`Devices`]), so the
//! policy runs in the Linux tests with fake devices:
//!
//! - the ring is open only while a sound needs it, and left to the
//!   microphone section's test chime while it plays;
//! - a device that is missing, fails to open or breaks is tried again at
//!   most once every [`RETRY_MS`]; one that opened is reopened at once when
//!   the next sound needs it, and a new output choice is tried at once;
//! - a chosen output that is gone falls back to the default one;
//! - the headphones stay open [`MONITOR_LINGER_MS`] after the last sound, so
//!   the next one starts without the opening delay.

use lc_audio::engine::MonitorSink;
use lc_mic_ring::View;

/// Least time between a failure to open (or a broken stream) and the next
/// attempt.
pub const RETRY_MS: u64 = 1_000;
/// The headphones stay open this long after the last sound.
pub const MONITOR_LINGER_MS: u64 = 30_000;
/// Sound queued in the headphones.
pub const MONITOR_LATENCY_MS: u32 = 20;

/// Why a device did not open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// Not there: no application has the microphone open (the APO has not
    /// created its section), or the output is unplugged.
    NotFound,
    Failed(String),
}

/// The headphones' stream.
pub trait Sink: MonitorSink {
    /// The stream broke (device unplugged…): it is closed and opened again.
    fn failed(&self) -> bool;
}

/// What opens the devices: the APO's section and WASAPI on Windows.
pub trait Devices {
    type Link;
    type Sink: Sink;
    fn open_link(&mut self) -> Result<Self::Link, OpenError>;
    fn view(link: &Self::Link) -> View<'_>;
    /// `output`: an endpoint id, `None` for the default output.
    fn open_sink(&mut self, output: Option<&str>) -> Result<Self::Sink, OpenError>;
    /// The microphone section's test chime is producing into the ring.
    fn chime_playing(&self) -> bool;
}

struct OpenSink<S> {
    sink: S,
    /// The output asked for (the default one may stand in for it).
    output: Option<String>,
}

/// The devices open now, and when they were last tried.
pub struct Opened<D: Devices> {
    devices: D,
    // Dropped before `link`, as the caller drops COM after both.
    sink: Option<OpenSink<D::Sink>>,
    link: Option<D::Link>,
    monitor_wanted: bool,
    monitor_seen_ms: u64,
    link_failed_at: Option<u64>,
    /// When the headphones last failed, and on which output choice.
    sink_failed: Option<(u64, Option<String>)>,
}

fn may_retry(failed_at: Option<u64>, now_ms: u64) -> bool {
    failed_at.is_none_or(|at| now_ms.saturating_sub(at) >= RETRY_MS)
}

impl<D: Devices> Opened<D> {
    pub fn new(devices: D) -> Opened<D> {
        Opened {
            devices,
            sink: None,
            link: None,
            monitor_wanted: false,
            monitor_seen_ms: 0,
            link_failed_at: None,
            sink_failed: None,
        }
    }

    /// See [`super::engine::Io::prepare`].
    pub fn prepare(&mut self, now_ms: u64, mic: bool, monitor: Option<Option<&str>>) {
        if mic && !self.devices.chime_playing() {
            self.open_link(now_ms);
        } else {
            self.link = None;
        }
        self.monitor_wanted = monitor.is_some();
        match monitor {
            Some(output) => {
                self.monitor_seen_ms = now_ms;
                self.open_sink(now_ms, output);
            }
            None => {
                if now_ms.saturating_sub(self.monitor_seen_ms) >= MONITOR_LINGER_MS {
                    self.sink = None;
                }
            }
        }
    }

    /// See [`super::engine::Io::io`]: the headphones only while wanted and
    /// working.
    pub fn io(&mut self) -> (Option<View<'_>>, Option<&mut dyn MonitorSink>) {
        let monitor = if self.monitor_wanted {
            self.sink
                .as_mut()
                .filter(|open| !open.sink.failed())
                .map(|open| &mut open.sink as &mut dyn MonitorSink)
        } else {
            None
        };
        (self.link.as_ref().map(D::view), monitor)
    }

    fn open_link(&mut self, now_ms: u64) {
        if self.link.is_some() || !may_retry(self.link_failed_at, now_ms) {
            return;
        }
        match self.devices.open_link() {
            Ok(link) => {
                self.link = Some(link);
                self.link_failed_at = None;
            }
            Err(error) => {
                self.link_failed_at = Some(now_ms);
                // NotFound: no application has the microphone open, the
                // sound goes to the headphones only.
                if let OpenError::Failed(error) = error {
                    tracing::debug!(%error, "section du micro inaccessible");
                }
            }
        }
    }

    fn open_sink(&mut self, now_ms: u64, output: Option<&str>) {
        if let Some(open) = &self.sink {
            if open.output.as_deref() != output {
                self.sink = None;
            } else if open.sink.failed() {
                self.sink = None;
                self.sink_failed = Some((now_ms, output.map(str::to_owned)));
            }
        }
        // A new choice is tried at once.
        let failed_at = self
            .sink_failed
            .as_ref()
            .filter(|(_, failed)| failed.as_deref() == output)
            .map(|(at, _)| *at);
        if self.sink.is_some() || !may_retry(failed_at, now_ms) {
            return;
        }
        let opened = match self.devices.open_sink(output) {
            Err(OpenError::NotFound) if output.is_some() => self.devices.open_sink(None),
            opened => opened,
        };
        match opened {
            Ok(sink) => {
                self.sink = Some(OpenSink {
                    sink,
                    output: output.map(str::to_owned),
                });
                self.sink_failed = None;
            }
            Err(error) => {
                self.sink_failed = Some((now_ms, output.map(str::to_owned)));
                tracing::debug!(?error, "sortie de la soundboard indisponible");
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use lc_mic_ring::OwnedRing;

    use super::*;

    const CHOSEN: &str = "{0.0.0.00000000}.{headphones}";
    const OTHER: &str = "{0.0.0.00000000}.{speakers}";

    #[derive(Default)]
    struct Log {
        links: u32,
        sinks: Vec<Option<String>>,
    }

    struct FakeDevices {
        ring_there: bool,
        default_there: bool,
        outputs: Vec<&'static str>,
        chime: Arc<AtomicBool>,
        log: Arc<Mutex<Log>>,
        last_failed: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    }

    struct FakeSink {
        failed: Arc<AtomicBool>,
    }

    impl MonitorSink for FakeSink {
        fn format(&self) -> (u32, usize) {
            (48_000, 2)
        }
        fn writable(&mut self) -> usize {
            0
        }
        fn write(&mut self, _interleaved: &[f32]) {}
    }

    impl Sink for FakeSink {
        fn failed(&self) -> bool {
            self.failed.load(Ordering::Relaxed)
        }
    }

    impl Devices for FakeDevices {
        type Link = OwnedRing;
        type Sink = FakeSink;

        fn open_link(&mut self) -> Result<OwnedRing, OpenError> {
            self.log.lock().unwrap().links += 1;
            if self.ring_there {
                Ok(OwnedRing::new())
            } else {
                Err(OpenError::NotFound)
            }
        }

        fn view(link: &OwnedRing) -> View<'_> {
            link.view()
        }

        fn open_sink(&mut self, output: Option<&str>) -> Result<FakeSink, OpenError> {
            self.log
                .lock()
                .unwrap()
                .sinks
                .push(output.map(str::to_owned));
            let there = match output {
                Some(id) => self.outputs.contains(&id),
                None => self.default_there,
            };
            if !there {
                return Err(OpenError::NotFound);
            }
            let failed = Arc::new(AtomicBool::new(false));
            *self.last_failed.lock().unwrap() = Some(Arc::clone(&failed));
            Ok(FakeSink { failed })
        }

        fn chime_playing(&self) -> bool {
            self.chime.load(Ordering::Relaxed)
        }
    }

    struct Rig {
        opened: Opened<FakeDevices>,
        chime: Arc<AtomicBool>,
        log: Arc<Mutex<Log>>,
        last_failed: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    }

    impl Rig {
        fn new(ring_there: bool) -> Rig {
            let chime = Arc::new(AtomicBool::new(false));
            let log = Arc::new(Mutex::new(Log::default()));
            let last_failed = Arc::new(Mutex::new(None));
            let devices = FakeDevices {
                ring_there,
                default_there: true,
                outputs: vec![CHOSEN, OTHER],
                chime: Arc::clone(&chime),
                log: Arc::clone(&log),
                last_failed: Arc::clone(&last_failed),
            };
            Rig {
                opened: Opened::new(devices),
                chime,
                log,
                last_failed,
            }
        }

        fn ring(&mut self) -> bool {
            self.opened.io().0.is_some()
        }

        fn headphones(&mut self) -> bool {
            self.opened.io().1.is_some()
        }

        fn links(&self) -> u32 {
            self.log.lock().unwrap().links
        }

        fn sinks(&self) -> Vec<Option<String>> {
            self.log.lock().unwrap().sinks.clone()
        }

        fn break_sink(&self) {
            let failed = self.last_failed.lock().unwrap();
            failed.as_ref().unwrap().store(true, Ordering::Relaxed);
        }
    }

    fn some(id: &str) -> Option<String> {
        Some(id.to_owned())
    }

    #[test]
    fn the_ring_is_open_while_a_sound_needs_it() {
        let mut rig = Rig::new(true);
        rig.opened.prepare(10, false, None);
        assert!(!rig.ring());
        assert_eq!(rig.links(), 0, "nothing opened while idle");
        rig.opened.prepare(20, true, None);
        assert!(rig.ring());
        rig.opened.prepare(30, true, None);
        assert_eq!(rig.links(), 1, "kept open, not reopened");
        rig.opened.prepare(40, false, None);
        assert!(!rig.ring(), "closed once idle");
        rig.opened.prepare(50, true, None);
        assert!(rig.ring(), "the next sound gets it at once");
        assert_eq!(rig.links(), 2);
    }

    #[test]
    fn a_missing_ring_is_tried_again_once_a_second() {
        let mut rig = Rig::new(false);
        rig.opened.prepare(100, true, None);
        assert!(!rig.ring());
        assert_eq!(rig.links(), 1);
        rig.opened.prepare(100 + RETRY_MS - 1, true, None);
        assert_eq!(rig.links(), 1, "too soon");
        rig.opened.prepare(100 + RETRY_MS, true, None);
        assert_eq!(rig.links(), 2);
        rig.opened.devices.ring_there = true;
        rig.opened.prepare(100 + 2 * RETRY_MS - 1, true, None);
        assert!(!rig.ring(), "a second from the last failure");
        rig.opened.prepare(100 + 2 * RETRY_MS, true, None);
        assert!(rig.ring(), "the section appeared");
        rig.opened.prepare(100 + 2 * RETRY_MS + 10, false, None);
        rig.opened.prepare(100 + 2 * RETRY_MS + 20, true, None);
        assert!(rig.ring(), "the failures are forgotten once open");
    }

    #[test]
    fn the_test_chime_keeps_the_ring_to_itself() {
        let mut rig = Rig::new(true);
        rig.opened.prepare(10, true, None);
        assert!(rig.ring());
        rig.chime.store(true, Ordering::Relaxed);
        rig.opened.prepare(20, true, Some(None));
        assert!(!rig.ring(), "left to the chime");
        assert!(rig.headphones(), "the sound stays in the headphones");
        rig.opened.prepare(2_000, true, Some(None));
        assert_eq!(rig.links(), 1, "not reopened under the chime");
        rig.chime.store(false, Ordering::Relaxed);
        rig.opened.prepare(2_010, true, Some(None));
        assert!(rig.ring());
    }

    #[test]
    fn the_headphones_open_on_the_chosen_output_or_else_the_default() {
        let mut rig = Rig::new(true);
        rig.opened.prepare(0, false, Some(Some(CHOSEN)));
        assert!(rig.headphones());
        assert_eq!(rig.sinks(), [some(CHOSEN)]);

        let mut rig = Rig::new(true);
        rig.opened
            .prepare(0, false, Some(Some("{0.0.0.00000000}.{unplugged}")));
        assert!(rig.headphones(), "the default output stands in");
        assert_eq!(rig.sinks(), [some("{0.0.0.00000000}.{unplugged}"), None]);
        rig.opened
            .prepare(10, false, Some(Some("{0.0.0.00000000}.{unplugged}")));
        assert_eq!(rig.sinks().len(), 2, "kept while the choice stays");
    }

    #[test]
    fn no_output_at_all_is_tried_again_once_a_second() {
        let mut rig = Rig::new(true);
        rig.opened.devices.default_there = false;
        rig.opened.prepare(10, false, Some(None));
        assert!(!rig.headphones());
        rig.opened.prepare(10 + RETRY_MS - 1, false, Some(None));
        assert_eq!(rig.sinks(), [None], "too soon");
        rig.opened.devices.default_there = true;
        rig.opened.prepare(10 + RETRY_MS, false, Some(None));
        assert!(rig.headphones());
        assert_eq!(rig.sinks(), [None, None]);
    }

    #[test]
    fn another_output_reopens_the_headphones_on_it_at_once() {
        let mut rig = Rig::new(true);
        rig.opened.devices.default_there = false;
        rig.opened.prepare(0, false, Some(None));
        assert!(!rig.headphones(), "no default output");
        rig.opened.prepare(10, false, Some(Some(CHOSEN)));
        assert!(rig.headphones(), "a new choice does not wait");
        rig.opened.prepare(20, false, Some(Some(OTHER)));
        assert_eq!(rig.sinks(), [None, some(CHOSEN), some(OTHER)]);
        assert!(rig.headphones());
    }

    #[test]
    fn broken_headphones_are_set_aside_then_reopened() {
        let mut rig = Rig::new(true);
        rig.opened.prepare(0, false, Some(None));
        assert!(rig.headphones());
        rig.break_sink();
        assert!(!rig.headphones(), "a broken stream gets nothing");
        rig.opened.prepare(10, false, Some(None));
        rig.opened.prepare(10 + RETRY_MS - 1, false, Some(None));
        assert!(!rig.headphones(), "too soon to reopen");
        assert_eq!(rig.sinks().len(), 1);
        rig.opened.prepare(10 + RETRY_MS, false, Some(None));
        assert!(rig.headphones(), "reopened");
        assert_eq!(rig.sinks().len(), 2);
    }

    #[test]
    fn the_headphones_stay_open_a_while_after_the_last_sound() {
        let mut rig = Rig::new(true);
        rig.opened.prepare(1_000, false, Some(None));
        rig.opened.prepare(1_010, false, None);
        assert!(!rig.headphones(), "nothing to play: not handed out");
        rig.opened
            .prepare(1_000 + MONITOR_LINGER_MS - 1, false, None);
        rig.opened
            .prepare(1_000 + MONITOR_LINGER_MS - 1, false, Some(None));
        assert_eq!(rig.sinks().len(), 1, "still open for the next sound");
        assert!(rig.headphones());

        let seen = 1_000 + MONITOR_LINGER_MS - 1;
        rig.opened.prepare(seen + MONITOR_LINGER_MS, false, None);
        rig.opened
            .prepare(seen + MONITOR_LINGER_MS, false, Some(None));
        assert_eq!(rig.sinks().len(), 2, "closed, then opened again");
    }
}
