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
//!   at shutdown; nothing else opens the microphone. A stream lost while the
//!   run goes on (the audio service restarted after a change of the
//!   microphone component, the microphone reset) closes, and opens again
//!   after a wait that grows up to [`REOPEN_LAST_MS`]: after each open that
//!   failed, and each stream lost before it held for [`STEADY_MS`]. A
//!   stream that gives no packet for [`QUIET_LIMIT_MS`] counts as lost.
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

/// The microphone the meter opens ([`voice_endpoint`]). When the helper
/// failed (the view knows nothing of the microphones): Windows' default
/// microphone while an APO stream runs on it, `equipped_default` (the
/// component is on it, and the voice thread follows it meanwhile), else
/// what the view says.
pub fn meter_mic(
    view: &MicSetupView,
    equipped_default: impl FnOnce() -> Option<String>,
) -> Result<String, MeterVoice> {
    if view.unavailable_reason.is_some() {
        if let Some(id) = equipped_default() {
            return Ok(id);
        }
    }
    voice_endpoint(view).map(str::to_owned)
}

/// A drain that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainFault {
    /// The stream will never capture again (the audio service restarted,
    /// the microphone went away): it closes and opens again.
    Lost,
    /// A failure that may pass: the stream stays open. One that comes back
    /// [`PASSING_LIMIT`] drains in a row counts as [`DrainFault::Lost`].
    Passing,
}

/// A capture stream the meter empties.
pub trait Drain {
    /// Throws away what was captured since the last call: how many packets.
    fn drain(&mut self) -> Result<u32, DrainFault>;
}

#[cfg(windows)]
impl Drain for lc_win_audio::capture::CaptureStream {
    fn drain(&mut self) -> Result<u32, DrainFault> {
        use lc_win_audio::capture::DrainError;
        lc_win_audio::capture::CaptureStream::drain(self).map_err(|error| match error {
            DrainError::Lost(code) => {
                tracing::warn!(%code, "micro du vu-mètre perdu");
                DrainFault::Lost
            }
            DrainError::Passing(code) => {
                tracing::debug!(%code, "micro du vu-mètre illisible");
                DrainFault::Passing
            }
        })
    }
}

/// No stream (the meter without a microphone).
impl Drain for std::convert::Infallible {
    fn drain(&mut self) -> Result<u32, DrainFault> {
        match *self {}
    }
}

/// Failed drains in a row after which a failure that "may pass" counts as
/// the stream lost: 1 s at [`DRAIN_PERIOD`].
pub const PASSING_LIMIT: u32 = 50;
/// The wait before a lost stream opens again (ms, by the meter's clock);
/// doubled after each open that fails, up to [`REOPEN_LAST_MS`]: never a
/// fast loop while the audio service restarts.
pub const REOPEN_FIRST_MS: u64 = 500;
/// The longest wait between two opens of a lost stream (ms).
pub const REOPEN_LAST_MS: u64 = 8_000;
/// A stream that lived this long held: its loss starts the waits from
/// [`REOPEN_FIRST_MS`] again. One lost sooner counts as an open that
/// failed, so that a stream lost each time it opens never loops fast.
pub const STEADY_MS: u64 = REOPEN_LAST_MS;
/// A stream that gives no packet for longer than this once packets came
/// is lost (ms; [`FIRST_PACKET_GRACE_MS`] before the first): one that runs
/// gives one every device period (10 ms or so), silence included, and one
/// that stalls without a failure would keep the APO from running until
/// the lease ends.
pub const QUIET_LIMIT_MS: u64 = 1_000;
/// The time a stream opened has for its first packet (ms), before
/// [`QUIET_LIMIT_MS`] applies: a Bluetooth headset sets its hands-free
/// link up first, which can take seconds, and closing the stream
/// meanwhile drops the link, so that it would start over and never hold.
pub const FIRST_PACKET_GRACE_MS: u64 = 4_000;

