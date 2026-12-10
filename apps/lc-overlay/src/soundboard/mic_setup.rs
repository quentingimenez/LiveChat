//! Microphone set-up of the soundboard (settings « Micro (soundboard) »).
//!
//! The APO is installed on one capture endpoint by `lc-mic-setup`, which the
//! overlay ships in its `mic/` resource folder and runs elevated (one UAC
//! prompt per change). The board reads the state with `lc-mic-setup status`,
//! run without elevation, and lists the active microphones itself. The test
//! sound is a short chime produced into the APO's shared section, so the
//! user hears in Discord (or any application using the microphone) that the
//! set-up works.
//!
//! The Windows calls live in `lc-win-audio`; this module keeps the overlay
//! free of `unsafe` and holds the logic the tests drive on every OS.

use std::path::{Path, PathBuf};

use lc_mic_setup::cli::{parse_endpoint, Command, Exit};
use lc_mic_setup::status::Status;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Folder of the installer's resources that holds the helper and the DLL.
pub const RESOURCE_DIR: &str = "mic";
/// File name of the helper.
pub const HELPER_NAME: &str = "lc-mic-setup.exe";

/// Where the helper is looked for, in order: the installer's resource
/// folder, then next to the executable (a development build, where
/// `cargo build -p lc-mic-setup -p lc-mic-apo` puts both in `target/`).
pub fn helper_candidates(resource_dir: Option<&Path>, exe_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for dir in [resource_dir, exe_dir].into_iter().flatten() {
        let bundled = dir.join(RESOURCE_DIR).join(HELPER_NAME);
        if !candidates.contains(&bundled) {
            candidates.push(bundled);
        }
    }
    if let Some(dir) = exe_dir {
        candidates.push(dir.join(HELPER_NAME));
    }
    candidates
}

/// One microphone of the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicDevice {
    pub id: String,
    pub name: String,
    pub default: bool,
}

/// What the settings section shows.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicSetupView {
    /// The helper was found and answered: the section can act.
    pub available: bool,
    /// Why not, when `available` is false (`missing_helper`, `windows_only`,
    /// `status_failed`).
    pub unavailable_reason: Option<String>,
    /// Version of the APO this overlay installs.
    pub bundled_version: Option<u32>,
    /// The APO is installed.
    pub installed: bool,
    /// Version of the installed APO.
    pub installed_version: Option<u32>,
    /// The capture endpoint the APO is set on.
    pub endpoint: Option<String>,
    /// Its name, when it is plugged in.
    pub endpoint_name: Option<String>,
    /// The kill switch is on: the APO passes the microphone through.
    pub disabled: bool,
    /// « Réparer » is needed (class missing, older DLL).
    pub needs_repair: bool,
    /// A registration is left without an installation record: only
    /// « Retirer » cleans it.
    pub orphan: bool,
    /// Active microphones.
    pub devices: Vec<MicDevice>,
}

/// Builds the view from the helper's status (or why it is not available)
/// and the active microphones.
pub fn build_view(status: Result<Status, String>, devices: Vec<MicDevice>) -> MicSetupView {
    let status = match status {
        Ok(status) => status,
        Err(reason) => {
            return MicSetupView {
                unavailable_reason: Some(reason),
                devices,
                ..MicSetupView::default()
            };
        }
    };
    let installed = status.installed.as_ref();
    let endpoint = installed.and_then(|i| i.endpoint.clone());
    let endpoint_name = endpoint.as_deref().and_then(|id| {
        devices
            .iter()
            .find(|device| same_endpoint(&device.id, id))
            .map(|device| device.name.clone())
    });
    MicSetupView {
        available: true,
        unavailable_reason: None,
        bundled_version: Some(status.bundled_version),
        installed: installed.is_some(),
        installed_version: installed.and_then(|i| i.version),
        endpoint,
        endpoint_name,
        disabled: installed.is_some_and(|i| i.disabled),
        needs_repair: status.needs_repair(),
        orphan: status.registered && installed.is_none(),
        devices,
    }
}

/// Endpoint IDs compare without case (the registry keeps the GUID in lower
/// case, `IMMDevice::GetId` gives it as Windows stores it).
fn same_endpoint(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Reads `lc-mic-setup status` output with its exit code.
pub fn status_from_output(code: Option<i32>, stdout: &str) -> Result<Status, String> {
    match code.and_then(Exit::from_code) {
        Some(Exit::Ok | Exit::NotInstalled) => {
            Status::parse(stdout).ok_or_else(|| "status_failed".to_owned())
        }
        _ => Err("status_failed".to_owned()),
    }
}

/// The helper's message for a run started at `started` (seconds since the
/// Unix epoch): a failure recorded before it belongs to an earlier run.
pub fn failure_since(status: &Status, started: u64) -> Option<&str> {
    status
        .last_failure
        .as_ref()
        .filter(|failure| failure.at >= started)
        .map(|failure| failure.message.as_str())
}

/// Payload of `mic_setup_run`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MicRunPayload {
    pub action: String,
    #[serde(default)]
    pub endpoint: Option<String>,
}

