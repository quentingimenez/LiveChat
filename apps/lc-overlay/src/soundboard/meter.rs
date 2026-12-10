//! The level meter of the settings: while the settings page keeps renewing
//! it (a lease of [`METER_LEASE_MS`], renewed by `soundboard_meter_start`
//! and by every `soundboard_levels_get`), the overlay holds the microphone
//! open (a capture stream it empties every [`DRAIN_PERIOD`], reading
//! nothing of it) so that the APO's tap carries the user's voice to the
//! voice thread while the board shows the levels.
//!
//! - [`MeterSession`] (pure): when the lease was last taken or renewed.
//! - [`Meter`]: the session and the thread that holds the stream. Only one
//!   meter at a time: a second start renews the lease and keeps the stream
//!   open, unless the APO went off meanwhile (the stream then closes). The
//!   stream closes on `soundboard_meter_stop`, when the lease runs out and
//!   at shutdown; nothing else opens the microphone.
//! - [`Levels`]: what `soundboard_levels_get` gives.

use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;

use super::engine::mic_gain_db;
use super::mic_setup::MicSetupView;
use crate::config::SoundboardSettings;

/// How long a meter runs without being renewed (ms): a page that stopped
/// polling (closed, hidden, crashed) never leaves the microphone open longer.
pub const METER_LEASE_MS: u64 = 2_000;
/// How often the stream is emptied.
pub const DRAIN_PERIOD: Duration = Duration::from_millis(20);

/// One run of the meter, by the clock of its [`Meter`] (ms).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MeterSession {
    /// When the lease was last taken or renewed.
    renewed_ms: Option<u64>,
}

impl MeterSession {
    /// Starts the run at `now_ms`, or renews its lease.
    pub fn start(&mut self, now_ms: u64) {
        self.renewed_ms = Some(now_ms);
    }

    /// Renews the lease of a running meter at `now_ms`; a stopped or
    /// expired one stays so (`false`).
    pub fn renew(&mut self, now_ms: u64) -> bool {
        if !self.running(now_ms) {
            return false;
        }
        self.renewed_ms = self.renewed_ms.map(|renewed| renewed.max(now_ms));
        true
    }

    /// Ends the run (again: no effect).
    pub fn stop(&mut self) {
        self.renewed_ms = None;
    }

    /// A run was started and not stopped (expired or not).
    pub fn started(&self) -> bool {
        self.renewed_ms.is_some()
    }

    /// [`METER_LEASE_MS`] went by at `now_ms` since the last start or
    /// renewal (a stopped run never expires).
    pub fn expired(&self, now_ms: u64) -> bool {
        self.renewed_ms
            .is_some_and(|renewed| now_ms.saturating_sub(renewed) >= METER_LEASE_MS)
    }

    /// Started and not expired at `now_ms`.
    pub fn running(&self, now_ms: u64) -> bool {
        self.started() && !self.expired(now_ms)
    }
}

/// What became of the voice at `soundboard_meter_start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterVoice {
    /// The microphone is open: the voice reaches the meter.
    Ok,
    /// No LiveChat APO on a microphone (or not on Windows): no voice level.
    ApoMissing,
    /// The APO is there but off (kill switch) or needs a repair: its tap
    /// carries no voice, so the microphone is not opened.
    ApoDisabled,
    /// The APO's microphone would not open, or none of the equipped ones is
    /// plugged in and enabled in Windows.
    MicFailed,
    /// The board is hidden or minimised: nothing runs nor opens. Not a
    /// failure: the page starts the meter again when the board shows.
    OffScreen,
}

/// `soundboard_meter_start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeterStart {
    pub voice: MeterVoice,
}

/// `soundboard_levels_get`: the levels now (dBFS, `None`: silence or
/// nothing measured), the voice's learned loudness and the gain the
/// sounds get in the microphone (dB, `None`: muted).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Levels {
    pub running: bool,
    pub voice_db: Option<f32>,
    pub sound_db: Option<f32>,
    pub voice_lufs: Option<f32>,
    pub mic_gain_db: Option<f32>,
}

impl Levels {
    /// The levels for `settings`, the sounds reaching the microphone at
    /// `sound_lufs`.
    pub fn new(
        running: bool,
        voice_db: Option<f32>,
        sound_db: Option<f32>,
        settings: &SoundboardSettings,
        sound_lufs: f32,
    ) -> Levels {
        Levels {
            running,
            voice_db,
            sound_db,
            voice_lufs: settings.voice_lufs,
            mic_gain_db: mic_gain_db(settings, sound_lufs),
        }
    }
}

