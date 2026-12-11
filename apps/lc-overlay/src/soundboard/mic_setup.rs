//! Microphone set-up of the soundboard (settings « Micro (soundboard) »).
//!
//! The APO is installed on the capture endpoints the member ticks by
//! `lc-mic-setup`, which the overlay ships in its `mic/` resource folder and
//! runs elevated (one UAC prompt and one audio engine restart per change,
//! whatever the number of microphones). The board reads the state with
//! `lc-mic-setup status`, run without elevation, and lists the microphones
//! itself (the unplugged ones too, when the APO is on them). The test
//! sound is a short chime produced into the APO's shared section, so the
//! user hears in Discord (or any application using the microphone) that the
//! set-up works.
//!
//! The Windows calls live in `lc-win-audio`; this module keeps the overlay
//! free of `unsafe` and holds the logic the tests drive on every OS.

use std::path::{Path, PathBuf};

use lc_mic_setup::cli::{parse_args, parse_endpoint, Command, Exit, MAX_ENDPOINTS};
use lc_mic_setup::status::{Phase, Progress, Status};
use lc_win_audio::DeviceState;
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

/// A microphone Windows knows, plugged in or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownMic {
    /// `{0.0.1.00000000}.{guid}`, as `IMMDevice::GetId` gives it.
    pub id: String,
    pub name: String,
    /// The default recording device.
    pub default: bool,
    pub state: DeviceState,
}

/// One microphone of the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicDevice {
    pub id: String,
    pub name: String,
    pub default: bool,
    /// Its effect list names the APO.
    pub equipped: bool,
    /// Equipped, but the APO was never seen running on it (unplugged
    /// during the check…): checked again at the next « Appliquer » or
    /// « Réparer » that reaches it.
    pub unchecked: bool,
    /// The APO was installed on it and Windows took it off (driver
    /// update): « Réparer » puts it back.
    pub lost: bool,
    /// Windows ran no effect on it when the APO was installed on it: the
    /// helper put it back as it was, and it cannot be ticked while its
    /// driver stays the same.
    pub refused: bool,
    /// Windows ran no effect on it at its last try, but gave no driver to
    /// tie the refusal to: it cannot last. Labelled as refused, its box
    /// stays, and ticking it tries it again.
    pub retry: bool,
    /// Equipped, opened at the check, and no reader of the APO showed
    /// anywhere: nothing proves Windows refuses it, nothing proves the APO
    /// runs. The voice is not heard on it; « Réparer » tries it once more.
    pub silent: bool,
    /// The same, again after a repair under the same driver: nothing calls
    /// for another one.
    pub silent_again: bool,
    /// Not plugged in, or not known to Windows: listed only when it is
    /// equipped or lost.
    pub unplugged: bool,
    /// Turned off in the sound settings of Windows: listed only when it is
    /// equipped or lost.
    pub disabled: bool,
}

/// Name of a microphone the APO is on that Windows does not list.
pub const UNKNOWN_MIC_NAME: &str = "Micro inconnu";

/// What the settings section and the Soundboard tab's banner show.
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
    /// Our installation record is there.
    pub installed: bool,
    /// Version of the installed APO.
    pub installed_version: Option<u32>,
    /// The kill switch is on: the APO passes the microphones through.
    pub disabled: bool,
    /// « Réparer » is needed (class missing, older DLL, a microphone
    /// Windows took the APO from).
    pub needs_repair: bool,
    /// A registration or microphones carrying the APO are left without an
    /// installation record: « Tout retirer » cleans them.
    pub orphan: bool,
    /// The active microphones, and the unplugged or disabled ones that are
    /// equipped or lost, in the order Windows lists them.
    pub devices: Vec<MicDevice>,
    /// How many microphones can carry the APO at once (the helper refuses
    /// more).
    pub max_microphones: usize,
    /// The microphone the level meter opens for « Suivre ma voix »
    /// ([`voice_mic`]), when one of the equipped can be heard.
    pub voice_endpoint: Option<String>,
}

/// Builds the view from the helper's status (or why it is not available)
/// and the microphones Windows knows.
pub fn build_view(status: Result<Status, String>, known: Vec<KnownMic>) -> MicSetupView {
    let status = match status {
        Ok(status) => status,
        Err(reason) => {
            return MicSetupView {
                unavailable_reason: Some(reason),
                devices: known
                    .into_iter()
                    .filter(|mic| mic.state == DeviceState::Active)
                    .map(listed)
                    .collect(),
                ..MicSetupView::default()
            };
        }
    };
    let names = |list: &[String], id: &str| list.iter().any(|known| same_endpoint(known, id));
    let mut devices: Vec<MicDevice> = known
        .iter()
        .map(|mic| {
            let equipped = names(&status.endpoints, &mic.id);
            MicDevice {
                equipped,
                unchecked: equipped && names(&status.unchecked, &mic.id),
                lost: names(&status.lost, &mic.id),
                refused: names(&status.refused, &mic.id),
                retry: names(&status.refused_retry, &mic.id),
                silent: equipped && names(&status.silent, &mic.id),
                silent_again: equipped && names(&status.silent_again, &mic.id),
                ..listed(mic.clone())
            }
        })
        .filter(|device| !(device.unplugged || device.disabled) || device.equipped || device.lost)
        .collect();
    // A microphone the APO is on but Windows does not list (the list
    // failed) is still shown: the board must not believe it is off.
    for (list, lost) in [(&status.endpoints, false), (&status.lost, true)] {
        for id in list {
            if !known.iter().any(|mic| same_endpoint(&mic.id, id))
                && !devices.iter().any(|device| same_endpoint(&device.id, id))
            {
                devices.push(MicDevice {
                    id: id.clone(),
                    name: UNKNOWN_MIC_NAME.to_owned(),
                    default: false,
                    equipped: !lost,
                    unchecked: !lost && names(&status.unchecked, id),
                    lost,
                    refused: false,
                    retry: false,
                    silent: !lost && names(&status.silent, id),
                    silent_again: !lost && names(&status.silent_again, id),
                    unplugged: true,
                    disabled: false,
                });
            }
        }
    }
    let installed = status.installed.as_ref();
    let voice_endpoint = voice_mic(&devices).map(|device| device.id.clone());
    MicSetupView {
        available: true,
        unavailable_reason: None,
        bundled_version: Some(status.bundled_version),
        installed: installed.is_some(),
        installed_version: installed.and_then(|i| i.version),
        disabled: installed.is_some_and(|i| i.disabled),
        needs_repair: status.needs_repair(),
        orphan: installed.is_none() && (status.registered || !status.endpoints.is_empty()),
        devices,
        max_microphones: MAX_ENDPOINTS,
        voice_endpoint,
    }
}

/// The microphone « Suivre ma voix » listens to, among those the APO is on
/// that are plugged in and enabled in Windows, never one Windows refused
/// nor one the APO never started on (silent): it would not carry the
/// soundboard there. Windows' default microphone
/// when it is one of them, else the first of them in the order Windows
/// lists them; `None` when none can be heard. The level meter holds it open
/// so that the APO's tap carries the voice; the gain it learns goes to
/// every equipped microphone.
pub fn voice_mic(devices: &[MicDevice]) -> Option<&MicDevice> {
    let heard = |device: &&MicDevice| {
        device.equipped
            && !device.refused
            && !device.silent
            && !device.silent_again
            && !device.unplugged
            && !device.disabled
    };
    let mut candidates = devices.iter().filter(heard);
    let first = candidates.clone().next();
    candidates.find(|device| device.default).or(first)
}

/// The microphone the APO's tap is asked to carry, as the view names it:
/// the [`lc_mic_ring::endpoint_key`] of the microphone the voice is heard
/// on (`voice_endpoint`), 0 when none is; `None` when the view knows
/// nothing of the microphones (the helper failed).
pub fn voice_key(view: &MicSetupView) -> Option<u64> {
    if view.unavailable_reason.is_some() {
        return None;
    }
    Some(
        view.voice_endpoint
            .as_deref()
            .map_or(0, lc_mic_ring::endpoint_key),
    )
}