/// The helper command for a `mic_setup_run` payload; `sid` is the overlay
/// user's (asked only for an installation). `Err` carries the reason sent
/// back to the board.
pub fn command_for(
    payload: &Value,
    sid: impl FnOnce() -> Option<String>,
) -> Result<Command, &'static str> {
    let payload: MicRunPayload =
        serde_json::from_value(payload.clone()).map_err(|_| "bad_request")?;
    let simple = |command: Command| {
        if payload.endpoint.is_some() {
            Err("bad_request")
        } else {
            Ok(command)
        }
    };
    match payload.action.as_str() {
        "install" => {
            let endpoint = payload
                .endpoint
                .as_deref()
                .and_then(parse_endpoint)
                .ok_or("bad_endpoint")?;
            let sid = sid()
                .filter(|sid| lc_mic_ring::is_valid_sid(sid))
                .ok_or("no_user")?;
            Ok(Command::Install { endpoint, sid })
        }
        "repair" => simple(Command::Repair),
        "uninstall" => simple(Command::Uninstall),
        "disable" => simple(Command::Disable),
        "enable" => simple(Command::Enable),
        _ => Err("bad_request"),
    }
}

/// Reason sent back to the board for the helper's exit code (`None`: done).
pub fn reason_for_exit(code: i32) -> Option<&'static str> {
    match Exit::from_code(code) {
        Some(Exit::Ok) => None,
        Some(Exit::NotElevated) => Some("not_elevated"),
        Some(Exit::NotInstalled) => Some("not_installed"),
        Some(Exit::BadEndpoint) => Some("bad_endpoint"),
        Some(Exit::MissingDll) => Some("missing_dll"),
        Some(Exit::Registry) => Some("registry"),
        Some(Exit::Files) => Some("files"),
        Some(Exit::Services) => Some("services"),
        Some(Exit::Usage) => Some("failed"),
        None => Some("crashed"),
    }
}

/// Answer of `mic_setup_run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicRunResponse {
    pub ok: bool,
    /// `cancelled` (UAC refused), `busy`, `unavailable`, `bad_request`,
    /// `bad_endpoint`, `no_user`, `failed` or a reason of
    /// [`reason_for_exit`].
    pub reason: Option<String>,
    /// The state after the run.
    pub view: MicSetupView,
}

/// Answer of `mic_test_sound`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicTestResponse {
    pub ok: bool,
    /// `busy`, `unavailable`, `mic_idle` (no application uses the
    /// microphone), `access_denied` (installed for another user),
    /// `incompatible` (APO of another version) or `failed`.
    pub reason: Option<String>,
    /// Applications reading the microphone through the APO.
    pub readers: u32,
}

impl MicTestResponse {
    fn refused(reason: &str) -> MicTestResponse {
        MicTestResponse {
            ok: false,
            reason: Some(reason.to_owned()),
            readers: 0,
        }
    }
}

/// Peak level of the test chime (about −10 dBFS).
pub const TONE_AMPLITUDE: f32 = 0.3;
/// The two notes (A5 then E6) and how long each lasts.
const TONE_NOTES_HZ: [f32; 2] = [880.0, 1_318.51];
const TONE_NOTE_MS: u32 = 350;
/// Fade in and out of each note, so it never clicks.
const TONE_FADE_MS: u32 = 15;

/// The test chime, sample by sample, at the ring's rate (mono).
#[derive(Debug, Clone)]
pub struct TestTone {
    rate: u32,
    note_samples: u32,
    fade_samples: u32,
    position: u32,
}

impl TestTone {
    pub fn new(rate: u32) -> TestTone {
        let rate = rate.max(1);
        let samples =
            |ms: u32| u32::try_from(u64::from(rate) * u64::from(ms) / 1000).unwrap_or(u32::MAX);
        TestTone {
            rate,
            note_samples: samples(TONE_NOTE_MS).max(1),
            fade_samples: samples(TONE_FADE_MS).max(1),
            position: 0,
        }
    }

    /// Samples of the whole chime.
    pub fn samples(&self) -> u32 {
        self.note_samples.saturating_mul(TONE_NOTES_HZ.len() as u32)
    }

    /// All samples were given.
    pub fn done(&self) -> bool {
        self.position >= self.samples()
    }

    /// The next sample; silence once done.
    pub fn next_sample(&mut self) -> f32 {
        if self.done() {
            return 0.0;
        }
        let note = (self.position / self.note_samples) as usize;
        let in_note = self.position % self.note_samples;
        self.position = self.position.saturating_add(1);
        let Some(&frequency) = TONE_NOTES_HZ.get(note) else {
            return 0.0;
        };
        let from_end = self.note_samples.saturating_sub(in_note).saturating_sub(1);
        let envelope = (in_note.min(from_end) as f32 / self.fade_samples as f32).min(1.0);
        let phase = std::f32::consts::TAU * frequency * in_note as f32 / self.rate as f32;
        TONE_AMPLITUDE * envelope * phase.sin()
    }
}

/// Looks for the helper next to the overlay (see [`helper_candidates`]).
pub fn find_helper(resource_dir: Option<&Path>) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    helper_candidates(resource_dir, exe_dir.as_deref())
        .into_iter()
        .find(|path| path.is_file())
}