/// The microphone the meter opens: the one « Suivre ma voix » listens to
/// ([`MicSetupView::voice_endpoint`]), when the APO runs (off by its kill
/// switch or needing a repair, its tap carries no voice: the microphone
/// would be opened for nothing). Equipped microphones all unplugged or
/// disabled in Windows cannot be opened.
pub fn voice_endpoint(view: &MicSetupView) -> Result<&str, MeterVoice> {
    if !view.devices.iter().any(|device| device.equipped) {
        return Err(MeterVoice::ApoMissing);
    }
    if view.disabled || view.needs_repair {
        return Err(MeterVoice::ApoDisabled);
    }
    view.voice_endpoint.as_deref().ok_or(MeterVoice::MicFailed)
}

/// A capture stream the meter empties.
pub trait Drain {
    /// Throws away what was captured since the last call.
    fn drain(&mut self);
}

#[cfg(windows)]
impl Drain for lc_win_audio::capture::CaptureStream {
    fn drain(&mut self) {
        lc_win_audio::capture::CaptureStream::drain(self);
    }
}

/// No stream (the meter without a microphone).
impl Drain for std::convert::Infallible {
    fn drain(&mut self) {}
}

/// The meter's clock (ms, monotonic).
pub(super) type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

struct Run {
    session: MeterSession,
    /// A thread holds the stream open.
    capturing: bool,
    /// The holding thread is to close the stream, the run going on (the
    /// APO went off).
    release: bool,
}

struct Shared {
    run: Mutex<Run>,
    wake: Condvar,
    clock: Clock,
}

impl Shared {
    fn now_ms(&self) -> u64 {
        (self.clock)()
    }

    fn run(&self) -> MutexGuard<'_, Run> {
        self.run.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The meter: its session and the thread that holds the microphone.
pub struct Meter {
    shared: Arc<Shared>,
    /// Held for a whole start or stop: one at a time.
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Default for Meter {
    fn default() -> Meter {
        Meter::new()
    }
}

impl Meter {
    pub fn new() -> Meter {
        let origin = Instant::now();
        Meter::with_clock(Arc::new(move || {
            u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)
        }))
    }

    pub(super) fn with_clock(clock: Clock) -> Meter {
        Meter {
            shared: Arc::new(Shared {
                run: Mutex::new(Run {
                    session: MeterSession::default(),
                    capturing: false,
                    release: false,
                }),
                wake: Condvar::new(),
                clock,
            }),
            thread: Mutex::new(None),
        }
    }