/// The wait before the next open of a lost stream, after `failed_opens`
/// opens failed since the last stream that held ([`STEADY_MS`]), a stream
/// lost sooner counting as one.
pub fn reopen_delay_ms(failed_opens: u32) -> u64 {
    REOPEN_FIRST_MS
        .checked_shl(failed_opens)
        .filter(|delay| *delay >> failed_opens == REOPEN_FIRST_MS)
        .map_or(REOPEN_LAST_MS, |delay| delay.min(REOPEN_LAST_MS))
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
    /// microphone, and opens it again when the stream is lost; the sounds'
    /// level is measured either way. `open` must not wait on anything slow
    /// (the helper runs before): the lock held meanwhile blocks
    /// [`Meter::stop`] and the app's shutdown.
    pub fn start<S, F>(&self, off: Option<MeterVoice>, open: F) -> MeterVoice
    where
        S: Drain,
        F: FnMut() -> Result<S, MeterVoice> + Send + 'static,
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
/// A stream lost meanwhile (the audio service restarted after a change of
/// the microphone component…) closes and opens again after
/// [`reopen_delay_ms`], for as long as the run goes on.
fn hold<S: Drain>(
    shared: &Shared,
    mut open: impl FnMut() -> Result<S, MeterVoice>,
    opened: &mpsc::SyncSender<Result<(), MeterVoice>>,
) {
    let mut stream = match open() {
        Ok(stream) => Some(stream),
        Err(voice) => {
            let _sent = opened.send(Err(voice));
            return;
        }
    };
    // When the stream was opened, read before the start waiting for it
    // hears of it: a clock the caller moves at once never makes the stream
    // younger than it is.
    let mut opened_at = shared.now_ms();
    {
        let mut run = shared.run();
        run.capturing = true;
        run.release = false;
    }
    let _sent = opened.send(Ok(()));
    // Failures in a row that may pass, opens failed since the last stream
    // that held ([`reopen_delay_ms`]), when the stream is to be opened
    // again, when its last packet came (by the meter's clock), and how
    // long it may give none: its first packet's grace until one came.
    let (mut passing, mut failed_opens, mut reopen_at) = (0u32, 0u32, 0u64);
    let (mut heard_at, mut quiet_limit) = (opened_at, FIRST_PACKET_GRACE_MS);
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
        let Some(open_stream) = stream.as_mut() else {
            let now = shared.now_ms();
            // The run may have ended during the wait: never open after it.
            let goes_on = || {
                let run = shared.run();
                !run.release && run.session.running(now)
            };
            if now >= reopen_at && goes_on() {
                match open() {
                    Ok(fresh) => {
                        tracing::info!(failed_opens, "micro du vu-mètre rouvert");
                        stream = Some(fresh);
                        (opened_at, heard_at) = (now, now);
                        quiet_limit = FIRST_PACKET_GRACE_MS;
                    }
                    Err(_) => {
                        failed_opens = failed_opens.saturating_add(1);
                        reopen_at = now.saturating_add(reopen_delay_ms(failed_opens));
                    }
                }
            }
            continue;
        };
        let now = shared.now_ms();
        let lost = match open_stream.drain() {
            Ok(packets) => {
                passing = 0;
                if packets > 0 {
                    (heard_at, quiet_limit) = (now, QUIET_LIMIT_MS);
                }
                false
            }
            Err(DrainFault::Passing) => {
                passing = passing.saturating_add(1);
                passing >= PASSING_LIMIT
            }
            Err(DrainFault::Lost) => true,
        } || now.saturating_sub(heard_at) > quiet_limit;
        if lost {
            // Closed now; opened again once the wait is over. A stream
            // lost before it held counts as an open that failed.
            stream = None;
            passing = 0;
            failed_opens = if now.saturating_sub(opened_at) >= STEADY_MS {
                0
            } else {
                failed_opens.saturating_add(1)
            };
            reopen_at = now.saturating_add(reopen_delay_ms(failed_opens));
            tracing::warn!(failed_opens, "micro du vu-mètre perdu : il sera rouvert");
        }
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
            unchecked: false,
            refused: false,
            retry: false,
            silent: false,
            silent_again: false,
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

    /// The helper failed: the meter opens Windows' default microphone while
    /// an APO stream runs on it (the voice thread follows it then), else it
    /// says the APO is missing as before. The helper's answer wins.
    #[test]
    fn with_the_helper_failed_the_meter_opens_the_equipped_default() {
        const DEFAULT: &str = "{0.0.1.00000000}.{default}";
        const MIC: &str = "{0.0.1.00000000}.{mic}";
        let failed = MicSetupView {
            unavailable_reason: Some("status_failed".to_owned()),
            ..MicSetupView::default()
        };
        let default = || Some(DEFAULT.to_owned());
        assert_eq!(meter_mic(&failed, default), Ok(DEFAULT.to_owned()));
        assert_eq!(meter_mic(&failed, || None), Err(MeterVoice::ApoMissing));
        // The helper answered: its microphone; the default is not looked at.
        let answered = MicSetupView {
            devices: vec![MicDevice {
                id: MIC.to_owned(),
                name: MIC.to_owned(),
                default: false,
                equipped: true,
                lost: false,
                unchecked: false,
                refused: false,
                retry: false,
                silent: false,
                silent_again: false,
                unplugged: false,
                disabled: false,
            }],
            voice_endpoint: Some(MIC.to_owned()),
            ..MicSetupView::default()
        };
        assert_eq!(
            meter_mic(&answered, || panic!("the default looked at")),
            Ok(MIC.to_owned())
        );
        assert_eq!(
            meter_mic(&MicSetupView::default(), default),
            Err(MeterVoice::ApoMissing),
            "the helper said no microphone is equipped"
        );
    }

    /// A stream that counts its drains and says when it is closed.
    struct FakeStream {
        drains: Arc<AtomicUsize>,
        closed: Arc<AtomicBool>,
    }

    impl Drain for FakeStream {
        fn drain(&mut self) -> Result<u32, DrainFault> {
            self.drains.fetch_add(1, Ordering::SeqCst);
            Ok(1)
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

        fn open(&self) -> impl FnMut() -> Result<FakeStream, MeterVoice> + Send + 'static {
            let (drains, closed, opens) = (
                Arc::clone(&self.drains),
                Arc::clone(&self.closed),
                Arc::clone(&self.opens),
            );
            move || {
                opens.fetch_add(1, Ordering::SeqCst);
                Ok(FakeStream {
                    drains: Arc::clone(&drains),
                    closed: Arc::clone(&closed),
                })
            }
        }
    }

    /// Streams whose drains fail as scripted (`Ok` once the script is
    /// done, with a packet unless `quiet`), and whose opens fail as many
    /// times as asked.
    #[derive(Clone, Default)]
    struct Faulty {
        script: Arc<Mutex<std::collections::VecDeque<DrainFault>>>,
        quiet: Arc<AtomicBool>,
        drains: Arc<AtomicUsize>,
        opens: Arc<AtomicUsize>,
        failing_opens: Arc<AtomicUsize>,
        closes: Arc<AtomicUsize>,
    }

    struct FaultyStream(Faulty);

    impl Drain for FaultyStream {
        fn drain(&mut self) -> Result<u32, DrainFault> {
            self.0.drains.fetch_add(1, Ordering::SeqCst);
            match self.0.script.lock().unwrap().pop_front() {
                Some(fault) => Err(fault),
                None => Ok(u32::from(!self.0.quiet.load(Ordering::SeqCst))),
            }
        }
    }

    impl Drop for FaultyStream {
        fn drop(&mut self) {
            self.0.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Faulty {
        fn fail(&self, faults: impl IntoIterator<Item = DrainFault>) {
            self.script.lock().unwrap().extend(faults);
        }

        fn opens(&self) -> usize {
            self.opens.load(Ordering::SeqCst)
        }

        fn closes(&self) -> usize {
            self.closes.load(Ordering::SeqCst)
        }

        /// The script played to its end.
        fn played(&self) -> bool {
            self.script.lock().unwrap().is_empty()
        }

        fn open(&self) -> impl FnMut() -> Result<FaultyStream, MeterVoice> + Send + 'static {
            let faulty = self.clone();
            move || {
                faulty.opens.fetch_add(1, Ordering::SeqCst);
                let failing = faulty.failing_opens.load(Ordering::SeqCst);
                if failing > 0 {
                    faulty.failing_opens.store(failing - 1, Ordering::SeqCst);
                    return Err(MeterVoice::MicFailed);
                }
                Ok(FaultyStream(faulty.clone()))
            }
        }
    }

    /// The meter's thread takes several of its turns.
    fn turns() {
        std::thread::sleep(DRAIN_PERIOD * 4);
    }

    /// The meter's thread drained the stream since this call.
    fn drained(faulty: &Faulty) {
        let drains = faulty.drains.load(Ordering::SeqCst);
        eventually("the stream is not emptied", || {
            faulty.drains.load(Ordering::SeqCst) > drains + 1
        });
    }

    /// The clock moves to `ms` by steps the lease outlives (renewed at
    /// each), the meter's thread taking its turns at each.
    fn advance(meter: &Meter, now: &AtomicU64, ms: u64) {
        let mut at = now.load(Ordering::SeqCst);
        loop {
            at = (at + 1_000).min(ms);
            now.store(at, Ordering::SeqCst);
            assert!(meter.renew(), "the lease ran out at {at} ms");
            turns();
            if at >= ms {
                break;
            }
        }
    }

    #[test]
    fn a_lost_stream_closes_and_opens_again_after_a_wait() {
        let (meter, now) = manual_meter();
        let faulty = Faulty::default();
        assert_eq!(meter.start(None, faulty.open()), MeterVoice::Ok);
        advance(&meter, &now, STEADY_MS);
        faulty.fail([DrainFault::Lost]);
        eventually("the lost stream stays open", || faulty.closes() == 1);
        turns();
        assert_eq!(faulty.opens(), 1, "opened again without a wait");
        now.store(STEADY_MS + REOPEN_FIRST_MS - 1, Ordering::SeqCst);
        turns();
        assert_eq!(faulty.opens(), 1, "opened again before the wait ended");
        now.store(STEADY_MS + REOPEN_FIRST_MS, Ordering::SeqCst);
        eventually("not opened again", || faulty.opens() == 2);
        let drains = faulty.drains.load(Ordering::SeqCst);
        eventually("the new stream is not emptied", || {
            faulty.drains.load(Ordering::SeqCst) > drains + 1
        });
        assert_eq!(faulty.closes(), 1, "the new stream closed");
        assert!(meter.running());
        meter.stop();
        assert_eq!(faulty.closes(), 2, "the new stream outlives the stop");
    }

    #[test]
    fn a_failure_that_passes_keeps_the_stream_open() {
        let (meter, _now) = manual_meter();
        let faulty = Faulty::default();
        assert_eq!(meter.start(None, faulty.open()), MeterVoice::Ok);
        let almost = (PASSING_LIMIT - 1) as usize;
        faulty.fail(std::iter::repeat_n(DrainFault::Passing, almost));
        eventually("the failures never end", || faulty.played());
        // One drain that works between two runs of failures.
        let drains = faulty.drains.load(Ordering::SeqCst);
        eventually("no drain after the failures", || {
            faulty.drains.load(Ordering::SeqCst) > drains
        });
        faulty.fail(std::iter::repeat_n(DrainFault::Passing, almost));
        eventually("the failures never end", || faulty.played());
        turns();
        assert_eq!(
            faulty.closes(),
            0,
            "a failure that passes closed the stream"
        );
        assert_eq!(faulty.opens(), 1);
        meter.stop();
        assert_eq!(faulty.closes(), 1);
    }

    #[test]
    fn a_failure_that_never_passes_counts_as_the_stream_lost() {
        let (meter, now) = manual_meter();
        let faulty = Faulty::default();
        assert_eq!(meter.start(None, faulty.open()), MeterVoice::Ok);
        advance(&meter, &now, STEADY_MS);
        faulty.fail(std::iter::repeat_n(
            DrainFault::Passing,
            PASSING_LIMIT as usize,
        ));
        eventually("the stream stays open", || faulty.closes() == 1);
        now.store(STEADY_MS + REOPEN_FIRST_MS, Ordering::SeqCst);
        eventually("not opened again", || faulty.opens() == 2);
        meter.stop();
    }

    #[test]
    fn opening_a_lost_stream_again_waits_longer_after_each_failure_up_to_a_bound() {
        assert_eq!(
            (0..7).map(reopen_delay_ms).collect::<Vec<_>>(),
            [500, 1_000, 2_000, 4_000, 8_000, 8_000, 8_000]
        );
        for failed in [63, 64, 65, u32::MAX] {
            assert_eq!(reopen_delay_ms(failed), REOPEN_LAST_MS, "{failed}");
        }
        let (meter, now) = manual_meter();
        let faulty = Faulty::default();
        assert_eq!(meter.start(None, faulty.open()), MeterVoice::Ok);
        advance(&meter, &now, STEADY_MS);
        faulty.failing_opens.store(2, Ordering::SeqCst);
        faulty.fail([DrainFault::Lost]);
        eventually("the lost stream stays open", || faulty.closes() == 1);
        // Lost once it held: tried 500 ms after (fails), 1 500 (fails),
        // then 3 500.
        let at = |ms: u64| {
            now.store(STEADY_MS + ms, Ordering::SeqCst);
            assert!(meter.renew(), "the lease ran out at {ms} ms");
            turns();
            faulty.opens()
        };
        assert_eq!(at(499), 1);
        assert_eq!(at(500), 2, "not tried after the first wait");
        assert_eq!(at(1_499), 2, "tried again before 1 s");
        assert_eq!(at(1_500), 3, "not tried after 1 s");
        assert_eq!(at(3_499), 3, "tried again before 2 s");
        assert_eq!(at(3_500), 4, "not tried after 2 s");
        assert_eq!(at(5_000), 4, "a stream open is opened again");
        assert_eq!(faulty.closes(), 1);
        meter.stop();
        assert_eq!(faulty.closes(), 2);
    }

    /// Streams that open and are lost at once (a device that fails each
    /// time it starts): each wait is longer, up to the bound, never a loop
    /// every 500 ms; a stream that held starts them again.
    #[test]
    fn streams_lost_at_once_wait_longer_each_time_until_one_holds() {
        let (meter, now) = manual_meter();
        let faulty = Faulty::default();
        assert_eq!(meter.start(None, faulty.open()), MeterVoice::Ok);
        faulty.fail([DrainFault::Lost; 4]);
        eventually("the lost stream stays open", || faulty.closes() == 1);
        // Lost at 0 ms: opened (and lost) again at 1 000, 3 000, 7 000,
        // then at 15 000 for good.
        let at = |ms: u64| {
            advance(&meter, &now, ms);
            faulty.opens()
        };
        assert_eq!(at(999), 1, "opened again before the wait");
        assert_eq!(at(1_000), 2, "not opened again after 1 s");
        assert_eq!(at(2_999), 2, "opened again before 2 s");
        assert_eq!(at(3_000), 3, "not opened again after 2 s");
        assert_eq!(at(6_999), 3, "opened again before 4 s");
        assert_eq!(at(7_000), 4, "not opened again after 4 s");
        assert_eq!(at(14_999), 4, "opened again before 8 s");
        assert_eq!(at(15_000), 5, "not opened again after 8 s");
        assert_eq!(faulty.closes(), 4);
        // Lost 1 ms before it held: still the longest wait.
        advance(&meter, &now, 15_000 + STEADY_MS - 1);
        faulty.fail([DrainFault::Lost]);
        eventually("the lost stream stays open", || faulty.closes() == 5);
        let lost = 15_000 + STEADY_MS - 1;
        assert_eq!(at(lost + REOPEN_LAST_MS - 1), 5, "a short wait");
        assert_eq!(at(lost + REOPEN_LAST_MS), 6);
        // It held: the waits start again.
        let opened = lost + REOPEN_LAST_MS;
        advance(&meter, &now, opened + STEADY_MS);
        faulty.fail([DrainFault::Lost]);
        eventually("the lost stream stays open", || faulty.closes() == 6);
        let lost = opened + STEADY_MS;
        assert_eq!(at(lost + REOPEN_FIRST_MS - 1), 6);
        assert_eq!(
            at(lost + REOPEN_FIRST_MS),
            7,
            "the waits did not start again"
        );
        meter.stop();
    }

    /// A stream that gives no packet for more than a second once packets
    /// came is lost (a device that stalls without a failure): closed, and
    /// opened again after the wait; packets keep it open however long it
    /// runs.
    #[test]
    fn a_stream_quiet_for_over_a_second_is_lost() {
        let (meter, now) = manual_meter();
        let faulty = Faulty::default();
        assert_eq!(meter.start(None, faulty.open()), MeterVoice::Ok);
        advance(&meter, &now, STEADY_MS);
        assert_eq!(faulty.closes(), 0, "a stream giving packets was lost");
        faulty.quiet.store(true, Ordering::SeqCst);
        turns();
        advance(&meter, &now, STEADY_MS + QUIET_LIMIT_MS);
        assert_eq!(faulty.closes(), 0, "lost after a second of quiet");
        let lost = STEADY_MS + QUIET_LIMIT_MS + 1;
        advance(&meter, &now, lost);
        eventually("the quiet stream stays open", || faulty.closes() == 1);
        advance(&meter, &now, lost + REOPEN_FIRST_MS - 1);
        assert_eq!(faulty.opens(), 1, "opened again before the wait");
        // The new stream gives packets, then none: lost a second after
        // the last, before it held, and the wait is longer.
        faulty.quiet.store(false, Ordering::SeqCst);
        let reopened = lost + REOPEN_FIRST_MS;
        advance(&meter, &now, reopened);
        assert_eq!(faulty.opens(), 2, "not opened again");
        drained(&faulty);
        faulty.quiet.store(true, Ordering::SeqCst);
        turns();
        advance(&meter, &now, reopened + QUIET_LIMIT_MS);
        assert_eq!(faulty.closes(), 1, "the new stream lost before its second");
        let lost = reopened + QUIET_LIMIT_MS + 1;
        advance(&meter, &now, lost);
        eventually("the quiet stream stays open", || faulty.closes() == 2);
        faulty.quiet.store(false, Ordering::SeqCst);
        advance(&meter, &now, lost + 2 * REOPEN_FIRST_MS - 1);
        assert_eq!(faulty.opens(), 2, "opened again before the longer wait");
        let reopened = lost + 2 * REOPEN_FIRST_MS;
        advance(&meter, &now, reopened);
        assert_eq!(faulty.opens(), 3, "not opened again");
        advance(&meter, &now, reopened + 3 * QUIET_LIMIT_MS);
        assert_eq!(faulty.closes(), 2, "a stream giving packets was lost");
        meter.stop();
    }

    /// A device slow to give its first packet (a Bluetooth headset sets
    /// its hands-free link up first) keeps its stream: closing it would
    /// drop the link and start over, never holding. A stream opened again
    /// has that time too.
    #[test]
    fn a_first_packet_seconds_after_the_open_keeps_the_stream() {
        let (meter, now) = manual_meter();
        let faulty = Faulty::default();
        faulty.quiet.store(true, Ordering::SeqCst);
        assert_eq!(meter.start(None, faulty.open()), MeterVoice::Ok);
        advance(&meter, &now, 3_000);
        assert_eq!(faulty.closes(), 0, "lost before its first packet came");
        faulty.quiet.store(false, Ordering::SeqCst);
        drained(&faulty);
        let held = STEADY_MS + 3_000;
        advance(&meter, &now, held);
        assert_eq!(faulty.closes(), 0, "a stream giving packets was lost");
        // Lost once it held: the stream opened again has the same time.
        faulty.quiet.store(true, Ordering::SeqCst);
        faulty.fail([DrainFault::Lost]);
        eventually("the lost stream stays open", || faulty.closes() == 1);
        let reopened = held + REOPEN_FIRST_MS;
        advance(&meter, &now, reopened);
        assert_eq!(faulty.opens(), 2, "not opened again");
        advance(&meter, &now, reopened + 3_000);
        assert_eq!(
            faulty.closes(),
            1,
            "the new stream lost before its first packet came"
        );
        faulty.quiet.store(false, Ordering::SeqCst);
        drained(&faulty);
        advance(&meter, &now, reopened + 3_000 + STEADY_MS);
        assert_eq!(faulty.closes(), 1, "a stream giving packets was lost");
        meter.stop();
    }

    /// A stream that never gives a packet is lost once its first packet's
    /// grace is over, and opened again after waits that grow: a device
    /// that never starts never loops fast.
    #[test]
    fn a_stream_that_never_gives_a_packet_is_lost_after_the_grace() {
        let (meter, now) = manual_meter();
        let faulty = Faulty::default();
        faulty.quiet.store(true, Ordering::SeqCst);
        assert_eq!(meter.start(None, faulty.open()), MeterVoice::Ok);
        advance(&meter, &now, FIRST_PACKET_GRACE_MS);
        assert_eq!(faulty.closes(), 0, "lost before the grace was over");
        let lost = FIRST_PACKET_GRACE_MS + 1;
        advance(&meter, &now, lost);
        eventually("the silent stream stays open", || faulty.closes() == 1);
        // Lost before it held: opened again after 1 s, then 2 s.
        advance(&meter, &now, lost + 2 * REOPEN_FIRST_MS - 1);
        assert_eq!(faulty.opens(), 1, "opened again before the wait");
        let reopened = lost + 2 * REOPEN_FIRST_MS;
        advance(&meter, &now, reopened);
        assert_eq!(faulty.opens(), 2, "not opened again");
        advance(&meter, &now, reopened + FIRST_PACKET_GRACE_MS);
        assert_eq!(
            faulty.closes(),
            1,
            "the new stream lost before its grace was over"
        );
        let lost = reopened + FIRST_PACKET_GRACE_MS + 1;
        advance(&meter, &now, lost);
        eventually("the silent stream stays open", || faulty.closes() == 2);
        advance(&meter, &now, lost + 4 * REOPEN_FIRST_MS - 1);
        assert_eq!(faulty.opens(), 2, "opened again before the longer wait");
        advance(&meter, &now, lost + 4 * REOPEN_FIRST_MS);
        assert_eq!(faulty.opens(), 3, "not opened again");
        meter.stop();
    }

    #[test]
    fn a_stop_while_a_lost_stream_waits_ends_the_meter() {
        let (meter, now) = manual_meter();
        let faulty = Faulty::default();
        assert_eq!(meter.start(None, faulty.open()), MeterVoice::Ok);
        faulty.fail([DrainFault::Lost]);
        eventually("the lost stream stays open", || faulty.closes() == 1);
        meter.stop();
        assert!(!meter.running());
        now.store(REOPEN_LAST_MS, Ordering::SeqCst);
        turns();
        assert_eq!(faulty.opens(), 1, "opened again once stopped");
        // So does the end of the lease.
        let (meter, now) = manual_meter();
        let faulty = Faulty::default();
        assert_eq!(meter.start(None, faulty.open()), MeterVoice::Ok);
        faulty.fail([DrainFault::Lost]);
        eventually("the lost stream stays open", || faulty.closes() == 1);
        now.store(METER_LEASE_MS, Ordering::SeqCst);
        turns();
        assert!(!meter.running());
        assert_eq!(faulty.opens(), 1, "opened again once the lease ran out");
        meter.stop();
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