#[cfg(windows)]
pub use platform::{play_test_sound, read_view, run};

#[cfg(not(windows))]
pub use other::{play_test_sound, read_view, run};

#[cfg(windows)]
pub use platform::test_sound_active;

#[cfg(not(windows))]
pub use other::test_sound_active;

#[cfg(windows)]
mod platform {
    use std::os::windows::process::CommandExt as _;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use lc_mic_ring::{produce, set_gain, set_voice_muted};
    use lc_win_audio::{
        capture_devices, current_user_sid, now_ms, run_elevated, Elevated, LinkError, MicLink,
    };
    use serde_json::Value;

    use lc_mic_setup::status::{unix_now, Status};

    use super::{
        build_view, command_for, failure_since, reason_for_exit, status_from_output, MicDevice,
        MicRunResponse, MicSetupView, MicTestResponse, TestTone,
    };

    /// `CREATE_NO_WINDOW`: `status` runs without flashing a console.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// How far ahead of the APO the chime is written.
    const LEAD_MS: u64 = 60;
    /// How often the producer beats and tops the ring up.
    const BEAT: Duration = Duration::from_millis(10);

    static RUNNING: AtomicBool = AtomicBool::new(false);
    static TESTING: AtomicBool = AtomicBool::new(false);

    /// Clears its flag when dropped, panics included.
    struct Flag(&'static AtomicBool);

    impl Flag {
        /// The flag, or `None` when someone holds it: a refusal must not
        /// build a `Flag`, whose drop would release the holder's flag.
        fn take(flag: &'static AtomicBool) -> Option<Flag> {
            if flag.swap(true, Ordering::AcqRel) {
                None
            } else {
                Some(Flag(flag))
            }
        }
    }

    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }

    fn devices() -> Vec<MicDevice> {
        match capture_devices() {
            Ok(devices) => devices
                .into_iter()
                .map(|device| MicDevice {
                    id: device.id,
                    name: device.name,
                    default: device.default,
                })
                .collect(),
            Err(error) => {
                tracing::warn!(%error, "liste des micros impossible");
                Vec::new()
            }
        }
    }