/// Windows' default microphone `default` while an APO stream runs on it:
/// one of the live readers `live` ([`lc_mic_ring::live_readers`]) reads
/// it, so the component is on it. The microphone the voice thread follows
/// whenever there is one, and the one the meter opens while the helper's
/// view is missing.
pub fn equipped_default<'a>(
    default: Option<&'a str>,
    live: &lc_mic_ring::LiveSlots,
) -> Option<&'a str> {
    default.filter(|id| {
        let key = lc_mic_ring::endpoint_key(id);
        live.iter().flatten().any(|reader| reader.endpoint == key)
    })
}

/// `mic` as the list shows it, carrying nothing of ours.
fn listed(mic: KnownMic) -> MicDevice {
    MicDevice {
        id: mic.id,
        name: mic.name,
        default: mic.default,
        equipped: false,
        unchecked: false,
        lost: false,
        refused: false,
        retry: false,
        silent: false,
        silent_again: false,
        unplugged: mic.state == DeviceState::Absent,
        disabled: mic.state == DeviceState::Disabled,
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

/// The first phase of a run the board is told, before the UAC prompt; the
/// helper's own follow (`Phase::name`).
pub const PHASE_CONSENT: &str = "consent";

/// The phase of a run to tell the board, read from the helper's progress
/// (`read`) during a run started at `started` (seconds since the Unix
/// epoch), the board told `last` already: `None` when it says nothing new
/// (no progress, one of an earlier run, the same phase).
pub fn next_phase(last: Option<Phase>, read: Option<Progress>, started: u64) -> Option<Phase> {
    read.filter(|progress| progress.at >= started)
        .map(|progress| progress.phase)
        .filter(|phase| last != Some(*phase))
}

/// How often the elevated helper's progress is read.
const PROGRESS_POLL: std::time::Duration = std::time::Duration::from_millis(150);

/// Runs `elevated` (the helper's run, blocking) while a thread tells
/// `progress` each new phase `read` gives (the helper's progress, from the
/// registry) for a run started at `started`. Without that thread, the run
/// goes on untold.
pub fn following<T>(
    started: u64,
    progress: &(dyn Fn(&'static str) + Sync),
    read: &(dyn Fn() -> Option<Progress> + Sync),
    elevated: impl FnOnce() -> T,
) -> T {
    use std::sync::atomic::{AtomicBool, Ordering};
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = std::thread::Builder::new()
            .name("lc-mic-setup-progress".into())
            .spawn_scoped(scope, || {
                let mut last = None;
                while !done.load(Ordering::Acquire) {
                    if let Some(phase) = next_phase(last, read(), started) {
                        progress(phase.name());
                        last = Some(phase);
                    }
                    std::thread::sleep(PROGRESS_POLL);
                }
            });
        let result = elevated();
        done.store(true, Ordering::Release);
        if let Ok(watcher) = watcher {
            let _joined = watcher.join();
        }
        result
    })
}

/// Payload of `mic_setup_run`: `endpoints` only with `install`, the
/// microphones the APO must be on afterwards (the others are put back).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MicRunPayload {
    pub action: String,
    #[serde(default)]
    pub endpoints: Option<Vec<String>>,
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
        if payload.endpoints.is_some() {
            Err("bad_request")
        } else {
            Ok(command)
        }
    };
    match payload.action.as_str() {
        "install" => {
            let ids = payload.endpoints.as_deref().unwrap_or_default();
            let endpoints = ids
                .iter()
                .map(|id| parse_endpoint(id))
                .collect::<Option<Vec<_>>>()
                .filter(|endpoints| !endpoints.is_empty())
                .ok_or("bad_endpoint")?;
            if endpoints.len() > MAX_ENDPOINTS {
                return Err("too_many");
            }
            let sid = sid()
                .filter(|sid| lc_mic_ring::is_valid_sid(sid))
                .ok_or("no_user")?;
            let command = Command::Install { endpoints, sid };
            // What the helper will refuse (the same microphone twice) is
            // refused here, before the UAC prompt.
            parse_args(&command.to_args()).map_err(|_| "bad_request")?;
            Ok(command)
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
        Some(Exit::NotLoaded) => Some("not_loaded"),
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
    /// `bad_endpoint`, `too_many`, `no_user`, `failed` or a reason of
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
    /// `incompatible` (a section under our name that fails the layout
    /// check: another APO of the same version's name, a damaged one) or
    /// `failed`. An APO of an older version has a section of its own name:
    /// `mic_idle`, and the view asks for the repair.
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
pub use platform::{play_test_sound, read_view, read_view_until, run};

#[cfg(all(windows, test))]
pub(crate) use platform::{fake_helper, stuck_helper};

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
    use std::time::{Duration, Instant};

    use lc_mic_ring::{beat, produce, set_gain, set_voice_muted, LiveSlot};
    use lc_win_audio::{
        capture_devices, current_user_sid, machine_string, now_ms, run_elevated, Elevated,
        LinkError, MicLink,
    };
    use serde_json::Value;

    use lc_mic_setup::status::{unix_now, Progress, Status, PROGRESS_KEY, VALUE_PROGRESS};

    use super::{
        build_view, command_for, failure_since, following, reason_for_exit, status_from_output,
        KnownMic, MicRunResponse, MicSetupView, MicTestResponse, TestTone, PHASE_CONSENT,
    };

    /// `CREATE_NO_WINDOW`: `status` runs without flashing a console.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// The helper's `status` is given up after this long, the helper
    /// killed (it reads the registry and the microphones: well under a
    /// second).
    pub const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
    /// How often a running helper is checked: its end, or the give-up.
    const STATUS_CHECK: Duration = Duration::from_millis(20);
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

    fn devices() -> Vec<KnownMic> {
        match capture_devices() {
            Ok(devices) => devices
                .into_iter()
                .map(|device| KnownMic {
                    id: device.id,
                    name: device.name,
                    default: device.default,
                    state: device.state,
                })
                .collect(),
            Err(error) => {
                tracing::warn!(%error, "liste des micros impossible");
                Vec::new()
            }
        }
    }

    /// Runs `command` to its end: its exit code and what it printed.
    /// `None` once `give_up` says so or `timeout` passed: the process is
    /// killed then, and what it printed is not waited for.
    fn run_bounded(
        command: &mut std::process::Command,
        timeout: Duration,
        give_up: &dyn Fn() -> bool,
    ) -> std::io::Result<Option<(Option<i32>, Vec<u8>)>> {
        use std::io::Read as _;
        use std::process::Stdio;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let kill = |child: &mut std::process::Child| {
            let _killed = child.kill();
            let _waited = child.wait();
        };
        // Read beside the wait: a helper that prints more than the pipe
        // holds would stall until killed.
        let mut stdout = child.stdout.take();
        let reader = std::thread::Builder::new()
            .name("lc-mic-setup-status".into())
            .spawn(move || {
                let mut printed = Vec::new();
                if let Some(stdout) = stdout.as_mut() {
                    let _read = stdout.read_to_end(&mut printed);
                }
                printed
            });
        let reader = match reader {
            Ok(reader) => reader,
            Err(error) => {
                kill(&mut child);
                return Err(error);
            }
        };
        let until = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Ok(Some((status.code(), reader.join().unwrap_or_default())));
                }
                Ok(None) if !give_up() && Instant::now() < until => {
                    std::thread::sleep(STATUS_CHECK);
                }
                // The reader ends once the killed helper's pipe closes.
                Ok(None) => {
                    kill(&mut child);
                    return Ok(None);
                }
                Err(error) => {
                    kill(&mut child);
                    return Err(error);
                }
            }
        }
    }

    /// `lc-mic-setup status`, or why it is not available; given up (the
    /// helper killed) once `give_up` says so or after [`STATUS_TIMEOUT`].
    /// Blocking.
    fn read_status(helper: Option<&Path>, give_up: &dyn Fn() -> bool) -> Result<Status, String> {
        let helper = helper.ok_or_else(|| "missing_helper".to_owned())?;
        let mut command = std::process::Command::new(helper);
        command.arg("status").creation_flags(CREATE_NO_WINDOW);
        match run_bounded(&mut command, STATUS_TIMEOUT, give_up) {
            Ok(Some((code, stdout))) => status_from_output(code, &String::from_utf8_lossy(&stdout)),
            Ok(None) => {
                tracing::warn!("lc-mic-setup status abandonné (délai dépassé ou arrêt)");
                Err("status_failed".to_owned())
            }
            Err(error) => {
                tracing::warn!(%error, "lc-mic-setup status impossible");
                Err("status_failed".to_owned())
            }
        }
    }

    /// The section's view: helper status plus the microphones Windows
    /// knows. Blocking (runs the helper, for [`STATUS_TIMEOUT`] at most).
    pub fn read_view(helper: Option<&Path>) -> MicSetupView {
        read_view_until(helper, &|| false)
    }

    /// [`read_view`], the helper given up (killed) as soon as `give_up`
    /// says so: the view then says it failed.
    pub fn read_view_until(helper: Option<&Path>, give_up: &dyn Fn() -> bool) -> MicSetupView {
        build_view(read_status(helper, give_up), devices())
    }

    /// A stand-in helper: a batch file printing `stdout` and exiting with
    /// `code`.
    #[cfg(test)]
    pub(crate) fn fake_helper(dir: &Path, stdout: &[&str], code: i32) -> std::path::PathBuf {
        let mut script = String::from("@echo off\r\n");
        for line in stdout {
            script.push_str(&format!("echo {line}\r\n"));
        }
        script.push_str(&format!("exit /b {code}\r\n"));
        let path = dir.join(format!("helper-{code}.cmd"));
        std::fs::write(&path, script).expect("the stand-in helper written");
        path
    }

    /// A stand-in helper that never answers: it counts in `beat.txt`
    /// beside it, for ten seconds or so (a few thousand turns), then ends:
    /// a test that fails leaves no process behind for long.
    #[cfg(test)]
    pub(crate) fn stuck_helper(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("helper-stuck.cmd");
        let script = "@echo off\r\nset n=0\r\n:again\r\nset /a n+=1\r\n\
            >\"%~dp0beat.txt\" echo %n%\r\nif %n% lss 4000 goto again\r\n";
        std::fs::write(&path, script).expect("the stand-in helper written");
        path
    }

    /// Runs the helper elevated for a `mic_setup_run` payload. Blocking
    /// (waits for the UAC prompt and the audio service restart); `progress`
    /// is told each phase of the run: `consent` (the UAC prompt), then the
    /// helper's (`lc_mic_setup::status::Phase`).
    pub fn run(
        helper: Option<&Path>,
        payload: &Value,
        parent: isize,
        progress: &(dyn Fn(&'static str) + Sync),
    ) -> MicRunResponse {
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
        progress(PHASE_CONSENT);
        let read = || {
            machine_string(PROGRESS_KEY, VALUE_PROGRESS)
                .and_then(|value| Progress::from_value(&value))
        };
        let elevated = following(started, progress, &read, || {
            run_elevated(helper, &command.to_args(), parent)
        });
        match elevated {
            Ok(Elevated::Cancelled) => respond(Some("cancelled")),
            Ok(Elevated::Exited(code)) => {
                let Some(reason) = reason_for_exit(code) else {
                    return respond(None);
                };
                // The elevated helper's output is lost: it records why it
                // failed, and `status` reads it back.
                let status = read_status(Some(helper), &|| false);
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
        play_test_sound_on(MicLink::open, others_use_the_microphones)
    }

    /// Another process than this overlay has one of the microphones the
    /// `live` readers serve open and started. The overlay's own streams
    /// (the replay recorder, the meter) keep the component running but hear
    /// no chime. When the microphones or their sessions cannot be listed,
    /// the chime is tried anyway.
    fn others_use_the_microphones(live: &[LiveSlot]) -> bool {
        let ids: Vec<String> = match capture_devices() {
            Ok(devices) => devices.into_iter().map(|device| device.id).collect(),
            Err(error) => {
                tracing::debug!(%error, "micros illisibles");
                return true;
            }
        };
        others_use(
            live,
            &ids,
            std::process::id(),
            |id| match lc_win_audio::capture_sessions(id) {
                Ok(sessions) => Some(
                    sessions
                        .iter()
                        .map(|session| (session.pid, session.active))
                        .collect(),
                ),
                Err(error) => {
                    tracing::debug!(%error, "sessions du micro illisibles");
                    None
                }
            },
        )
    }

    /// Whether a process other than `own` uses one of the microphones the
    /// `live` readers serve, `ids` being those Windows knows and `sessions`
    /// the capture sessions of one, `(pid, started)` (`None`: not listed).
    /// A reader of a microphone not found, or sessions not listed, count as
    /// used.
    fn others_use(
        live: &[LiveSlot],
        ids: &[String],
        own: u32,
        mut sessions: impl FnMut(&str) -> Option<Vec<(u32, bool)>>,
    ) -> bool {
        live.iter().any(|slot| {
            let Some(id) = ids
                .iter()
                .find(|id| lc_mic_ring::endpoint_key(id) == slot.endpoint)
            else {
                return true;
            };
            sessions(id).is_none_or(|list| list.iter().any(|&(pid, started)| started && pid != own))
        })
    }

    /// [`play_test_sound`] in the section `open` gives, `others` saying
    /// whether another process uses one of the microphones of the live
    /// readers: the tests give a `LocalSection` of their own, never the
    /// PC's microphone.
    fn play_test_sound_on(
        open: impl FnOnce() -> Result<MicLink, LinkError>,
        others: impl FnOnce(&[LiveSlot]) -> bool,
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
        let view = link.view();
        set_gain(&view, 1.0);
        set_voice_muted(&view, false);
        let live: Vec<LiveSlot> = beat(&view, now_ms()).into_iter().flatten().collect();
        if live.is_empty() || !others(&live) {
            return MicTestResponse::refused("mic_idle");
        }
        let readers = u32::try_from(live.len()).unwrap_or(u32::MAX);
        let spawned = std::thread::Builder::new()
            .name("mic-test-sound".into())
            .spawn(move || {
                let _testing = testing;
                play(&link, &live);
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

    /// Feeds the chime to every reader live when it started, each at its
    /// own rate, then marks them idle and stops beating; the APO plays what
    /// is queued, then passes the microphone again.
    fn play(link: &MicLink, readers: &[LiveSlot]) {
        let view = link.view();
        let mut tones: Vec<(LiveSlot, TestTone)> = readers
            .iter()
            .map(|&slot| (slot, TestTone::new(slot.rate)))
            .collect();
        loop {
            let live = beat(&view, now_ms());
            // A reader gone (the application closed the microphone) or
            // replaced by another: its chime stops there rather than play
            // later or at the wrong pitch.
            tones.retain(|(slot, _)| live.contains(&Some(*slot)));
            let mut playing = false;
            for (slot, tone) in &mut tones {
                let lead = u64::from(slot.rate) * LEAD_MS / 1000;
                let more = !tone.done();
                produce(&view, *slot, lead, more, || tone.next_sample());
                playing |= more;
            }
            if !playing {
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
        use lc_win_audio::{DeviceState, LocalSection};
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

        #[test]
        fn the_view_reads_the_helper_and_lists_the_microphones() {
            // Nothing is equipped: only the plugged microphones are listed.
            let listed: Vec<String> = capture_devices()
                .unwrap()
                .into_iter()
                .filter(|device| device.state == DeviceState::Active)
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

        /// What a stuck helper counted, if anything yet.
        fn beats(dir: &Path) -> Option<String> {
            std::fs::read_to_string(dir.join("beat.txt"))
                .ok()
                .filter(|beat| !beat.trim().is_empty())
        }

        /// The stuck helper was killed (and waited for): it counts no more.
        fn assert_killed(dir: &Path) {
            let before = beats(dir);
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(100));
                assert_eq!(beats(dir), before, "the helper still runs");
            }
        }

        fn status_of(helper: &Path) -> std::process::Command {
            let mut command = std::process::Command::new(helper);
            command.arg("status").creation_flags(CREATE_NO_WINDOW);
            command
        }

        /// A helper that never answers is given up once told (the voice
        /// thread stopping) or once its time is over, and killed at once.
        #[test]
        fn a_helper_that_never_answers_is_killed_when_given_up_or_late() {
            let temp = tempfile::tempdir().unwrap();
            let helper = stuck_helper(temp.path());
            // Told once it counts: it runs, and never answers.
            let told_at = std::cell::Cell::new(None);
            let told = || {
                if told_at.get().is_none() && beats(temp.path()).is_some() {
                    told_at.set(Some(Instant::now()));
                }
                told_at.get().is_some()
            };
            let ran = run_bounded(&mut status_of(&helper), Duration::from_secs(60), &told);
            assert!(matches!(ran, Ok(None)), "{ran:?}");
            let late = told_at.get().expect("told").elapsed();
            assert!(late < Duration::from_secs(1), "given up {late:?} after");
            assert_killed(temp.path());
            std::fs::remove_file(temp.path().join("beat.txt")).unwrap();
            let started = Instant::now();
            let ran = run_bounded(&mut status_of(&helper), Duration::from_millis(300), &|| {
                false
            });
            let took = started.elapsed();
            assert!(matches!(ran, Ok(None)), "{ran:?}");
            assert!(
                (Duration::from_millis(300)..Duration::from_secs(2)).contains(&took),
                "given up after {took:?}"
            );
            assert_killed(temp.path());
        }

        /// A helper that prints a lot is read to its end: it never stalls on
        /// a full pipe until its time is over.
        #[test]
        fn a_helper_that_prints_a_lot_is_read_to_its_end() {
            let temp = tempfile::tempdir().unwrap();
            let helper = temp.path().join("helper-long.cmd");
            let script = "@echo off\r\nfor /l %%i in (1,1,3000) do \
                echo line %%i of a status long enough to fill any pipe\r\nexit /b 3\r\n";
            std::fs::write(&helper, script).unwrap();
            let ran = run_bounded(&mut status_of(&helper), Duration::from_secs(10), &|| false);
            let Ok(Some((code, stdout))) = ran else {
                panic!("{ran:?}");
            };
            assert_eq!(code, Some(3));
            let stdout = String::from_utf8(stdout).unwrap();
            assert_eq!(stdout.lines().count(), 3000);
            assert!(stdout.lines().last().unwrap().starts_with("line 3000 "));
        }

        #[test]
        fn a_run_is_refused_before_any_elevation_when_it_cannot_go_on() {
            let _flags = FLAGS.lock().unwrap_or_else(PoisonError::into_inner);
            let uninstall = json!({ "action": "uninstall" });
            let told = Mutex::new(Vec::new());
            let progress = |phase: &'static str| told.lock().unwrap().push(phase);
            let response = run(None, &uninstall, 0, &progress);
            assert_eq!(
                (response.ok, response.reason.as_deref()),
                (false, Some("unavailable"))
            );
            assert_eq!(
                response.view.unavailable_reason.as_deref(),
                Some("missing_helper")
            );
            let response = run(
                Some(&nowhere()),
                &json!({ "action": "format" }),
                0,
                &progress,
            );
            assert_eq!(response.reason.as_deref(), Some("bad_request"));
            let _running = Flag::take(&RUNNING).unwrap();
            for _ in 0..2 {
                let response = run(Some(&nowhere()), &uninstall, 0, &progress);
                assert_eq!(
                    response.reason.as_deref(),
                    Some("busy"),
                    "one run at a time"
                );
            }
            assert!(
                told.lock().unwrap().is_empty(),
                "no prompt, no progress: {told:?}"
            );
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
                    play_test_sound_on(|| Err(error), |_| true),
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
            apo_reads_all(apo, &mut [(reader, 48_000)], duration).remove(0)
        }

        /// [`apo_reads`] for several streams at once, each at its rate.
        fn apo_reads_all(
            apo: &lc_mic_ring::View<'_>,
            readers: &mut [(&mut Reader, u32)],
            duration: Duration,
        ) -> Vec<Vec<f32>> {
            let start = Instant::now();
            let mut heard = vec![Vec::new(); readers.len()];
            while start.elapsed() < duration {
                let ms = start.elapsed().as_millis();
                for ((reader, rate), heard) in readers.iter_mut().zip(&mut heard) {
                    let due = usize::try_from(ms * u128::from(*rate) / 1000).unwrap();
                    let most = *rate as usize / 100;
                    while heard.len() < due {
                        let mut block = vec![0.0f32; (due - heard.len()).min(most)];
                        let _block = process_block(apo, reader, now_ms(), &mut block);
                        heard.extend_from_slice(&block);
                    }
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
            let mut reader = Reader::claim(&apo, now_ms(), std::process::id(), 48_000, 1).unwrap();
            assert!(play_test_sound_on(open, |_| true).ok);
            drop(apo_reads(&apo, &mut reader, Duration::from_millis(100)));
            reader.release(&apo);

            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let again = play_test_sound_on(|| Err(LinkError::NotFound), |_| true);
                if again.reason.as_deref() == Some("mic_idle") {
                    break;
                }
                assert!(Instant::now() < deadline, "still busy: {again:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut later = Reader::claim(&apo, now_ms(), std::process::id(), 48_000, 1).unwrap();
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
            let mut reader = Reader::claim(&apo, now_ms(), std::process::id(), 48_000, 1).unwrap();
            assert_eq!(
                play_test_sound_on(open, |_| false),
                MicTestResponse::refused("mic_idle")
            );
            assert!(!test_sound_active(), "the ring stays the soundboard's");
            let heard = apo_reads(&apo, &mut reader, Duration::from_millis(300));
            assert!(heard.iter().all(|&s| s == 0.0), "a chime played");
            reader.release(&apo);
        }

        /// The component may be on several microphones: the chime is heard
        /// when another process uses one of those its APO runs on (its
        /// live readers), whichever. A microphone not found, or sessions
        /// not listed, try the chime anyway.
        #[test]
        fn the_chime_is_heard_when_another_process_uses_one_of_the_microphones() {
            const HEADSET: &str = "{0.0.1.00000000}.{AAAAAAAA-0000-0000-0000-000000000000}";
            const CAM: &str = "{0.0.1.00000000}.{CCCCCCCC-0000-0000-0000-000000000000}";
            const OWN: u32 = 7;
            let slot = |endpoint| LiveSlot {
                index: 0,
                lease: 1,
                rate: 48_000,
                endpoint,
            };
            let ids = [HEADSET.to_owned(), CAM.to_owned()];
            let headset = slot(lc_mic_ring::endpoint_key(HEADSET));
            let cam = slot(lc_mic_ring::endpoint_key(&CAM.to_lowercase()));
            // Only this overlay holds the headset; an application the cam.
            let sessions = |id: &str| {
                Some(if id == HEADSET {
                    vec![(OWN, true)]
                } else {
                    vec![(9, true)]
                })
            };
            assert!(!others_use(&[headset], &ids, OWN, sessions), "only ours");
            assert!(others_use(&[headset, cam], &ids, OWN, sessions), "the cam");
            assert!(
                others_use(&[cam, headset], &ids, OWN, sessions),
                "either order"
            );
            // An application that opened the cam without starting it.
            assert!(!others_use(&[cam], &ids, OWN, |_| Some(vec![(9, false)])));
            assert!(!others_use(&[cam], &ids, OWN, |_| Some(Vec::new())));
            // Not known: tried.
            assert!(others_use(&[slot(0)], &ids, OWN, |_| Some(Vec::new())));
            assert!(others_use(&[cam], &ids, OWN, |_| None), "not listed");
            assert!(!others_use(&[], &ids, OWN, |_| None), "no reader");
            // Against the microphones Windows lists (read, none opened):
            // no reader, no one; a reader of a microphone it does not list,
            // tried.
            assert!(!others_use_the_microphones(&[]));
            assert!(others_use_the_microphones(&[slot(0)]));
        }

        #[test]
        fn the_chime_reaches_the_apo_whole_and_frees_the_microphone_after() {
            let _flags = FLAGS.lock().unwrap_or_else(PoisonError::into_inner);
            let section = LocalSection::create(SECTION_BYTES).unwrap();
            let apo = section.view().unwrap();
            apo.reset();
            let open = || MicLink::open_named(section.name());
            assert_eq!(
                play_test_sound_on(open, |_| true),
                MicTestResponse::refused("mic_idle"),
                "no application reads the microphone"
            );

            let mut reader = Reader::claim(&apo, now_ms(), std::process::id(), 48_000, 1).unwrap();
            let response = play_test_sound_on(open, |_| true);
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
                    play_test_sound_on(open, |_| true),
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
                let again = play_test_sound_on(|| Err(LinkError::NotFound), |_| true);
                if again.reason.as_deref() == Some("mic_idle") {
                    break;
                }
                assert!(Instant::now() < deadline, "still busy: {again:?}");
            }
            assert!(!test_sound_active(), "the ring is the soundboard's again");
        }

        /// Two applications read two microphones at once, at 48 and 16 kHz:
        /// each hears the whole chime at its own rate.
        #[test]
        fn every_microphone_hears_the_whole_chime_at_its_rate() {
            let _flags = FLAGS.lock().unwrap_or_else(PoisonError::into_inner);
            let section = LocalSection::create(SECTION_BYTES).unwrap();
            let apo = section.view().unwrap();
            apo.reset();
            let open = || MicLink::open_named(section.name());
            let mut fast = Reader::claim(&apo, now_ms(), std::process::id(), 48_000, 1).unwrap();
            let mut slow = Reader::claim(&apo, now_ms(), std::process::id(), 16_000, 1).unwrap();
            let response = play_test_sound_on(open, |_| true);
            assert_eq!((response.ok, response.readers), (true, 2), "{response:?}");
            let heard = apo_reads_all(
                &apo,
                &mut [(&mut fast, 48_000), (&mut slow, 16_000)],
                Duration::from_millis(1_500),
            );
            for (heard, rate) in heard.iter().zip([48_000, 16_000]) {
                let peak = heard.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
                assert!(
                    peak > 0.25 && peak <= TONE_AMPLITUDE + 1e-3,
                    "{rate} Hz: peak {peak}"
                );
                let loud = heard.iter().filter(|s| s.abs() > 0.01).count();
                let chime = usize::try_from(TestTone::new(rate).samples()).unwrap();
                assert!(
                    loud >= chime * 7 / 10 && loud <= chime,
                    "{rate} Hz: {loud} loud samples for a chime of {chime}"
                );
            }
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

    pub fn run(
        _helper: Option<&Path>,
        _payload: &Value,
        _parent: isize,
        _progress: &(dyn Fn(&'static str) + Sync),
    ) -> MicRunResponse {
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
            let response = run(None, &serde_json::json!({ "action": "repair" }), 0, &|_| {});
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

    const MV7: &str = "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}";
    const HEADSET: &str = "{0.0.1.00000000}.{AAAAAAAA-0000-0000-0000-000000000000}";
    const USB: &str = "{0.0.1.00000000}.{DDDDDDDD-0000-0000-0000-000000000000}";
    const SID: &str = "S-1-5-21-1004336348-1177238915-682003330-1001";

    fn mic(id: &str, name: &str, default: bool, state: DeviceState) -> KnownMic {
        KnownMic {
            id: id.to_owned(),
            name: name.to_owned(),
            default,
            state,
        }
    }

    /// The headset (default) and the MV7 plugged in, a USB microphone not.
    fn known() -> Vec<KnownMic> {
        vec![
            mic(HEADSET, "Casque", true, DeviceState::Active),
            mic(MV7, "Shure MV7", false, DeviceState::Active),
            mic(USB, "Micro USB", false, DeviceState::Absent),
        ]
    }

    /// The helper's status: our record, the class registered, the APO on
    /// `endpoints` (as the registry gives them, in lower case).
    fn status_on(endpoints: &[&str]) -> Status {
        Status {
            bundled_version: 2,
            registered: true,
            installed: Some(Installed {
                version: Some(2),
                dll: None,
                disabled: false,
            }),
            endpoints: endpoints.iter().map(|id| id.to_ascii_lowercase()).collect(),
            unchecked: Vec::new(),
            lost: Vec::new(),
            refused: Vec::new(),
            refused_retry: Vec::new(),
            silent: Vec::new(),
            silent_again: Vec::new(),
            last_failure: None,
        }
    }

    fn nothing() -> Status {
        Status {
            bundled_version: 2,
            ..Status::default()
        }
    }

    /// `(id, equipped, lost, unplugged)` of each microphone listed.
    fn rows(view: &MicSetupView) -> Vec<(String, bool, bool, bool)> {
        view.devices
            .iter()
            .map(|d| (d.id.clone(), d.equipped, d.lost, d.unplugged))
            .collect()
    }

    fn row(id: &str, equipped: bool, lost: bool, unplugged: bool) -> (String, bool, bool, bool) {
        (id.to_owned(), equipped, lost, unplugged)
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
    fn the_microphones_the_apo_is_on_are_marked_whatever_the_case_of_their_ids() {
        let view = build_view(Ok(status_on(&[MV7, HEADSET])), known());
        assert!(view.available && view.installed && !view.needs_repair && !view.orphan);
        assert_eq!(view.installed_version, Some(2));
        assert_eq!(view.bundled_version, Some(2));
        assert_eq!(
            rows(&view),
            vec![
                row(HEADSET, true, false, false),
                row(MV7, true, false, false)
            ],
            "in the order Windows lists them; the unplugged one is left out"
        );
        assert_eq!(view.devices[0].name, "Casque");
        assert!(view.devices[0].default && !view.devices[1].default);
    }

    #[test]
    fn an_unplugged_microphone_is_listed_only_when_the_apo_is_or_was_on_it() {
        let view = build_view(Ok(status_on(&[USB])), known());
        assert_eq!(
            rows(&view),
            vec![
                row(HEADSET, false, false, false),
                row(MV7, false, false, false),
                row(USB, true, false, true),
            ]
        );
        assert_eq!(view.devices[2].name, "Micro USB");
        let mut lost = status_on(&[]);
        lost.lost = vec![USB.to_ascii_lowercase()];
        let view = build_view(Ok(lost), known());
        assert_eq!(
            view.devices.last(),
            Some(&MicDevice {
                id: USB.to_owned(),
                name: "Micro USB".to_owned(),
                default: false,
                equipped: false,
                unchecked: false,
                lost: true,
                refused: false,
                retry: false,
                silent: false,
                silent_again: false,
                unplugged: true,
                disabled: false,
            })
        );
    }

    /// The defect of 2026-12-11: Windows never ran the APO on Steam
    /// Streaming Microphone. The helper puts such a microphone back and
    /// reports it refused: the board lists it apart, never equipped.
    #[test]
    fn a_refused_microphone_is_listed_apart_from_the_equipped_ones() {
        let mut status = status_on(&[MV7]);
        status.refused = vec![HEADSET.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        let headset = view.devices.iter().find(|d| d.id == HEADSET).unwrap();
        assert!(headset.refused && !headset.equipped && !headset.lost);
        assert!(view
            .devices
            .iter()
            .filter(|d| d.id != HEADSET)
            .all(|d| !d.refused));
        assert_eq!(view.voice_endpoint.as_deref(), Some(MV7));
        assert!(!view.needs_repair);
        assert_eq!(
            serde_json::to_value(headset).unwrap()["refused"],
            json!(true)
        );
        // A refused microphone unplugged is not listed, as any other.
        let mut status = status_on(&[MV7]);
        status.refused = vec![USB.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        assert!(view.devices.iter().all(|d| d.id != USB));
    }

    /// P3.3 of the review of 2026-12-11: a refusal the helper could tie
    /// to no driver cannot last. The board labels the microphone refused
    /// and keeps its box: `retry`, never `refused`.
    #[test]
    fn a_refusal_without_a_driver_is_listed_to_be_tried_again() {
        let mut status = status_on(&[MV7]);
        status.refused_retry = vec![HEADSET.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        let headset = view.devices.iter().find(|d| d.id == HEADSET).unwrap();
        assert!(headset.retry && !headset.refused && !headset.equipped);
        assert!(view
            .devices
            .iter()
            .filter(|d| d.id != HEADSET)
            .all(|d| !d.retry));
        assert!(!view.needs_repair);
        assert_eq!(serde_json::to_value(headset).unwrap()["retry"], json!(true));
        // Unplugged, it is not listed, as any other.
        let mut status = status_on(&[MV7]);
        status.refused_retry = vec![USB.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        assert!(view.devices.iter().all(|d| d.id != USB));
    }

    /// The voice is never followed on a microphone Windows refused, even
    /// the default one the helper would still call equipped.
    #[test]
    fn the_voice_is_never_heard_on_a_refused_microphone() {
        let mut steam = listed_mic(HEADSET, true, true, false, false);
        steam.refused = true;
        let devices = [steam.clone(), listed_mic(MV7, false, true, false, false)];
        assert_eq!(voice_of(&devices), Some(MV7));
        assert_eq!(voice_of(&[steam]), None);
    }

    /// P2-1 of the second review of 2026-12-11: a microphone the APO never
    /// started on, with nothing to prove it loads, stays equipped and
    /// ticked, but the voice is not followed on it: the APO would never
    /// carry the soundboard there. Labelled apart, the first time and
    /// again.
    #[test]
    fn a_silent_microphone_stays_equipped_but_the_voice_is_not_heard_on_it() {
        let mut status = status_on(&[HEADSET, MV7]);
        status.silent = vec![HEADSET.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        let headset = view.devices.iter().find(|d| d.id == HEADSET).unwrap();
        assert!(headset.silent && !headset.silent_again && headset.equipped);
        assert!(!headset.unchecked && !headset.refused);
        assert_eq!(
            serde_json::to_value(headset).unwrap()["silent"],
            json!(true)
        );
        assert_eq!(view.voice_endpoint.as_deref(), Some(MV7), "not the default");
        let mut status = status_on(&[HEADSET]);
        status.silent_again = vec![HEADSET.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        let headset = view.devices.iter().find(|d| d.id == HEADSET).unwrap();
        assert!(headset.silent_again && !headset.silent);
        assert_eq!(
            serde_json::to_value(headset).unwrap()["silentAgain"],
            json!(true)
        );
        assert_eq!(view.voice_endpoint, None, "the only one equipped");
        assert!(!view.needs_repair);
        // Not equipped (lost), it is not called silent.
        let mut status = status_on(&[MV7]);
        status.silent = vec![HEADSET.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        assert!(view.devices.iter().all(|d| !d.silent));
    }

    #[test]
    fn the_voice_is_never_heard_on_a_silent_microphone() {
        for again in [false, true] {
            let mut headset = listed_mic(HEADSET, true, true, false, false);
            headset.silent = !again;
            headset.silent_again = again;
            let devices = [headset.clone(), listed_mic(MV7, false, true, false, false)];
            assert_eq!(voice_of(&devices), Some(MV7), "again: {again}");
            assert_eq!(voice_of(&[headset]), None, "again: {again}");
        }
    }

    /// Q2 of 2026-12-11: a microphone the helper could not open after
    /// equipping it stays equipped, ticked, and heard; the board only
    /// labels it. A lost one is not equipped, hence never unchecked.
    #[test]
    fn an_unchecked_microphone_stays_equipped_and_heard() {
        let mut status = status_on(&[HEADSET, MV7]);
        status.unchecked = vec![HEADSET.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        let headset = view.devices.iter().find(|d| d.id == HEADSET).unwrap();
        assert!(headset.unchecked && headset.equipped && !headset.refused);
        assert!(view
            .devices
            .iter()
            .filter(|d| d.id != HEADSET)
            .all(|d| !d.unchecked));
        assert_eq!(view.voice_endpoint.as_deref(), Some(HEADSET), "the default");
        assert_eq!(
            serde_json::to_value(headset).unwrap()["unchecked"],
            json!(true)
        );
        let mut status = status_on(&[MV7]);
        status.lost = vec![HEADSET.to_ascii_lowercase()];
        status.unchecked = vec![HEADSET.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        let headset = view.devices.iter().find(|d| d.id == HEADSET).unwrap();
        assert!(headset.lost && !headset.unchecked);
        // Equipped and unknown to Windows: still labelled.
        let mut status = status_on(&[CAM]);
        status.unchecked = vec![CAM.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        let webcam = view
            .devices
            .iter()
            .find(|d| same_endpoint(&d.id, CAM))
            .unwrap();
        assert!(webcam.unchecked && webcam.equipped && webcam.unplugged);
        // Lost and unknown to Windows: never unchecked either.
        let mut status = status_on(&[MV7]);
        status.lost = vec![CAM.to_ascii_lowercase()];
        status.unchecked = vec![CAM.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        let webcam = view
            .devices
            .iter()
            .find(|d| same_endpoint(&d.id, CAM))
            .unwrap();
        assert!(webcam.lost && !webcam.equipped && !webcam.unchecked);
    }

    #[test]
    fn the_board_is_told_each_new_phase_of_its_own_run_once() {
        let at = |at, phase| Some(Progress { at, phase });
        assert_eq!(next_phase(None, None, 100), None);
        assert_eq!(
            next_phase(None, at(99, Phase::Applying), 100),
            None,
            "left by an earlier run"
        );
        assert_eq!(
            next_phase(None, at(100, Phase::Applying), 100),
            Some(Phase::Applying)
        );
        assert_eq!(
            next_phase(Some(Phase::Applying), at(101, Phase::Applying), 100),
            None
        );
        assert_eq!(
            next_phase(Some(Phase::Applying), at(101, Phase::Checking), 100),
            Some(Phase::Checking)
        );
    }

    /// While the elevated run blocks, the board hears each phase of this
    /// run once, in order; nothing once the run returned.
    #[test]
    fn the_phases_are_told_while_the_run_blocks_and_stop_with_it() {
        use std::collections::VecDeque;
        use std::sync::Mutex;
        let at = |phase| Some(Progress { at: 100, phase });
        let reads = Mutex::new(VecDeque::from([
            None,
            Some(Progress {
                at: 99,
                phase: Phase::Checking,
            }),
            at(Phase::Applying),
            at(Phase::Applying),
            at(Phase::Checking),
        ]));
        let told = Mutex::new(Vec::new());
        let progress = |phase: &'static str| told.lock().unwrap().push(phase);
        let read = || reads.lock().unwrap().pop_front().flatten();
        let answer = following(100, &progress, &read, || {
            // Every read made, or 5 s: a watch that never reads fails below
            // instead of holding the run forever.
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !reads.lock().unwrap().is_empty() && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            std::thread::sleep(PROGRESS_POLL * 2);
            42
        });
        assert_eq!(answer, 42);
        assert_eq!(*told.lock().unwrap(), ["applying", "checking"]);
        reads.lock().unwrap().push_back(at(Phase::Applying));
        std::thread::sleep(PROGRESS_POLL * 2);
        assert_eq!(
            told.lock().unwrap().len(),
            2,
            "the watch ended with the run"
        );
    }

    /// Turned off in Windows is not unplugged: the board says which. Like
    /// an unplugged one, it is listed only when the APO is on it.
    #[test]
    fn a_microphone_disabled_in_windows_is_told_apart_from_an_unplugged_one() {
        const CAM: &str = "{0.0.1.00000000}.{CCCCCCCC-0000-0000-0000-000000000000}";
        let mut mics = known();
        mics.push(mic(CAM, "Webcam", false, DeviceState::Disabled));
        let view = build_view(Ok(status_on(&[CAM, USB])), mics.clone());
        let flags = |id: &str| {
            let device = view.devices.iter().find(|d| d.id == id).unwrap();
            (device.equipped, device.unplugged, device.disabled)
        };
        assert_eq!(flags(CAM), (true, false, true));
        assert_eq!(flags(USB), (true, true, false));
        assert_eq!(flags(MV7), (false, false, false));
        let view = build_view(Ok(status_on(&[])), mics.clone());
        assert!(
            view.devices.iter().all(|d| d.id != CAM && d.id != USB),
            "{:?}",
            view.devices
        );
        let view = build_view(Err("status_failed".to_owned()), mics);
        assert!(view.devices.iter().all(|d| d.id != CAM && d.id != USB));
    }

    /// The board stops the ticks where the helper would refuse.
    #[test]
    fn the_view_says_how_many_microphones_can_carry_the_apo() {
        let view = build_view(Ok(status_on(&[MV7])), known());
        assert_eq!(view.max_microphones, MAX_ENDPOINTS);
        assert_eq!(
            serde_json::to_value(&view).unwrap()["maxMicrophones"],
            json!(MAX_ENDPOINTS)
        );
    }

    const CAM: &str = "{0.0.1.00000000}.{CCCCCCCC-0000-0000-0000-000000000000}";
    const OTHER: &str = "{0.0.1.00000000}.{EEEEEEEE-0000-0000-0000-000000000000}";

    /// A microphone of the list, neither lost nor named.
    fn listed_mic(
        id: &str,
        default: bool,
        equipped: bool,
        unplugged: bool,
        disabled: bool,
    ) -> MicDevice {
        MicDevice {
            id: id.to_owned(),
            name: id.to_owned(),
            default,
            equipped,
            unchecked: false,
            lost: false,
            refused: false,
            retry: false,
            silent: false,
            silent_again: false,
            unplugged,
            disabled,
        }
    }

    fn voice_of(devices: &[MicDevice]) -> Option<&str> {
        voice_mic(devices).map(|device| device.id.as_str())
    }

    #[test]
    fn the_voice_is_heard_on_the_default_microphone_when_it_is_equipped() {
        let devices = [
            listed_mic(MV7, false, true, false, false),
            listed_mic(HEADSET, true, true, false, false),
            listed_mic(OTHER, false, true, false, false),
        ];
        assert_eq!(voice_of(&devices), Some(HEADSET));
    }

    #[test]
    fn without_the_default_the_voice_is_heard_on_the_first_equipped_microphone_that_can_be() {
        let devices = [
            listed_mic(HEADSET, true, false, false, false),
            listed_mic(USB, false, true, true, false),
            listed_mic(CAM, false, true, false, true),
            listed_mic(MV7, false, true, false, false),
            listed_mic(OTHER, false, true, false, false),
        ];
        assert_eq!(voice_of(&devices), Some(MV7));
        // An equipped default the list says unplugged or disabled is not
        // heard either.
        for (unplugged, disabled) in [(true, false), (false, true)] {
            let devices = [
                listed_mic(HEADSET, true, true, unplugged, disabled),
                listed_mic(MV7, false, true, false, false),
            ];
            assert_eq!(voice_of(&devices), Some(MV7), "{unplugged} {disabled}");
        }
    }

    #[test]
    fn no_microphone_heard_gives_no_voice() {
        assert_eq!(voice_of(&[]), None);
        let none_equipped = [
            listed_mic(HEADSET, true, false, false, false),
            listed_mic(MV7, false, false, false, false),
        ];
        assert_eq!(voice_of(&none_equipped), None);
        let equipped_away = [
            listed_mic(HEADSET, true, false, false, false),
            listed_mic(USB, false, true, true, false),
            listed_mic(CAM, false, true, false, true),
        ];
        assert_eq!(voice_of(&equipped_away), None);
    }

    #[test]
    fn the_view_names_the_microphone_the_voice_is_heard_on() {
        // The headset is Windows' default, the USB microphone unplugged.
        let view = build_view(Ok(status_on(&[MV7, HEADSET])), known());
        assert_eq!(view.voice_endpoint.as_deref(), Some(HEADSET));
        assert_eq!(
            serde_json::to_value(&view).unwrap()["voiceEndpoint"],
            json!(HEADSET)
        );
        let view = build_view(Ok(status_on(&[USB, MV7])), known());
        assert_eq!(view.voice_endpoint.as_deref(), Some(MV7));
        let view = build_view(Ok(status_on(&[USB])), known());
        assert_eq!(view.voice_endpoint, None);
        assert_eq!(
            serde_json::to_value(&view).unwrap()["voiceEndpoint"],
            json!(null)
        );
        let view = build_view(Err("status_failed".to_owned()), known());
        assert_eq!(view.voice_endpoint, None);
    }

    // The tap carries the microphone the voice is heard on: the APO names
    // it from Windows' ID, whatever its case.
    #[test]
    fn the_tap_is_asked_for_the_microphone_the_voice_is_heard_on() {
        let view = build_view(Ok(status_on(&[MV7, HEADSET])), known());
        assert_eq!(
            voice_key(&view),
            Some(lc_mic_ring::endpoint_key(&HEADSET.to_ascii_uppercase()))
        );
        // None heard: no microphone asked for.
        let view = build_view(Ok(status_on(&[USB])), known());
        assert_eq!(voice_key(&view), Some(0));
        let view = build_view(Ok(status_on(&[])), known());
        assert_eq!(voice_key(&view), Some(0));
        // The helper failed: the view knows nothing of it.
        let view = build_view(Err("status_failed".to_owned()), known());
        assert_eq!(voice_key(&view), None);
    }

    // An APO stream on the default microphone tells the component is on
    // it: one of the live readers reads it, whatever the ID's case.
    #[test]
    fn the_default_is_equipped_while_a_live_reader_reads_it() {
        let reader = |index: usize, id: &str| {
            Some(lc_mic_ring::LiveSlot {
                index,
                lease: 1,
                rate: 48_000,
                endpoint: lc_mic_ring::endpoint_key(id),
            })
        };
        let mut live: lc_mic_ring::LiveSlots = [None; lc_mic_ring::MAX_READERS];
        assert_eq!(equipped_default(Some(HEADSET), &live), None, "no reader");
        live[2] = reader(2, MV7);
        assert_eq!(
            equipped_default(Some(HEADSET), &live),
            None,
            "another microphone's"
        );
        live[5] = reader(5, &HEADSET.to_ascii_lowercase());
        assert_eq!(equipped_default(Some(HEADSET), &live), Some(HEADSET));
        assert_eq!(equipped_default(None, &live), None, "no default");
    }

    #[test]
    fn a_microphone_windows_took_the_apo_from_is_marked_lost() {
        let mut status = status_on(&[HEADSET]);
        status.lost = vec![MV7.to_ascii_lowercase()];
        let view = build_view(Ok(status), known());
        assert!(view.needs_repair, "a lost microphone calls for the repair");
        assert_eq!(
            rows(&view),
            vec![
                row(HEADSET, true, false, false),
                row(MV7, false, true, false)
            ]
        );
    }

    #[test]
    fn a_microphone_the_apo_is_on_that_windows_does_not_list_is_still_shown() {
        let mut status = status_on(&[MV7]);
        status.lost = vec![USB.to_ascii_lowercase()];
        // The list failed: the board must not believe the APO is on nothing.
        let view = build_view(Ok(status), Vec::new());
        assert_eq!(
            rows(&view),
            vec![
                row(&MV7.to_ascii_lowercase(), true, false, true),
                row(&USB.to_ascii_lowercase(), false, true, true),
            ]
        );
        assert!(view
            .devices
            .iter()
            .all(|d| d.name == UNKNOWN_MIC_NAME && !d.default));
        // Silent, once or again, it says so; a lost one is not equipped,
        // hence never silent.
        let mut status = status_on(&[MV7]);
        status.lost = vec![USB.to_ascii_lowercase()];
        status.silent = vec![MV7.to_ascii_lowercase(), USB.to_ascii_lowercase()];
        status.silent_again = vec![USB.to_ascii_lowercase()];
        let view = build_view(Ok(status), Vec::new());
        let silent: Vec<(bool, bool)> = view
            .devices
            .iter()
            .map(|d| (d.silent, d.silent_again))
            .collect();
        assert_eq!(silent, [(true, false), (false, false)]);
        let mut status = status_on(&[MV7]);
        status.silent_again = vec![MV7.to_ascii_lowercase()];
        let view = build_view(Ok(status), Vec::new());
        assert!(view.devices[0].silent_again && !view.devices[0].silent);
    }

    /// The status comes from another process: a microphone it names twice,
    /// whatever the case, is one row.
    #[test]
    fn a_microphone_the_status_names_twice_is_listed_once() {
        let mut status = status_on(&[MV7]);
        status.endpoints.push(MV7.to_owned());
        let view = build_view(Ok(status), Vec::new());
        assert_eq!(
            rows(&view),
            vec![row(&MV7.to_ascii_lowercase(), true, false, true)]
        );
    }

    #[test]
    fn repair_and_orphans_come_from_the_status() {
        let mut older = status_on(&[MV7]);
        older.installed = Some(Installed {
            version: Some(1),
            dll: None,
            disabled: false,
        });
        assert!(build_view(Ok(older), known()).needs_repair);
        let mut unregistered = status_on(&[MV7]);
        unregistered.registered = false;
        assert!(build_view(Ok(unregistered), known()).needs_repair);
        let mut disabled = status_on(&[MV7]);
        disabled.installed = Some(Installed {
            version: Some(2),
            dll: None,
            disabled: true,
        });
        let view = build_view(Ok(disabled), known());
        assert!(view.disabled && !view.needs_repair);

        let registration = Status {
            registered: true,
            ..nothing()
        };
        let view = build_view(Ok(registration), known());
        assert!(view.orphan && !view.installed && !view.needs_repair);
        let leftover = Status {
            endpoints: vec![MV7.to_ascii_lowercase()],
            ..nothing()
        };
        let view = build_view(Ok(leftover), known());
        assert!(
            view.orphan,
            "a microphone carrying the APO without a record"
        );
        assert!(view.devices[1].equipped);
        let view = build_view(Ok(nothing()), known());
        assert!(view.available && !view.orphan && !view.installed && !view.disabled);
        assert!(view.devices.iter().all(|d| !d.equipped && !d.lost));
    }

    #[test]
    fn without_a_helper_the_section_is_unavailable_but_lists_the_plugged_microphones() {
        let view = build_view(Err("missing_helper".to_owned()), known());
        assert!(!view.available && !view.installed);
        assert_eq!(view.unavailable_reason.as_deref(), Some("missing_helper"));
        assert_eq!(
            rows(&view),
            vec![
                row(HEADSET, false, false, false),
                row(MV7, false, false, false)
            ]
        );
    }

    #[test]
    fn the_status_is_read_only_from_its_two_exit_codes() {
        let text = status_on(&[MV7]).to_text();
        assert_eq!(status_from_output(Some(0), &text), Ok(status_on(&[MV7])));
        assert_eq!(
            status_from_output(Some(4), &nothing().to_text()),
            Ok(nothing())
        );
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
        let mut status = status_on(&[MV7]);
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

    fn install(endpoints: &[&str]) -> Value {
        json!({ "action": "install", "endpoints": endpoints })
    }

    #[test]
    fn install_takes_the_ticked_capture_endpoints_and_the_user_sid() {
        let sid = || Some(SID.to_owned());
        assert_eq!(
            command_for(&install(&[HEADSET, MV7]), sid),
            Ok(Command::Install {
                endpoints: vec![
                    parse_endpoint(HEADSET).unwrap(),
                    parse_endpoint(MV7).unwrap()
                ],
                sid: SID.to_owned()
            })
        );
        assert_eq!(
            command_for(&install(&[MV7]), sid),
            Ok(Command::Install {
                endpoints: vec![parse_endpoint(MV7).unwrap()],
                sid: SID.to_owned()
            })
        );
        for (payload, why) in [
            (json!({ "action": "install" }), "no microphone"),
            (install(&[]), "an empty list"),
            (
                install(&[
                    MV7,
                    "{0.0.0.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}",
                ]),
                "a render endpoint",
            ),
            (install(&["Shure MV7"]), "a name"),
        ] {
            assert_eq!(command_for(&payload, sid), Err("bad_endpoint"), "{why}");
        }
        assert_eq!(command_for(&install(&[MV7]), || None), Err("no_user"));
        assert_eq!(
            command_for(&install(&[MV7]), || Some(
                "S-1-5-21-1)(A;;GA;;;WD".to_owned()
            )),
            Err("no_user"),
            "a SID is pasted into SDDL: nothing else passes"
        );
    }

    #[test]
    fn install_refuses_a_microphone_twice_and_more_than_the_ring_serves() {
        let sid = || Some(SID.to_owned());
        assert_eq!(
            command_for(&install(&[MV7, &MV7.to_ascii_lowercase()]), sid),
            Err("bad_request"),
            "the same microphone twice"
        );
        let ids: Vec<String> = (0..=MAX_ENDPOINTS)
            .map(|n| format!("{{0.0.1.00000000}}.{{{n:08X}-0000-0000-0000-000000000000}}"))
            .collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        assert_eq!(
            command_for(&install(&refs), || panic!(
                "SID asked for too many microphones"
            )),
            Err("too_many")
        );
        let most = command_for(&install(&refs[..MAX_ENDPOINTS]), sid);
        assert!(
            matches!(most, Ok(Command::Install { ref endpoints, .. }) if endpoints.len() == MAX_ENDPOINTS),
            "{most:?}"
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
        for payload in [
            json!({ "action": "format" }),
            json!({}),
            json!("install"),
            json!({ "action": "repair", "endpoints": [MV7] }),
            json!({ "action": "uninstall", "endpoints": [] }),
            json!({ "action": "install", "endpoint": MV7 }),
            json!({ "action": "install", "endpoints": MV7 }),
            json!({ "action": "install", "endpoints": [MV7], "args": "--x" }),
        ] {
            assert_eq!(command_for(&payload, sid), Err("bad_request"), "{payload}");
        }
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
        assert_eq!(reason_for_exit(Exit::NotLoaded.code()), Some("not_loaded"));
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