    fn thread(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.thread.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A run is going on.
    pub fn running(&self) -> bool {
        let now = self.shared.now_ms();
        self.shared.run().session.running(now)
    }

    /// Renews the lease of a running meter (`soundboard_levels_get`); a
    /// stopped or expired one stays so (`false`).
    pub fn renew(&self) -> bool {
        let now = self.shared.now_ms();
        self.shared.run().session.renew(now)
    }

    /// Starts the meter, or renews its lease. `off` is the voice's status
    /// read just before (`Some`: the APO is missing or off): a stream still
    /// open closes and the meter runs on for the sounds alone. Without a
    /// stream open, `open` (on the meter's thread) opens the voice's
    /// microphone; the sounds' level is measured either way. `open` must not
    /// wait on anything slow (the helper runs before): the lock held
    /// meanwhile blocks [`Meter::stop`] and the app's shutdown.
    pub fn start<S, F>(&self, off: Option<MeterVoice>, open: F) -> MeterVoice
    where
        S: Drain,
        F: FnOnce() -> Result<S, MeterVoice> + Send + 'static,
    {
        let mut thread = self.thread();
        {
            let mut run = self.shared.run();
            let now = self.shared.now_ms();
            run.session.start(now);
            if run.capturing {
                let Some(voice) = off else {
                    return MeterVoice::Ok;
                };
                // The APO went off: the stream closes, the run goes on.
                run.release = true;
                drop(run);
                self.shared.wake.notify_all();
                if let Some(holding) = thread.take() {
                    let _joined = holding.join();
                }
                return voice;
            }
        }
        // A thread that saw the lease run out is on its way out.
        if let Some(ended) = thread.take() {
            let _joined = ended.join();
        }
        if let Some(voice) = off {
            // Nothing to open.
            return voice;
        }
        let (opened, outcome) = mpsc::sync_channel(1);
        let shared = Arc::clone(&self.shared);
        let spawned = std::thread::Builder::new()
            .name("soundboard-meter".into())
            .spawn(move || hold(&shared, open, &opened));
        let handle = match spawned {
            Ok(handle) => handle,
            Err(error) => {
                tracing::warn!(%error, "fil du vu-mètre impossible");
                return MeterVoice::MicFailed;
            }
        };
        match outcome.recv() {
            Ok(Ok(())) => {
                *thread = Some(handle);
                MeterVoice::Ok
            }
            Ok(Err(voice)) => {
                let _joined = handle.join();
                voice
            }
            Err(_) => {
                let _joined = handle.join();
                MeterVoice::MicFailed
            }
        }
    }

    /// Ends the run without waiting for its thread: the stream closes on
    /// the thread's next wake, within [`DRAIN_PERIOD`]. For a caller that
    /// must not block (a poll on the main thread); a later start or stop
    /// joins the thread on its way out.
    pub fn end(&self) {
        self.shared.run().session.stop();
        self.shared.wake.notify_all();
    }

    /// Ends the run and closes the microphone (again: no effect).
    pub fn stop(&self) {
        let mut thread = self.thread();
        self.shared.run().session.stop();
        self.shared.wake.notify_all();
        if let Some(handle) = thread.take() {
            let _joined = handle.join();
        }
    }
}

/// The meter's thread: opens the stream, then empties it every
/// [`DRAIN_PERIOD`] until the run ends; the stream closes when it returns.
fn hold<S: Drain>(
    shared: &Shared,
    open: impl FnOnce() -> Result<S, MeterVoice>,
    opened: &mpsc::SyncSender<Result<(), MeterVoice>>,
) {
    let mut stream = match open() {
        Ok(stream) => stream,
        Err(voice) => {
            let _sent = opened.send(Err(voice));
            return;
        }
    };
    {
        let mut run = shared.run();
        run.capturing = true;
        run.release = false;
    }
    let _sent = opened.send(Ok(()));
    loop {
        {
            let mut run = shared.run();
            if run.release {
                // The run goes on without the microphone.
                run.release = false;
                run.capturing = false;
                break;
            }
            if !run.session.running(shared.now_ms()) {
                run.session.stop();
                run.capturing = false;
                break;
            }
            let _woken = shared
                .wake
                .wait_timeout(run, DRAIN_PERIOD)
                .unwrap_or_else(PoisonError::into_inner);
        }
        stream.drain();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::config::MicLevelMode;
    use crate::soundboard::mic_setup::MicDevice;

    #[test]
    fn a_meter_lease_ends_2_s_after_the_last_start_or_renewal() {
        assert_eq!(METER_LEASE_MS, 2_000);
        let mut session = MeterSession::default();
        assert!(!session.started() && !session.expired(u64::MAX));
        session.start(1_000);
        assert!(session.running(1_000));
        assert!(!session.expired(2_999), "expired at 1 999 ms");
        assert!(session.running(2_999));
        assert!(session.expired(3_000), "still running at 2 000 ms");
        assert!(!session.running(3_000));
        // A clock behind the start is not past the lease.
        assert!(!session.expired(0));
        // A renewal moves the end of the lease to 2 000 ms after it.
        let mut session = MeterSession::default();
        session.start(1_000);
        assert!(session.renew(2_500));
        assert!(
            !session.expired(4_499),
            "expired 1 999 ms after the renewal"
        );
        assert!(session.expired(4_500), "running 2 000 ms after the renewal");
        // So does a second start.
        session.start(10_000);
        assert!(session.running(11_999));
        assert!(session.expired(12_000));
    }

    #[test]
    fn a_renewal_by_a_clock_behind_never_shortens_the_lease() {
        let mut session = MeterSession::default();
        session.start(1_000);
        assert!(session.renew(500), "still running");
        assert!(!session.expired(2_999), "the lease moved back");
        assert!(session.expired(3_000));
    }

    #[test]
    fn renewing_never_starts_a_stopped_or_expired_meter() {
        let mut session = MeterSession::default();
        assert!(!session.renew(5), "a meter never started");
        assert!(!session.started());
        session.start(0);
        assert!(!session.renew(METER_LEASE_MS), "a lease that ran out");
        assert!(session.expired(METER_LEASE_MS));
        assert!(session.expired(METER_LEASE_MS + 1));
        session.start(10_000);
        session.stop();
        assert!(!session.renew(10_001), "a stopped meter");
        assert_eq!(session, MeterSession::default());
    }

    #[test]
    fn stopping_a_meter_session_twice_is_stopping_it_once() {
        let mut session = MeterSession::default();
        session.start(5);
        session.stop();
        assert_eq!(session, MeterSession::default());
        session.stop();
        assert_eq!(session, MeterSession::default());
        assert!(!session.running(5) && !session.expired(5 + METER_LEASE_MS));
    }

    #[test]
    fn the_meter_levels_are_camel_case_with_null() {
        let silent = Levels {
            running: false,
            voice_db: None,
            sound_db: None,
            voice_lufs: None,
            mic_gain_db: None,
        };
        assert_eq!(
            serde_json::to_value(silent).unwrap(),
            json!({
                "running": false,
                "voiceDb": null,
                "soundDb": null,
                "voiceLufs": null,
                "micGainDb": null,
            })
        );
        let live = Levels {
            running: true,
            voice_db: Some(-20.5),
            sound_db: Some(-30.0),
            voice_lufs: Some(-24.0),
            mic_gain_db: Some(3.5),
        };
        assert_eq!(
            serde_json::to_value(live).unwrap(),
            json!({
                "running": true,
                "voiceDb": -20.5,
                "soundDb": -30.0,
                "voiceLufs": -24.0,
                "micGainDb": 3.5,
            })
        );
        assert_eq!(
            serde_json::to_value(MeterStart {
                voice: MeterVoice::ApoMissing
            })
            .unwrap(),
            json!({ "voice": "apo_missing" })
        );
        let voices: Vec<_> = [
            MeterVoice::Ok,
            MeterVoice::ApoMissing,
            MeterVoice::ApoDisabled,
            MeterVoice::MicFailed,
            MeterVoice::OffScreen,
        ]
        .into_iter()
        .map(|voice| serde_json::to_value(voice).unwrap())
        .collect();
        assert_eq!(
            voices,
            [
                json!("ok"),
                json!("apo_missing"),
                json!("apo_disabled"),
                json!("mic_failed"),
                json!("off_screen")
            ]
        );
    }

    #[test]
    fn the_meter_levels_give_the_gain_applied_or_null_when_muted() {
        let voice = SoundboardSettings {
            mic_mode: MicLevelMode::Voice,
            voice_lufs: Some(-24.0),
            mic_offset_db: -3,
            ..SoundboardSettings::default()
        };
        let levels = Levels::new(true, Some(-18.0), None, &voice, -20.0);
        assert_eq!(levels.voice_lufs, Some(-24.0));
        assert_eq!(levels.mic_gain_db, Some(-7.0));
        assert_eq!(
            (levels.running, levels.voice_db, levels.sound_db),
            (true, Some(-18.0), None)
        );
        let muted = SoundboardSettings {
            mic_mode: MicLevelMode::Fixed,
            mic_gain_db: None,
            voice_lufs: Some(-24.0),
            ..SoundboardSettings::default()
        };
        let levels = Levels::new(false, None, Some(-12.0), &muted, -20.0);
        assert_eq!(levels.mic_gain_db, None);
        assert_eq!(levels.voice_lufs, Some(-24.0));
        assert_eq!(levels.sound_db, Some(-12.0));
        assert!(!levels.running);
    }

    #[test]
    fn the_meter_opens_the_apo_microphone_or_says_it_is_missing() {
        let mic = |id: &str, unplugged: bool| MicDevice {
            id: id.to_owned(),
            name: id.to_owned(),
            default: false,
            equipped: true,
            lost: false,
            unplugged,
            disabled: false,
        };
        // The microphone the voice is heard on, not the first equipped.
        let view = MicSetupView {
            devices: vec![
                mic("{0.0.1.00000000}.{first}", false),
                mic("{0.0.1.00000000}.{mic}", false),
            ],
            voice_endpoint: Some("{0.0.1.00000000}.{mic}".to_owned()),
            ..MicSetupView::default()
        };
        assert_eq!(voice_endpoint(&view), Ok("{0.0.1.00000000}.{mic}"));
        // Equipped, but none can be heard (unplugged): nothing to open.
        let away = MicSetupView {
            devices: vec![mic("{0.0.1.00000000}.{gone}", true)],
            ..MicSetupView::default()
        };
        assert_eq!(voice_endpoint(&away), Err(MeterVoice::MicFailed));
        assert_eq!(
            voice_endpoint(&MicSetupView::default()),
            Err(MeterVoice::ApoMissing)
        );
        // Off or broken: its tap carries no voice, the microphone stays shut.
        let off = MicSetupView {
            disabled: true,
            ..view.clone()
        };
        assert_eq!(voice_endpoint(&off), Err(MeterVoice::ApoDisabled));
        let broken = MicSetupView {
            needs_repair: true,
            ..view
        };
        assert_eq!(voice_endpoint(&broken), Err(MeterVoice::ApoDisabled));
        // Without an endpoint, missing says more than disabled.
        let gone = MicSetupView {
            disabled: true,
            ..MicSetupView::default()
        };
        assert_eq!(voice_endpoint(&gone), Err(MeterVoice::ApoMissing));
    }

    /// A stream that counts its drains and says when it is closed.
    struct FakeStream {
        drains: Arc<AtomicUsize>,
        closed: Arc<AtomicBool>,
    }

    impl Drain for FakeStream {
        fn drain(&mut self) {
            self.drains.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    struct Probe {
        drains: Arc<AtomicUsize>,
        closed: Arc<AtomicBool>,
        opens: Arc<AtomicUsize>,
    }

    impl Probe {
        fn new() -> Probe {
            Probe {
                drains: Arc::default(),
                closed: Arc::default(),
                opens: Arc::default(),
            }
        }

        fn open(&self) -> impl FnOnce() -> Result<FakeStream, MeterVoice> + Send + 'static {
            let (drains, closed, opens) = (
                Arc::clone(&self.drains),
                Arc::clone(&self.closed),
                Arc::clone(&self.opens),
            );
            move || {
                opens.fetch_add(1, Ordering::SeqCst);
                Ok(FakeStream { drains, closed })
            }
        }
    }

    fn eventually(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn manual_meter() -> (Meter, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&now);
        (
            Meter::with_clock(Arc::new(move || clock.load(Ordering::SeqCst))),
            now,
        )
    }

    #[test]
    fn the_meter_empties_the_stream_until_it_is_stopped() {
        let (meter, _now) = manual_meter();
        let probe = Probe::new();
        assert!(!meter.running());
        assert_eq!(meter.start(None, probe.open()), MeterVoice::Ok);
        assert!(meter.running());
        eventually("the stream is emptied", || {
            probe.drains.load(Ordering::SeqCst) >= 2
        });
        assert!(!probe.closed.load(Ordering::SeqCst));
        meter.stop();
        assert!(probe.closed.load(Ordering::SeqCst), "closed by the stop");
        assert!(!meter.running());
        let drains = probe.drains.load(Ordering::SeqCst);
        std::thread::sleep(DRAIN_PERIOD * 3);
        assert_eq!(probe.drains.load(Ordering::SeqCst), drains);
        meter.stop();
    }

    #[test]
    fn a_second_meter_start_keeps_the_stream_and_renews_the_lease() {
        let (meter, now) = manual_meter();
        let probe = Probe::new();
        assert_eq!(meter.start(None, probe.open()), MeterVoice::Ok);
        now.store(1_000, Ordering::SeqCst);
        let unused = Probe::new();
        assert_eq!(meter.start(None, unused.open()), MeterVoice::Ok);
        assert_eq!(unused.opens.load(Ordering::SeqCst), 0, "a second stream");
        assert_eq!(probe.opens.load(Ordering::SeqCst), 1);
        // Past the first lease, before the second.
        now.store(METER_LEASE_MS + 500, Ordering::SeqCst);
        std::thread::sleep(DRAIN_PERIOD * 3);
        assert!(meter.running());
        assert!(!probe.closed.load(Ordering::SeqCst));
        meter.stop();
        assert!(probe.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn a_renewed_meter_keeps_the_stream_until_the_renewals_stop() {
        let (meter, now) = manual_meter();
        let probe = Probe::new();
        assert_eq!(meter.start(None, probe.open()), MeterVoice::Ok);
        for at in [1_500, 3_000, 4_500] {
            now.store(at, Ordering::SeqCst);
            assert!(meter.renew(), "renewed at {at} ms");
        }
        now.store(4_500 + METER_LEASE_MS - 1, Ordering::SeqCst);
        std::thread::sleep(DRAIN_PERIOD * 3);
        assert!(meter.running());
        assert!(!probe.closed.load(Ordering::SeqCst), "closed while renewed");
        now.store(4_500 + METER_LEASE_MS, Ordering::SeqCst);
        eventually("closed once the renewals stopped", || {
            probe.closed.load(Ordering::SeqCst)
        });
        assert!(!meter.running());
        assert!(!meter.renew(), "a renewal does not start it again");
        assert!(!meter.running());
        assert_eq!(probe.opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_meter_never_started_is_not_renewed_into_running() {
        let (meter, _now) = manual_meter();
        assert!(!meter.renew());
        assert!(!meter.running());
    }

    #[test]
    fn the_meter_closes_the_stream_when_its_lease_runs_out() {
        let (meter, now) = manual_meter();
        let probe = Probe::new();
        assert_eq!(meter.start(None, probe.open()), MeterVoice::Ok);
        now.store(METER_LEASE_MS - 1, Ordering::SeqCst);
        std::thread::sleep(DRAIN_PERIOD * 3);
        assert!(
            !probe.closed.load(Ordering::SeqCst),
            "closed before its time"
        );
        now.store(METER_LEASE_MS, Ordering::SeqCst);
        eventually("closed at the end of the lease", || {
            probe.closed.load(Ordering::SeqCst)
        });
        assert!(!meter.running());
        // A start after the lease opens the microphone again.
        let again = Probe::new();
        assert_eq!(meter.start(None, again.open()), MeterVoice::Ok);
        assert_eq!(again.opens.load(Ordering::SeqCst), 1);
        meter.stop();
        assert!(again.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn an_ended_meter_closes_the_stream_and_opens_it_again_on_a_start() {
        let (meter, _now) = manual_meter();
        let probe = Probe::new();
        assert_eq!(meter.start(None, probe.open()), MeterVoice::Ok);
        meter.end();
        assert!(!meter.running(), "still running once ended");
        eventually("the stream stays open once ended", || {
            probe.closed.load(Ordering::SeqCst)
        });
        assert!(!meter.renew(), "a poll revived an ended meter");
        let again = Probe::new();
        assert_eq!(meter.start(None, again.open()), MeterVoice::Ok);
        assert_eq!(again.opens.load(Ordering::SeqCst), 1);
        meter.stop();
        assert!(again.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn a_restart_with_the_apo_now_off_closes_the_stream_and_says_so() {
        for off in [MeterVoice::ApoDisabled, MeterVoice::ApoMissing] {
            let (meter, now) = manual_meter();
            let probe = Probe::new();
            assert_eq!(meter.start(None, probe.open()), MeterVoice::Ok);
            now.store(1_000, Ordering::SeqCst);
            let unused = Probe::new();
            assert_eq!(meter.start(Some(off), unused.open()), off);
            assert!(
                probe.closed.load(Ordering::SeqCst),
                "{off:?}: the stream stays open"
            );
            assert_eq!(unused.opens.load(Ordering::SeqCst), 0);
            // The meter runs on for the sounds, its lease renewed.
            now.store(METER_LEASE_MS + 500, Ordering::SeqCst);
            assert!(meter.running(), "{off:?}: the run ended");
            // The APO back on: the next start opens the microphone again.
            let again = Probe::new();
            assert_eq!(meter.start(None, again.open()), MeterVoice::Ok);
            assert_eq!(again.opens.load(Ordering::SeqCst), 1);
            meter.stop();
            assert!(again.closed.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn a_meter_without_microphone_still_runs_for_the_sounds() {
        let (meter, now) = manual_meter();
        let voice = meter.start(Some(MeterVoice::ApoMissing), || {
            Err::<std::convert::Infallible, _>(MeterVoice::ApoMissing)
        });
        assert_eq!(voice, MeterVoice::ApoMissing);
        assert!(meter.running());
        let voice = meter.start(None, || {
            Err::<std::convert::Infallible, _>(MeterVoice::MicFailed)
        });
        assert_eq!(voice, MeterVoice::MicFailed, "a second start tries again");
        now.store(METER_LEASE_MS, Ordering::SeqCst);
        assert!(!meter.running());
        // The microphone installed meanwhile opens at the next start.
        now.store(METER_LEASE_MS + 1, Ordering::SeqCst);
        let probe = Probe::new();
        assert_eq!(meter.start(None, probe.open()), MeterVoice::Ok);
        meter.stop();
        assert!(probe.closed.load(Ordering::SeqCst));
        assert!(!meter.running());
    }

    #[test]
    fn a_meter_that_never_started_stops_without_effect() {
        let (meter, _now) = manual_meter();
        meter.stop();
        meter.stop();
        assert!(!meter.running());
    }
}