    /// `lc-mic-setup status`, or why it is not available. Blocking.
    fn read_status(helper: Option<&Path>) -> Result<Status, String> {
        let helper = helper.ok_or_else(|| "missing_helper".to_owned())?;
        match std::process::Command::new(helper)
            .arg("status")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            Ok(output) => status_from_output(
                output.status.code(),
                &String::from_utf8_lossy(&output.stdout),
            ),
            Err(error) => {
                tracing::warn!(%error, "lc-mic-setup status impossible");
                Err("status_failed".to_owned())
            }
        }
    }

    /// The section's view: helper status plus the active microphones.
    /// Blocking (runs the helper).
    pub fn read_view(helper: Option<&Path>) -> MicSetupView {
        build_view(read_status(helper), devices())
    }

    /// Runs the helper elevated for a `mic_setup_run` payload. Blocking
    /// (waits for the UAC prompt and the audio service restart).
    pub fn run(helper: Option<&Path>, payload: &Value, parent: isize) -> MicRunResponse {
        let respond = |reason: Option<&str>| MicRunResponse {
            ok: reason.is_none(),
            reason: reason.map(str::to_owned),
            view: read_view(helper),
        };
        let Some(helper) = helper else {
            return respond(Some("unavailable"));
        };
        let command = match command_for(payload, || current_user_sid().ok()) {
            Ok(command) => command,
            Err(reason) => return respond(Some(reason)),
        };
        let Some(_running) = Flag::take(&RUNNING) else {
            return respond(Some("busy"));
        };
        tracing::info!(args = ?command.to_args(), "lc-mic-setup élevé");
        let started = unix_now();
        match run_elevated(helper, &command.to_args(), parent) {
            Ok(Elevated::Cancelled) => respond(Some("cancelled")),
            Ok(Elevated::Exited(code)) => {
                let Some(reason) = reason_for_exit(code) else {
                    return respond(None);
                };
                // The elevated helper's output is lost: it records why it
                // failed, and `status` reads it back.
                let status = read_status(Some(helper));
                let message = status
                    .as_ref()
                    .ok()
                    .and_then(|status| failure_since(status, started))
                    .unwrap_or("(aucun message du helper)");
                tracing::warn!(code, reason, message, "lc-mic-setup a échoué");
                MicRunResponse {
                    ok: false,
                    reason: Some(reason.to_owned()),
                    view: build_view(status, devices()),
                }
            }
            Err(error) => {
                tracing::warn!(%error, "lancement élevé de lc-mic-setup impossible");
                respond(Some("failed"))
            }
        }
    }

    /// The test chime is in the microphone: the soundboard engine leaves
    /// the ring to it meanwhile (two producers would mix their beats).
    pub fn test_sound_active() -> bool {
        TESTING.load(Ordering::Acquire)
    }

    /// Starts the test chime in the microphone and returns at once.
    pub fn play_test_sound() -> MicTestResponse {
        play_test_sound_on(MicLink::open, others_use_the_microphone)
    }

    /// Another process than this overlay has the component's microphone
    /// open and started. The overlay's own streams (the replay recorder,
    /// the meter) keep the component running but hear no chime. When the
    /// sessions cannot be listed, the chime is tried anyway.
    fn others_use_the_microphone() -> bool {
        let Some(endpoint) = lc_win_audio::soundboard_endpoint() else {
            return true;
        };
        let own = std::process::id();
        match lc_win_audio::capture_sessions(&endpoint) {
            Ok(sessions) => sessions
                .iter()
                .any(|session| session.active && session.pid != own),
            Err(error) => {
                tracing::debug!(%error, "sessions du micro illisibles");
                true
            }
        }
    }

    /// [`play_test_sound`] in the section `open` gives, `others` saying
    /// whether another process uses the microphone: the tests give a
    /// `LocalSection` of their own, never the PC's microphone.
    fn play_test_sound_on(
        open: impl FnOnce() -> Result<MicLink, LinkError>,
        others: impl FnOnce() -> bool,
    ) -> MicTestResponse {
        let Some(testing) = Flag::take(&TESTING) else {
            return MicTestResponse::refused("busy");
        };
        let link = match open() {
            Ok(link) => link,
            Err(LinkError::NotFound) => return MicTestResponse::refused("mic_idle"),
            Err(LinkError::AccessDenied) => return MicTestResponse::refused("access_denied"),
            Err(LinkError::Incompatible(error)) => {
                tracing::warn!(?error, "section du micro incompatible");
                return MicTestResponse::refused("incompatible");
            }
            Err(LinkError::Other(error)) => {
                tracing::warn!(%error, "section du micro inaccessible");
                return MicTestResponse::refused("failed");
            }
        };
        if !others() {
            return MicTestResponse::refused("mic_idle");
        }
        let view = link.view();
        set_gain(&view, 1.0);
        set_voice_muted(&view, false);
        let first = produce(&view, now_ms(), 0, false, || 0.0);
        // A rate means a live reader.
        let Some(rate) = first.rate else {
            return MicTestResponse::refused("mic_idle");
        };
        let readers = first.readers;
        let spawned = std::thread::Builder::new()
            .name("mic-test-sound".into())
            .spawn(move || {
                let _testing = testing;
                play(&link, rate);
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "fil du son de test impossible");
            return MicTestResponse::refused("failed");
        }
        MicTestResponse {
            ok: true,
            reason: None,
            readers,
        }
    }

    // What is queued when the producer stops (at most `LEAD_MS`) plays out
    // while its last beat is fresh: no need to keep beating after the chime.
    const _: () = assert!(LEAD_MS < lc_mic_ring::PRODUCER_TIMEOUT_MS);

    /// Feeds the chime, then marks the producer idle and stops beating; the
    /// APO plays what is queued, then passes the microphone again.
    fn play(link: &MicLink, rate: u32) {
        let view = link.view();
        let mut tone = TestTone::new(rate);
        let lead = u64::from(rate) * LEAD_MS / 1000;
        loop {
            let playing = !tone.done();
            let produced = produce(&view, now_ms(), lead, playing, || tone.next_sample());
            // No live reader left (the application closed the microphone),
            // or a reader at a lower rate took over the ring: stop rather
            // than play the chime later or at the wrong pitch.
            if produced.rate != Some(rate) || !playing {
                break;
            }
            std::thread::sleep(BEAT);
        }
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    mod tests {
        use std::path::PathBuf;
        use std::sync::{Mutex, PoisonError};
        use std::time::Instant;

        use lc_mic_ring::{process_block, Reader, SECTION_BYTES};
        use lc_win_audio::LocalSection;
        use serde_json::json;

        use super::super::TONE_AMPLITUDE;
        use super::*;

        /// The busy flags are process-wide: one test of them at a time.
        static FLAGS: Mutex<()> = Mutex::new(());

        /// A helper path that cannot exist: nothing is ever started.
        fn nowhere() -> PathBuf {
            std::env::temp_dir()
                .join("lc-mic-setup-tests-missing-dir")
                .join("lc-mic-setup.exe")
        }

        /// A stand-in helper: a batch file printing `stdout` and exiting
        /// with `code`.
        fn fake_helper(dir: &Path, stdout: &[&str], code: i32) -> PathBuf {
            let mut script = String::from("@echo off\r\n");
            for line in stdout {
                script.push_str(&format!("echo {line}\r\n"));
            }
            script.push_str(&format!("exit /b {code}\r\n"));
            let path = dir.join(format!("helper-{code}.cmd"));
            std::fs::write(&path, script).unwrap();
            path
        }

        #[test]
        fn the_view_reads_the_helper_and_lists_the_microphones() {
            let listed: Vec<String> = capture_devices()
                .unwrap()
                .into_iter()
                .map(|device| device.id)
                .collect();
            let ids = |view: &MicSetupView| -> Vec<String> {
                view.devices
                    .iter()
                    .map(|device| device.id.clone())
                    .collect()
            };
            let view = read_view(None);
            assert!(!view.available);
            assert_eq!(view.unavailable_reason.as_deref(), Some("missing_helper"));
            assert_eq!(ids(&view), listed, "the microphones are listed even so");
            let view = read_view(Some(&nowhere()));
            assert_eq!(view.unavailable_reason.as_deref(), Some("status_failed"));

            let temp = tempfile::tempdir().unwrap();
            let lines = ["bundled_version=7", "registered=false", "installed=false"];
            let view = read_view(Some(&fake_helper(temp.path(), &lines, 4)));
            assert!(view.available, "{view:?}");
            assert_eq!(view.bundled_version, Some(7));
            assert!(!view.installed);
            assert_eq!(ids(&view), listed);
            let view = read_view(Some(&fake_helper(temp.path(), &lines, 9)));
            assert_eq!(view.unavailable_reason.as_deref(), Some("status_failed"));
        }

        #[test]
        fn a_run_is_refused_before_any_elevation_when_it_cannot_go_on() {
            let _flags = FLAGS.lock().unwrap_or_else(PoisonError::into_inner);
            let uninstall = json!({ "action": "uninstall" });
            let response = run(None, &uninstall, 0);
            assert_eq!(
                (response.ok, response.reason.as_deref()),
                (false, Some("unavailable"))
            );
            assert_eq!(
                response.view.unavailable_reason.as_deref(),
                Some("missing_helper")
            );
            let response = run(Some(&nowhere()), &json!({ "action": "format" }), 0);
            assert_eq!(response.reason.as_deref(), Some("bad_request"));
            let _running = Flag::take(&RUNNING).unwrap();
            for _ in 0..2 {
                let response = run(Some(&nowhere()), &uninstall, 0);
                assert_eq!(
                    response.reason.as_deref(),
                    Some("busy"),
                    "one run at a time"
                );
            }
        }

        #[test]
        fn a_refused_take_leaves_the_flag_held() {
            static HELD: AtomicBool = AtomicBool::new(false);
            let held = Flag::take(&HELD).unwrap();
            assert!(Flag::take(&HELD).is_none());
            assert!(Flag::take(&HELD).is_none(), "the refusal released the flag");
            drop(held);
            assert!(Flag::take(&HELD).is_some());
        }

        #[test]
        fn a_section_that_cannot_be_used_says_why() {
            let _flags = FLAGS.lock().unwrap_or_else(PoisonError::into_inner);
            for (error, reason) in [
                (LinkError::NotFound, "mic_idle"),
                (LinkError::AccessDenied, "access_denied"),
                (
                    LinkError::Incompatible(lc_mic_ring::LayoutError::BadVersion(9)),
                    "incompatible",
                ),
                (LinkError::Other("broken".to_owned()), "failed"),
            ] {
                assert_eq!(
                    play_test_sound_on(|| Err(error), || true),
                    MicTestResponse::refused(reason)
                );
            }
        }

        /// audiodg's side for `duration`: takes what the microphone
        /// captures in real time (48 kHz, blocks of 10 ms at most) and
        /// returns the mixed samples of a silent microphone.
        fn apo_reads(
            apo: &lc_mic_ring::View<'_>,
            reader: &mut Reader,
            duration: Duration,
        ) -> Vec<f32> {
            let start = Instant::now();
            let mut heard = Vec::new();
            while start.elapsed() < duration {
                let due = usize::try_from(start.elapsed().as_millis() * 48).unwrap();
                while heard.len() < due {
                    let mut block = vec![0.0f32; (due - heard.len()).min(480)];
                    let _block = process_block(apo, reader, now_ms(), &mut block);
                    heard.extend_from_slice(&block);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            heard
        }

        /// The application closes the microphone during the chime (the APO
        /// gives its slot back): the chime stops there, the button is free
        /// again, and a later stream never hears the rest.
        #[test]
        fn a_microphone_closed_during_the_chime_stops_it() {
            let _flags = FLAGS.lock().unwrap_or_else(PoisonError::into_inner);
            let section = LocalSection::create(SECTION_BYTES).unwrap();
            let apo = section.view().unwrap();
            apo.reset();
            let open = || MicLink::open_named(section.name());
            let mut reader = Reader::claim(&apo, now_ms(), 48_000, 1).unwrap();
            assert!(play_test_sound_on(open, || true).ok);
            drop(apo_reads(&apo, &mut reader, Duration::from_millis(100)));
            reader.release(&apo);

            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let again = play_test_sound_on(|| Err(LinkError::NotFound), || true);
                if again.reason.as_deref() == Some("mic_idle") {
                    break;
                }
                assert!(Instant::now() < deadline, "still busy: {again:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut later = Reader::claim(&apo, now_ms(), 48_000, 1).unwrap();
            let heard = apo_reads(&apo, &mut later, Duration::from_millis(300));
            assert!(
                heard.iter().all(|&s| s == 0.0),
                "the rest of the chime played"
            );
        }

        /// Only this overlay holds the microphone (the replay recorder, the
        /// meter): the component runs, but no application would hear the
        /// chime.
        #[test]
        fn a_microphone_only_this_overlay_holds_is_idle() {
            let _flags = FLAGS.lock().unwrap_or_else(PoisonError::into_inner);
            let section = LocalSection::create(SECTION_BYTES).unwrap();
            let apo = section.view().unwrap();
            apo.reset();
            let open = || MicLink::open_named(section.name());
            let mut reader = Reader::claim(&apo, now_ms(), 48_000, 1).unwrap();
            assert_eq!(
                play_test_sound_on(open, || false),
                MicTestResponse::refused("mic_idle")
            );
            assert!(!test_sound_active(), "the ring stays the soundboard's");
            let heard = apo_reads(&apo, &mut reader, Duration::from_millis(300));
            assert!(heard.iter().all(|&s| s == 0.0), "a chime played");
            reader.release(&apo);
        }

        #[test]
        fn the_chime_reaches_the_apo_whole_and_frees_the_microphone_after() {
            let _flags = FLAGS.lock().unwrap_or_else(PoisonError::into_inner);
            let section = LocalSection::create(SECTION_BYTES).unwrap();
            let apo = section.view().unwrap();
            apo.reset();
            let open = || MicLink::open_named(section.name());
            assert_eq!(
                play_test_sound_on(open, || true),
                MicTestResponse::refused("mic_idle"),
                "no application reads the microphone"
            );

            let mut reader = Reader::claim(&apo, now_ms(), 48_000, 1).unwrap();
            let response = play_test_sound_on(open, || true);
            assert_eq!(
                response,
                MicTestResponse {
                    ok: true,
                    reason: None,
                    readers: 1
                }
            );
            assert!(
                test_sound_active(),
                "the soundboard leaves the ring to the chime"
            );
            for _ in 0..2 {
                assert_eq!(
                    play_test_sound_on(open, || true),
                    MicTestResponse::refused("busy"),
                    "one chime at a time"
                );
            }

            let heard = apo_reads(&apo, &mut reader, Duration::from_millis(1_500));
            let peak = heard.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
            assert!(peak > 0.25 && peak <= TONE_AMPLITUDE + 1e-3, "peak {peak}");
            let loud = heard.iter().filter(|s| s.abs() > 0.01).count();
            let chime = usize::try_from(TestTone::new(48_000).samples()).unwrap();
            assert!(
                loud >= chime * 7 / 10 && loud <= chime,
                "{loud} loud samples for a chime of {chime}"
            );

            // Once played out, the microphone is free for the next chime.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                drop(apo_reads(&apo, &mut reader, Duration::from_millis(50)));
                let again = play_test_sound_on(|| Err(LinkError::NotFound), || true);
                if again.reason.as_deref() == Some("mic_idle") {
                    break;
                }
                assert!(Instant::now() < deadline, "still busy: {again:?}");
            }
            assert!(!test_sound_active(), "the ring is the soundboard's again");
        }
    }
}

#[cfg(not(windows))]
mod other {
    use std::path::Path;

    use serde_json::Value;

    use super::{build_view, MicRunResponse, MicSetupView, MicTestResponse};

    pub fn read_view(_helper: Option<&Path>) -> MicSetupView {
        build_view(Err("windows_only".to_owned()), Vec::new())
    }

    pub fn run(_helper: Option<&Path>, _payload: &Value, _parent: isize) -> MicRunResponse {
        MicRunResponse {
            ok: false,
            reason: Some("unavailable".to_owned()),
            view: read_view(None),
        }
    }

    pub fn play_test_sound() -> MicTestResponse {
        MicTestResponse::refused("unavailable")
    }

    /// No chime elsewhere than on Windows.
    pub fn test_sound_active() -> bool {
        false
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn elsewhere_than_windows_nothing_is_available() {
            let view = read_view(None);
            assert!(!view.available);
            assert_eq!(view.unavailable_reason.as_deref(), Some("windows_only"));
            let response = run(None, &serde_json::json!({ "action": "repair" }), 0);
            assert_eq!(
                (response.ok, response.reason.as_deref()),
                (false, Some("unavailable"))
            );
            assert_eq!(response.view, view);
            assert_eq!(play_test_sound(), MicTestResponse::refused("unavailable"));
            assert!(!test_sound_active());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lc_mic_setup::status::Installed;
    use serde_json::json;

    const ENDPOINT: &str = "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}";
    const SID: &str = "S-1-5-21-1004336348-1177238915-682003330-1001";

    fn device(id: &str, name: &str, default: bool) -> MicDevice {
        MicDevice {
            id: id.to_owned(),
            name: name.to_owned(),
            default,
        }
    }

    fn installed_status(registered: bool, version: Option<u32>) -> Status {
        Status {
            bundled_version: 2,
            registered,
            installed: Some(Installed {
                version,
                endpoint: Some(ENDPOINT.to_ascii_lowercase()),
                dll: None,
                disabled: false,
                backup: true,
            }),
            last_failure: None,
        }
    }

    #[test]
    fn the_bundled_helper_comes_before_a_development_build() {
        let resources = Path::new("res");
        let exe = Path::new("bin");
        assert_eq!(
            helper_candidates(Some(resources), Some(exe)),
            vec![
                resources.join("mic").join(HELPER_NAME),
                exe.join("mic").join(HELPER_NAME),
                exe.join(HELPER_NAME),
            ]
        );
        // An NSIS install has its resources next to the executable.
        assert_eq!(
            helper_candidates(Some(exe), Some(exe)),
            vec![exe.join("mic").join(HELPER_NAME), exe.join(HELPER_NAME)]
        );
        assert!(helper_candidates(None, None).is_empty());
    }

    #[test]
    fn an_installation_names_its_microphone_whatever_the_case_of_its_id() {
        let devices = vec![
            device(
                "{0.0.1.00000000}.{aaaaaaaa-0000-0000-0000-000000000000}",
                "Casque",
                true,
            ),
            device(ENDPOINT, "Shure MV7", false),
        ];
        let view = build_view(Ok(installed_status(true, Some(2))), devices.clone());
        assert!(view.available && view.installed && !view.needs_repair && !view.orphan);
        assert_eq!(view.endpoint_name.as_deref(), Some("Shure MV7"));
        assert_eq!(view.installed_version, Some(2));
        assert_eq!(view.bundled_version, Some(2));
        assert_eq!(view.devices, devices);
    }

    #[test]
    fn an_unplugged_microphone_has_no_name() {
        let view = build_view(Ok(installed_status(true, Some(2))), Vec::new());
        assert!(view.installed);
        assert_eq!(view.endpoint_name, None);
    }

    #[test]
    fn repair_and_orphans_come_from_the_status() {
        assert!(build_view(Ok(installed_status(true, Some(1))), Vec::new()).needs_repair);
        assert!(build_view(Ok(installed_status(false, Some(2))), Vec::new()).needs_repair);
        let orphan = Status {
            bundled_version: 2,
            registered: true,
            installed: None,
            last_failure: None,
        };
        let view = build_view(Ok(orphan), Vec::new());
        assert!(view.orphan && !view.installed && !view.needs_repair);
        let nothing = Status {
            bundled_version: 2,
            registered: false,
            installed: None,
            last_failure: None,
        };
        let view = build_view(Ok(nothing), Vec::new());
        assert!(view.available && !view.orphan && !view.installed);
    }

    #[test]
    fn without_a_helper_the_section_is_unavailable_but_lists_the_microphones() {
        let devices = vec![device(ENDPOINT, "Micro", true)];
        let view = build_view(Err("missing_helper".to_owned()), devices.clone());
        assert!(!view.available && !view.installed);
        assert_eq!(view.unavailable_reason.as_deref(), Some("missing_helper"));
        assert_eq!(view.devices, devices);
    }

    #[test]
    fn the_status_is_read_only_from_its_two_exit_codes() {
        let text = installed_status(true, Some(2)).to_text();
        assert_eq!(
            status_from_output(Some(0), &text),
            Ok(installed_status(true, Some(2)))
        );
        let empty = Status {
            bundled_version: 2,
            registered: false,
            installed: None,
            last_failure: None,
        };
        assert_eq!(status_from_output(Some(4), &empty.to_text()), Ok(empty));
        for code in [None, Some(1), Some(3), Some(7)] {
            assert_eq!(
                status_from_output(code, &text),
                Err("status_failed".to_owned()),
                "{code:?}"
            );
        }
        assert_eq!(
            status_from_output(Some(0), "garbage"),
            Err("status_failed".to_owned())
        );
    }

    #[test]
    fn only_a_failure_of_this_run_is_reported() {
        use lc_mic_setup::status::LastFailure;
        let started = 1_765_000_000;
        let mut status = installed_status(true, Some(2));
        assert_eq!(failure_since(&status, started), None, "no failure");
        for (at, reported) in [
            (started - 60, false),
            (started - 1, false),
            (started, true),
            (started + 3, true),
        ] {
            status.last_failure = Some(LastFailure::new(at, "Files: icacls refused"));
            assert_eq!(
                failure_since(&status, started),
                reported.then_some("Files: icacls refused"),
                "recorded at {at}"
            );
        }
    }

    #[test]
    fn install_takes_a_capture_endpoint_and_the_user_sid() {
        let command = command_for(
            &json!({ "action": "install", "endpoint": ENDPOINT }),
            || Some(SID.to_owned()),
        );
        assert_eq!(
            command,
            Ok(Command::Install {
                endpoint: parse_endpoint(ENDPOINT).unwrap(),
                sid: SID.to_owned()
            })
        );
        assert_eq!(
            command_for(&json!({ "action": "install" }), || Some(SID.to_owned())),
            Err("bad_endpoint")
        );
        assert_eq!(
            command_for(
                &json!({ "action": "install", "endpoint": "{0.0.0.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}" }),
                || Some(SID.to_owned())
            ),
            Err("bad_endpoint"),
            "a render endpoint is refused"
        );
        assert_eq!(
            command_for(
                &json!({ "action": "install", "endpoint": ENDPOINT }),
                || None
            ),
            Err("no_user")
        );
        assert_eq!(
            command_for(
                &json!({ "action": "install", "endpoint": ENDPOINT }),
                || Some("S-1-5-21-1)(A;;GA;;;WD".to_owned())
            ),
            Err("no_user"),
            "a SID is pasted into SDDL: nothing else passes"
        );
    }

    #[test]
    fn the_sid_is_only_asked_for_an_installation() {
        for action in ["repair", "uninstall", "disable", "enable"] {
            let command = command_for(&json!({ "action": action }), || {
                panic!("SID asked for {action}")
            });
            assert!(command.is_ok(), "{action}");
        }
    }

    #[test]
    fn other_payloads_are_refused() {
        let sid = || Some(SID.to_owned());
        assert_eq!(
            command_for(&json!({ "action": "format" }), sid),
            Err("bad_request")
        );
        assert_eq!(command_for(&json!({}), sid), Err("bad_request"));
        assert_eq!(command_for(&json!("install"), sid), Err("bad_request"));
        assert_eq!(
            command_for(&json!({ "action": "repair", "endpoint": ENDPOINT }), sid),
            Err("bad_request")
        );
        assert_eq!(
            command_for(
                &json!({ "action": "install", "endpoint": ENDPOINT, "args": "--x" }),
                sid
            ),
            Err("bad_request")
        );
    }

    #[test]
    fn every_exit_code_has_its_reason_and_unknown_codes_are_crashes() {
        assert_eq!(reason_for_exit(0), None);
        assert_eq!(
            reason_for_exit(Exit::NotElevated.code()),
            Some("not_elevated")
        );
        assert_eq!(
            reason_for_exit(Exit::NotInstalled.code()),
            Some("not_installed")
        );
        assert_eq!(
            reason_for_exit(Exit::BadEndpoint.code()),
            Some("bad_endpoint")
        );
        assert_eq!(
            reason_for_exit(Exit::MissingDll.code()),
            Some("missing_dll")
        );
        assert_eq!(reason_for_exit(Exit::Registry.code()), Some("registry"));
        assert_eq!(reason_for_exit(Exit::Files.code()), Some("files"));
        assert_eq!(reason_for_exit(Exit::Services.code()), Some("services"));
        assert_eq!(reason_for_exit(Exit::Usage.code()), Some("failed"));
        assert_eq!(reason_for_exit(1), Some("crashed"));
        assert_eq!(reason_for_exit(-1_073_741_819), Some("crashed"));
    }

    #[test]
    fn the_chime_lasts_two_notes_and_stays_under_its_peak() {
        for rate in [8_000, 44_100, 48_000, 96_000] {
            let mut tone = TestTone::new(rate);
            let expected = u64::from(rate) * 700 / 1000;
            assert_eq!(u64::from(tone.samples()), expected, "{rate}");
            let samples: Vec<f32> = (0..tone.samples()).map(|_| tone.next_sample()).collect();
            assert!(tone.done());
            assert_eq!(tone.next_sample(), 0.0, "silence once done");
            let peak = samples.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
            assert!(peak <= TONE_AMPLITUDE, "{rate}: {peak}");
            assert!(
                peak > TONE_AMPLITUDE * 0.9,
                "{rate}: the chime is audible ({peak})"
            );
        }
    }

    #[test]
    fn each_note_fades_in_and_out_without_a_click() {
        let rate = 48_000;
        let mut tone = TestTone::new(rate);
        let samples: Vec<f32> = (0..tone.samples()).map(|_| tone.next_sample()).collect();
        let note = (rate * TONE_NOTE_MS / 1000) as usize;
        // The first and last sample of each note are silent, and no step
        // between two samples is larger than a full-amplitude sine allows.
        for start in [0, note] {
            assert_eq!(samples[start], 0.0);
            assert_eq!(samples[start + note - 1], 0.0);
        }
        let max_step = TONE_AMPLITUDE * std::f32::consts::TAU * TONE_NOTES_HZ[1] / rate as f32;
        for pair in samples.windows(2) {
            assert!((pair[1] - pair[0]).abs() <= max_step * 1.01, "{pair:?}");
        }
    }

    #[test]
    fn each_note_sounds_at_its_pitch() {
        let rate = 48_000;
        let mut tone = TestTone::new(rate);
        let samples: Vec<f32> = (0..tone.samples()).map(|_| tone.next_sample()).collect();
        let note = (rate * TONE_NOTE_MS / 1000) as usize;
        for (index, frequency) in TONE_NOTES_HZ.iter().enumerate() {
            let part = &samples[index * note..(index + 1) * note];
            let cycles = part
                .windows(2)
                .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
                .count() as f32;
            let expected = frequency * TONE_NOTE_MS as f32 / 1000.0;
            assert!(
                (cycles - expected).abs() <= 2.0,
                "{frequency} Hz: {cycles} cycles, {expected} expected"
            );
        }
    }

    #[test]
    fn the_helper_is_found_where_the_installer_puts_it() {
        let resources = tempfile::tempdir().unwrap();
        let helper = resources.path().join(RESOURCE_DIR).join(HELPER_NAME);
        std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
        std::fs::write(&helper, b"").unwrap();
        assert_eq!(find_helper(Some(resources.path())), Some(helper));
    }
}
