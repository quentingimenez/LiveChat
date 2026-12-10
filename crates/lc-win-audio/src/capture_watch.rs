//! Changes of the capture endpoints, for the board's microphone banner and
//! the microphone its level meter follows: a microphone plugged in,
//! unplugged, enabled or disabled in Windows, another one made Windows'
//! default (`IMMNotificationClient`), or the effects of one rewritten in its
//! `FxProperties` key. That key is also watched in the registry: a driver
//! update rewrites it through no audio API, so no notification of the audio
//! service has to say it.
//!
//! [`CaptureWatch`] runs a thread of its own, in the multithreaded
//! apartment: it registers the client with the device enumerator, watches
//! the registry, and calls `on_change` once a burst of changes has been
//! quiet for a while. The caller never waits for the audio service: the
//! watch starts at once, says through `on_failure` that the client could
//! not register, and stops within a bound however long the service takes
//! to answer. Without the capture key (no microphone yet, or the key
//! deleted), the client still listens, and the key is opened again at the
//! next change Windows tells. The client's callbacks arrive on a thread of
//! Windows: they only look at the endpoint ID's prefix, then set a flag and
//! an event.
#![allow(unsafe_code)]

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HANDLE, PROPERTYKEY, WAIT_EVENT,
    WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, DEVICE_STATE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegEnumValueW, RegNotifyChangeKeyValue, RegOpenKeyExW,
    RegQueryInfoKeyW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ,
    REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE};
use windows_core::{implement, GUID, HSTRING, PCWSTR, PWSTR};

use crate::com::ComScope;

/// Where the audio service keeps the capture endpoints, under `HKLM`.
const CAPTURE_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture";

/// What `IMMDevice::GetId` puts before a capture endpoint's `{guid}`; a
/// render endpoint's ID starts with `{0.0.0.`.
const CAPTURE_PREFIX: &str = "{0.0.1.00000000}.";

/// The property sets of an endpoint's effects, the ones `FxProperties` holds:
/// `PKEY_FX_*` and `PKEY_CompositeFX_*`, then the processing modes
/// (`PKEY_SFX_ProcessingModes_Supported_For_Streaming`…).
const FX_SETS: [GUID; 2] = [
    GUID::from_u128(0xd04e05a6_594b_4fb6_a80d_01af5eed7d1d),
    GUID::from_u128(0xd3993a3f_99c2_4402_b5ec_a92a0367664b),
];

/// A burst of changes that never stops is still told this many quiet
/// periods after its first change.
const LONGEST_BURST: u32 = 4;

/// How long `stop` waits for the thread: one stuck in a call the audio
/// service never answers is left behind rather than holding the caller.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// Watches the capture endpoints until stopped (or dropped).
pub struct CaptureWatch {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    /// What the thread ended with, sent as it ends.
    ended: mpsc::Receiver<Result<(), String>>,
}

/// The watched key: `CAPTURE_KEY` under `HKLM`, a scratch key in tests.
struct Place {
    hive: Hive,
    path: String,
}

impl CaptureWatch {
    /// Starts the watch on a thread of its own and returns at once: the
    /// client registers there, so an audio service that does not answer
    /// never holds the caller. `on_change` runs on that thread once the
    /// endpoints have been quiet for `quiet` after a change; `on_failure`
    /// runs there, once, when the client cannot be registered or the watch
    /// fails on its way. Fails only when the thread cannot be made.
    pub fn start(
        quiet: Duration,
        on_change: impl FnMut() + Send + 'static,
        on_failure: impl FnOnce(String) + Send + 'static,
    ) -> Result<CaptureWatch, String> {
        let place = Place {
            hive: Hive::LocalMachine,
            path: CAPTURE_KEY.to_owned(),
        };
        CaptureWatch::start_at(
            place,
            quiet,
            on_change,
            on_failure,
            Registration::new,
            || {},
            wait_for,
        )
    }

    /// `start` on `place`, registering the client with `register` and
    /// waiting for its events with `wait`; `on_ready` runs once the client
    /// is registered and the key watched (tests stand in for the audio
    /// service and the wait, and wait for the watch).
    fn start_at(
        place: Place,
        quiet: Duration,
        on_change: impl FnMut() + Send + 'static,
        on_failure: impl FnOnce(String) + Send + 'static,
        register: impl FnOnce(IMMNotificationClient) -> Result<Registration, String> + Send + 'static,
        on_ready: impl FnOnce() + Send + 'static,
        wait: impl FnMut(&[HANDLE], u32) -> WAIT_EVENT + Send + 'static,
    ) -> Result<CaptureWatch, String> {
        let shared = Arc::new(Shared::new()?);
        let (done, ended) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("capture-watch".into())
            .spawn({
                let shared = Arc::clone(&shared);
                move || {
                    let hooks = Hooks {
                        on_change,
                        on_failure,
                        register,
                        on_ready,
                        wait,
                    };
                    let _told = done.send(watch(&shared, &place, quiet, hooks));
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(CaptureWatch {
            shared,
            thread: Some(thread),
            ended,
        })
    }

    /// Unregisters the client and ends the thread, waiting `STOP_WAIT` at
    /// most; says whether the client was unregistered (a watch whose client
    /// could not register told `on_failure`, and stops with `Ok`). Done
    /// once: later calls are `Ok`.
    pub fn stop(&mut self) -> Result<(), String> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake.set();
        match self.ended.recv_timeout(STOP_WAIT) {
            Ok(ended) => {
                let _joined = thread.join();
                ended
            }
            // Left behind: it ends once the audio service answers.
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "the capture watch did not end within {STOP_WAIT:?}"
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _joined = thread.join();
                Err("the capture watch panicked".to_owned())
            }
        }
    }
}

impl Drop for CaptureWatch {
    fn drop(&mut self) {
        let _stopped = self.stop();
    }
}

/// The registry hive of the watched key: `HKCU` only in tests.
#[derive(Clone, Copy)]
enum Hive {
    LocalMachine,
    #[cfg_attr(not(test), allow(dead_code))]
    CurrentUser,
}

impl Hive {
    fn key(self) -> HKEY {
        match self {
            Hive::LocalMachine => HKEY_LOCAL_MACHINE,
            Hive::CurrentUser => HKEY_CURRENT_USER,
        }
    }
}

/// A Win32 auto-reset event, closed on drop.
struct Event(HANDLE);

// SAFETY: an event handle can be signalled and waited on from any thread.
unsafe impl Send for Event {}
// SAFETY: as above; `SetEvent` needs no exclusive access.
unsafe impl Sync for Event {}

impl Event {
    fn new() -> Result<Event, String> {
        // SAFETY: plain call; the handle is closed on drop.
        unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map(Event)
            .map_err(|error| error.message())
    }

    fn set(&self) {
        // SAFETY: the event is open until dropped.
        let _set = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the event is open and closed once.
        let _closed = unsafe { CloseHandle(self.0) };
    }
}

/// What the client and `stop` tell the watching thread.
struct Shared {
    changed: AtomicBool,
    stop: AtomicBool,
    wake: Event,
}

impl Shared {
    fn new() -> Result<Shared, String> {
        Ok(Shared {
            changed: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            wake: Event::new()?,
        })
    }
}

/// The client the device enumerator calls, on a thread of Windows: nothing
/// that allocates, blocks or calls back into the audio service.
#[implement(IMMNotificationClient)]
struct Client {
    shared: Arc<Shared>,
}

impl Client {
    fn note(&self, id: PCWSTR) {
        // SAFETY: Windows passes a NUL-terminated endpoint ID (or null).
        if unsafe { is_capture(id) } {
            self.changed();
        }
    }

    fn changed(&self) {
        self.shared.changed.store(true, Ordering::Release);
        self.shared.wake.set();
    }
}

impl IMMNotificationClient_Impl for Client_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, _state: DEVICE_STATE) -> windows_core::Result<()> {
        self.note(*id);
        Ok(())
    }

    fn OnDeviceAdded(&self, id: &PCWSTR) -> windows_core::Result<()> {
        self.note(*id);
        Ok(())
    }

    fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows_core::Result<()> {
        self.note(*id);
        Ok(())
    }

    /// Windows' default microphone (the console role's, the one the list
    /// marks) changed, or there is none left: the level meter may follow
    /// another microphone.
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _id: &PCWSTR,
    ) -> windows_core::Result<()> {
        if flow == eCapture && role == eConsole {
            self.changed();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, id: &PCWSTR, key: &PROPERTYKEY) -> windows_core::Result<()> {
        if is_fx(key) {
            self.note(*id);
        }
        Ok(())
    }
}

/// True for a capture endpoint's ID, without allocating.
///
/// # Safety
/// `id` is null or NUL-terminated.
unsafe fn is_capture(id: PCWSTR) -> bool {
    if id.is_null() {
        return false;
    }
    for (offset, unit) in CAPTURE_PREFIX.encode_utf16().enumerate() {
        // SAFETY: the prefix holds no NUL, so the walk stops at the first
        // difference, at the latest on the ID's terminating NUL.
        if unsafe { *id.0.add(offset) } != unit {
            return false;
        }
    }
    true
}

fn is_fx(key: &PROPERTYKEY) -> bool {
    FX_SETS.contains(&key.fmtid)
}

/// The client, registered with the device enumerator until this ends. The
/// enumerator keeps no reference on the client (freed while registered, it
/// would be called dangling): the registration holds it until unregistered.
struct Registration {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    registered: bool,
}

impl Registration {
    /// Registers `client`; COM is initialised on the calling thread.
    fn new(client: IMMNotificationClient) -> Result<Registration, String> {
        // SAFETY: COM is initialised on this thread (the caller's contract).
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(|error| error.message())?;
        // SAFETY: as above; the registration holds the client until it is
        // unregistered.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }
            .map_err(|error| error.message())?;
        Ok(Registration {
            enumerator,
            client,
            registered: true,
        })
    }

    /// Unregisters the client; says whether the enumerator still had it.
    fn end(mut self) -> Result<(), String> {
        self.unregister()
    }

    fn unregister(&mut self) -> Result<(), String> {
        if !std::mem::take(&mut self.registered) {
            return Ok(());
        }
        // SAFETY: the client was registered with this enumerator.
        unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.client)
        }
        .map_err(|error| error.message())
    }
}

impl Drop for Registration {
    /// Also when the watching thread unwinds: never a client freed while
    /// registered.
    fn drop(&mut self) {
        let _unregistered = self.unregister();
    }
}

/// Ends a burst of changes: due once the changes have been quiet for
/// `quiet`, or [`LONGEST_BURST`] quiet periods after the first one.
struct Debounce {
    quiet: Duration,
    /// First and last change of the burst under way.
    burst: Option<(Instant, Instant)>,
}

impl Debounce {
    fn new(quiet: Duration) -> Debounce {
        Debounce { quiet, burst: None }
    }

    fn note(&mut self, now: Instant) {
        let first = self.burst.map_or(now, |(first, _)| first);
        self.burst = Some((first, now));
    }

    fn deadline(&self) -> Option<Instant> {
        let (first, last) = self.burst?;
        Some((last + self.quiet).min(first + self.quiet * LONGEST_BURST))
    }

    /// How long until the burst under way is over; `None` without one.
    fn wait(&self, now: Instant) -> Option<Duration> {
        self.deadline()
            .map(|deadline| deadline.saturating_duration_since(now))
    }

    /// True once per burst, when it is over.
    fn take_due(&mut self, now: Instant) -> bool {
        match self.deadline() {
            Some(deadline) if now >= deadline => {
                self.burst = None;
                true
            }
            _ => false,
        }
    }
}

/// Milliseconds to wait, rounded up: waking before the deadline would only
/// wait again.
fn wait_ms(wait: Option<Duration>) -> u32 {
    wait.map_or(INFINITE, |wait| {
        u32::try_from(wait.as_micros().div_ceil(1000)).unwrap_or(INFINITE - 1)
    })
}

/// An open registry key, closed on drop.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key is open and closed once.
        let _closed = unsafe { RegCloseKey(self.0) };
    }
}

/// Opens `parent\path` to read and watch; `None` when it is missing.
fn open(parent: HKEY, path: &str) -> Option<Key> {
    let mut key = HKEY::default();
    // SAFETY: `key` receives the handle; the string lives for the call.
    let status = unsafe { RegOpenKeyExW(parent, &HSTRING::from(path), None, KEY_READ, &mut key) };
    (status == ERROR_SUCCESS).then_some(Key(key))
}

/// The `FxProperties` of every endpoint under `root`, hashed: each
/// endpoint's name, then its values' names, types and data.
fn fx_fingerprint(root: &Key) -> u64 {
    let mut hasher = DefaultHasher::new();
    let mut name = [0u16; 256];
    for index in 0.. {
        let mut len = name.len() as u32;
        // SAFETY: the buffer and its length in characters go together.
        let status = unsafe {
            RegEnumKeyExW(
                root.0,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if ended(status, &mut hasher) {
            break;
        }
        let endpoint = String::from_utf16_lossy(name.get(..len as usize).unwrap_or_default());
        endpoint.hash(&mut hasher);
        // No FxProperties is no effect, as an empty one.
        if let Some(fx) = open(root.0, &format!(r"{endpoint}\FxProperties")) {
            hash_values(&fx, &mut hasher);
        }
    }
    hasher.finish()
}

/// True once an enumeration is over: past its last item, or failed. A
/// failure goes in the print: a key deleted under its handle fails at every
/// index, and a value grown since its size was read is read whole at the
/// next pass (the write that grew it signals again).
fn ended(status: WIN32_ERROR, hasher: &mut DefaultHasher) -> bool {
    if status == ERROR_SUCCESS {
        return false;
    }
    if status != ERROR_NO_MORE_ITEMS {
        status.0.hash(hasher);
    }
    true
}

fn hash_values(key: &Key, hasher: &mut DefaultHasher) {
    let (mut name_chars, mut data_bytes) = (0u32, 0u32);
    // SAFETY: the out-pointers live for the call.
    let status = unsafe {
        RegQueryInfoKeyW(
            key.0,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(&mut name_chars),
            Some(&mut data_bytes),
            None,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return;
    }
    let mut name = vec![0u16; name_chars as usize + 1];
    let mut data = vec![0u8; data_bytes as usize];
    for index in 0.. {
        let mut len = name.len() as u32;
        let mut size = data.len() as u32;
        let mut kind = 0u32;
        // SAFETY: each buffer goes with its length; both fit the largest
        // value `RegQueryInfoKeyW` gave.
        let status = unsafe {
            RegEnumValueW(
                key.0,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr()),
                Some(&mut size),
            )
        };
        if ended(status, hasher) {
            break;
        }
        name.get(..len as usize).hash(hasher);
        kind.hash(hasher);
        data.get(..size as usize).hash(hasher);
    }
}

/// The registry half: the capture endpoints' key, watched for any change
/// under it, and the fingerprint of their effects.
struct FxWatch {
    key: Key,
    event: Event,
    last: u64,
}

impl FxWatch {
    fn open(hive: Hive, path: &str) -> Result<FxWatch, String> {
        let key = open(hive.key(), path).ok_or_else(|| format!("{path} cannot be read"))?;
        let watch = FxWatch {
            key,
            event: Event::new()?,
            last: 0,
        };
        watch.arm()?;
        Ok(FxWatch {
            last: fx_fingerprint(&watch.key),
            ..watch
        })
    }

    /// Asks for the next change under the key (one signal per call).
    fn arm(&self) -> Result<(), String> {
        // SAFETY: the key and the event stay open while the watch lives.
        let status = unsafe {
            RegNotifyChangeKeyValue(
                self.key.0,
                true,
                REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET,
                Some(self.event.0),
                true,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!("watch {status:?}"))
        }
    }

    /// After a signal: whether the effects changed; `None` once the key
    /// cannot be watched any more (deleted). Armed again first, so that
    /// nothing written meanwhile goes unseen.
    fn changed(&mut self) -> Option<bool> {
        self.arm().ok()?;
        let now = fx_fingerprint(&self.key);
        let changed = now != self.last;
        self.last = now;
        Some(changed)
    }
}

/// What the watching thread calls (see `CaptureWatch::start_at`).
struct Hooks<C, F, R, D, W> {
    on_change: C,
    on_failure: F,
    register: R,
    on_ready: D,
    wait: W,
}

/// Waits for one of `handles` at most `ms` milliseconds: the watch's wait.
fn wait_for(handles: &[HANDLE], ms: u32) -> WAIT_EVENT {
    // SAFETY: the watch keeps its events open while it waits on them.
    unsafe { WaitForMultipleObjects(handles, false, ms) }
}

/// The watching thread: registers, waits, tells, then unregisters; says
/// whether the client was unregistered.
fn watch<C, F, R, D, W>(
    shared: &Arc<Shared>,
    place: &Place,
    quiet: Duration,
    hooks: Hooks<C, F, R, D, W>,
) -> Result<(), String>
where
    C: FnMut(),
    F: FnOnce(String),
    R: FnOnce(IMMNotificationClient) -> Result<Registration, String>,
    D: FnOnce(),
    W: FnMut(&[HANDLE], u32) -> WAIT_EVENT,
{
    let Hooks {
        mut on_change,
        on_failure,
        register,
        on_ready,
        mut wait,
    } = hooks;
    let _com = ComScope::new(COINIT_MULTITHREADED);
    let client = Client {
        shared: Arc::clone(shared),
    };
    let registration = match register(client.into()) {
        Ok(registration) => registration,
        Err(error) => {
            on_failure(error);
            return Ok(());
        }
    };
    let (hive, path) = (place.hive, place.path.as_str());
    // `None` while the capture key cannot be read.
    let mut fx = FxWatch::open(hive, path).ok();
    on_ready();
    let mut debounce = Debounce::new(quiet);
    let mut failed = None;
    loop {
        let both;
        let handles: &[HANDLE] = match &fx {
            Some(fx) => {
                both = [shared.wake.0, fx.event.0];
                &both
            }
            None => std::slice::from_ref(&shared.wake.0),
        };
        // The events stay open for the wait.
        let woke = wait(handles, wait_ms(debounce.wait(Instant::now())));
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        if woke == WAIT_OBJECT_0 {
            if shared.changed.swap(false, Ordering::AcqRel) {
                debounce.note(Instant::now());
                // A first microphone makes the key.
                if fx.is_none() {
                    fx = FxWatch::open(hive, path).ok();
                }
            }
        } else if woke.0 == WAIT_OBJECT_0.0 + 1 {
            match fx.as_mut().and_then(FxWatch::changed) {
                Some(false) => {}
                Some(true) => debounce.note(Instant::now()),
                None => {
                    // The key went away: a change too.
                    fx = None;
                    debounce.note(Instant::now());
                }
            }
        } else if woke != WAIT_TIMEOUT {
            failed = Some(format!("wait {woke:?}"));
            break;
        }
        if debounce.take_due(Instant::now()) {
            on_change();
        }
    }
    if let Some(error) = failed {
        on_failure(error);
    }
    registration.end()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{
        CompareObjectHandles, DuplicateHandle, DUPLICATE_SAME_ACCESS, ERROR_NOT_FOUND, WAIT_FAILED,
    };
    use windows::Win32::Media::Audio::{eCommunications, eRender, DEVICE_STATE_ACTIVE};
    use windows::Win32::System::Registry::{
        RegCreateKeyExW, RegDeleteKeyW, RegDeleteTreeW, RegSetValueExW, KEY_ALL_ACCESS, REG_DWORD,
        REG_EXPAND_SZ, REG_OPTION_VOLATILE, REG_SZ, REG_VALUE_TYPE,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, WaitForSingleObject};
    use windows_core::{w, HRESULT};

    use super::*;

    const MIC: PCWSTR = w!("{0.0.1.00000000}.{6e0a2d4c-1b7f-4a39-9c2e-5d8b7f1a0c33}");
    const SPEAKERS: PCWSTR = w!("{0.0.0.00000000}.{6e0a2d4c-1b7f-4a39-9c2e-5d8b7f1a0c33}");
    const COMPOSITE_MFX: PROPERTYKEY = PROPERTYKEY {
        fmtid: FX_SETS[0],
        pid: 14,
    };
    const MFX_MODES: PROPERTYKEY = PROPERTYKEY {
        fmtid: FX_SETS[1],
        pid: 6,
    };

    fn client() -> (Arc<Shared>, IMMNotificationClient) {
        let shared = Arc::new(Shared::new().unwrap());
        let client = Client {
            shared: Arc::clone(&shared),
        }
        .into();
        (shared, client)
    }

    /// What the client does when Windows tells a microphone's change.
    fn windows_tells(watch: &CaptureWatch) {
        watch.shared.changed.store(true, Ordering::Release);
        watch.shared.wake.set();
    }

    /// True when the client noted a change: the flag and the event agree.
    fn noted(shared: &Shared) -> bool {
        let flag = shared.changed.swap(false, Ordering::AcqRel);
        // SAFETY: the event is open; a zero timeout only polls it.
        let woke = unsafe { WaitForSingleObject(shared.wake.0, 0) } == WAIT_OBJECT_0;
        assert_eq!(flag, woke, "the flag and the event disagree");
        flag
    }

    #[test]
    fn the_client_notes_the_microphones_only() {
        let (shared, client) = client();
        // SAFETY: the client is alive; the IDs are NUL-terminated.
        unsafe {
            client
                .OnDeviceStateChanged(MIC, DEVICE_STATE_ACTIVE)
                .unwrap();
            assert!(noted(&shared), "a microphone's state");
            client.OnDeviceAdded(MIC).unwrap();
            assert!(noted(&shared), "a microphone added");
            client.OnDeviceRemoved(MIC).unwrap();
            assert!(noted(&shared), "a microphone removed");

            client
                .OnDeviceStateChanged(SPEAKERS, DEVICE_STATE_ACTIVE)
                .unwrap();
            client.OnDeviceAdded(SPEAKERS).unwrap();
            client.OnDeviceRemoved(SPEAKERS).unwrap();
            assert!(!noted(&shared), "an output");
            client.OnDeviceAdded(w!("{0.0.1")).unwrap();
            client.OnDeviceAdded(PCWSTR::null()).unwrap();
            assert!(!noted(&shared), "a short or missing ID");

            client
                .OnDefaultDeviceChanged(eCapture, eConsole, MIC)
                .unwrap();
            assert!(noted(&shared), "another default microphone");
            client
                .OnDefaultDeviceChanged(eCapture, eConsole, PCWSTR::null())
                .unwrap();
            assert!(noted(&shared), "no default microphone left");
            client
                .OnDefaultDeviceChanged(eRender, eConsole, SPEAKERS)
                .unwrap();
            client
                .OnDefaultDeviceChanged(eCapture, eCommunications, MIC)
                .unwrap();
            assert!(!noted(&shared), "the default output, or another role's");
        }
    }

    #[test]
    fn the_client_notes_a_microphone_s_effects_only() {
        let (shared, client) = client();
        // SAFETY: as above.
        unsafe {
            client.OnPropertyValueChanged(MIC, COMPOSITE_MFX).unwrap();
            assert!(noted(&shared), "the composite effects");
            client.OnPropertyValueChanged(MIC, MFX_MODES).unwrap();
            assert!(noted(&shared), "the processing modes");
            client
                .OnPropertyValueChanged(MIC, PKEY_Device_FriendlyName)
                .unwrap();
            assert!(!noted(&shared), "the name");
            client
                .OnPropertyValueChanged(SPEAKERS, COMPOSITE_MFX)
                .unwrap();
            assert!(!noted(&shared), "an output's effects");
        }
    }

    #[test]
    fn a_burst_of_changes_is_told_once_when_quiet() {
        let quiet = Duration::from_millis(500);
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut debounce = Debounce::new(quiet);
        assert_eq!(debounce.wait(t0), None, "nothing under way");
        assert!(!debounce.take_due(t0 + ms(10_000)));
        debounce.note(t0);
        debounce.note(t0 + ms(100));
        assert_eq!(debounce.wait(t0 + ms(100)), Some(quiet));
        assert_eq!(debounce.wait(t0 + ms(599)), Some(ms(1)));
        assert!(!debounce.take_due(t0 + ms(599)), "told before it is quiet");
        assert!(debounce.take_due(t0 + ms(600)));
        assert!(!debounce.take_due(t0 + ms(700)), "told twice");
        assert_eq!(debounce.wait(t0 + ms(700)), None);
        // A new burst starts its own count.
        debounce.note(t0 + ms(800));
        assert!(!debounce.take_due(t0 + ms(1_299)));
        assert!(debounce.take_due(t0 + ms(1_300)));
    }

    #[test]
    fn a_burst_that_never_ends_is_still_told() {
        let quiet = Duration::from_millis(500);
        let t0 = Instant::now();
        let mut debounce = Debounce::new(quiet);
        let mut told = Vec::new();
        for step in 0..60u64 {
            let now = t0 + Duration::from_millis(step * 100);
            debounce.note(now);
            if debounce.take_due(now) {
                told.push(step);
            }
        }
        // Every 2 s (four quiet periods), counted from each burst's first
        // change.
        assert_eq!(told, [20, 41]);
    }

    #[test]
    fn the_wait_is_rounded_up_to_the_millisecond() {
        assert_eq!(wait_ms(None), INFINITE);
        assert_eq!(wait_ms(Some(Duration::ZERO)), 0);
        assert_eq!(wait_ms(Some(Duration::from_micros(1))), 1);
        assert_eq!(wait_ms(Some(Duration::from_micros(1_001))), 2);
        assert_eq!(wait_ms(Some(Duration::from_secs(u64::MAX))), INFINITE - 1);
    }

    /// A volatile scratch key under `HKCU\Software\LiveChat.test`, laid out
    /// as the audio service's capture key; deleted on drop.
    struct Scratch {
        path: String,
        root: Key,
    }

    impl Scratch {
        fn new() -> Scratch {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = format!(
                r"Software\LiveChat.test\capture-watch-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let root = create(HKEY_CURRENT_USER, &path);
            Scratch { path, root }
        }

        fn set_raw(&self, path: &str, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) {
            let key = create(self.root.0, path);
            // SAFETY: the key is open; the data lives for the call.
            let status =
                unsafe { RegSetValueExW(key.0, &HSTRING::from(name), None, kind, Some(data)) };
            assert_eq!(status, ERROR_SUCCESS);
        }

        fn set(&self, path: &str, name: &str, data: &str) {
            self.set_raw(path, name, REG_SZ, &wide(data));
        }

        fn set_dword(&self, path: &str, name: &str, value: u32) {
            self.set_raw(path, name, REG_DWORD, &value.to_le_bytes());
        }

        /// Deletes `path`, the key itself included.
        fn delete(&self, path: &str) {
            remove(self.root.0, path);
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            remove(HKEY_CURRENT_USER, &self.path);
        }
    }

    fn wide(text: &str) -> Vec<u8> {
        text.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    fn remove(parent: HKEY, path: &str) {
        // SAFETY: the parent is open; the string lives for the call.
        let _emptied = unsafe { RegDeleteTreeW(parent, &HSTRING::from(path)) };
        // SAFETY: as above.
        let _deleted = unsafe { RegDeleteKeyW(parent, &HSTRING::from(path)) };
        assert!(open(parent, path).is_none(), "{path} is still there");
    }

    fn create(parent: HKEY, path: &str) -> Key {
        let mut key = HKEY::default();
        // SAFETY: `key` receives the handle; the string lives for the call.
        let status = unsafe {
            RegCreateKeyExW(
                parent,
                &HSTRING::from(path),
                None,
                PCWSTR::null(),
                REG_OPTION_VOLATILE,
                KEY_ALL_ACCESS,
                None,
                &mut key,
                None,
            )
        };
        assert_eq!(status, ERROR_SUCCESS, "{path}");
        Key(key)
    }

    const ENDPOINT: &str = "{6e0a2d4c-1b7f-4a39-9c2e-5d8b7f1a0c33}";
    const OTHER: &str = "{aaaaaaaa-1111-2222-3333-444444444444}";
    const COMPOSITE: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},14";

    #[test]
    fn the_fingerprint_follows_the_effects_and_nothing_else() {
        let scratch = Scratch::new();
        scratch.set(&format!(r"{ENDPOINT}\FxProperties"), COMPOSITE, "{ours}");
        scratch.set(&format!(r"{ENDPOINT}\Properties"), "name", "Shure MV7");
        let print = || fx_fingerprint(&scratch.root);
        let first = print();
        assert_eq!(print(), first, "the same keys, another print");

        scratch.set(&format!(r"{ENDPOINT}\Properties"), "name", "Micro");
        scratch.set_dword(ENDPOINT, "DeviceState", 1);
        assert_eq!(print(), first, "a change outside the effects");

        scratch.set(&format!(r"{ENDPOINT}\FxProperties"), COMPOSITE, "{driver}");
        let rewritten = print();
        assert_ne!(rewritten, first, "the effects rewritten");

        let fx = format!(r"{ENDPOINT}\FxProperties");
        scratch.set_raw(&fx, COMPOSITE, REG_EXPAND_SZ, &wide("{driver}"));
        let retyped = print();
        assert_ne!(retyped, rewritten, "the same data, another type");

        scratch.set(&format!(r"{OTHER}\FxProperties"), COMPOSITE, "{ours}");
        let added = print();
        assert_ne!(added, retyped, "another microphone's effects");

        scratch.delete(&fx);
        let removed = print();
        assert_ne!(removed, added, "the effects removed");
        drop(create(scratch.root.0, &fx));
        assert_eq!(print(), removed, "an empty FxProperties, as none");
        scratch.delete(&fx);

        // The same effects, moved to the other microphone.
        scratch.set(&fx, COMPOSITE, "{ours}");
        scratch.delete(&format!(r"{OTHER}\FxProperties"));
        assert_ne!(print(), removed, "the effects moved");
    }

    /// A second handle on the object `handle` names.
    fn witness(handle: HANDLE) -> HANDLE {
        let mut copy = HANDLE::default();
        // SAFETY: `handle` is open; `copy` lives for the call.
        unsafe {
            let me = GetCurrentProcess();
            DuplicateHandle(me, handle, me, &mut copy, 0, false, DUPLICATE_SAME_ACCESS)
        }
        .unwrap();
        copy
    }

    /// True while `handle` names the object `witness` holds. A closed
    /// handle names none, or, its value taken again since, another object.
    fn names(handle: HANDLE, witness: HANDLE) -> bool {
        // SAFETY: only compares; a closed handle makes it answer false.
        unsafe { CompareObjectHandles(handle, witness) }.as_bool()
    }

    #[test]
    fn events_and_keys_close_their_handles() {
        // Each handle is checked by its own object: counting the process's
        // handles would count the ones other tests open meanwhile.
        let scratch = Scratch::new();
        let event = Event::new().unwrap();
        let key = open(HKEY_CURRENT_USER, &scratch.path).unwrap();
        let handles = [event.0, HANDLE(key.0 .0)];
        let witnesses = handles.map(witness);
        for (handle, witness) in handles.iter().zip(&witnesses) {
            assert!(names(*handle, *witness), "the witness of another object");
        }
        drop(event);
        drop(key);
        for (what, (handle, witness)) in ["event", "key"].iter().zip(handles.iter().zip(witnesses))
        {
            assert!(!names(*handle, witness), "the {what}'s handle stays open");
            // SAFETY: the witness is open, and closed once.
            unsafe { CloseHandle(witness) }.unwrap();
        }
    }

    #[test]
    fn the_print_of_a_deleted_key_ends() {
        let scratch = Scratch::new();
        scratch.set(&format!(r"{ENDPOINT}\FxProperties"), COMPOSITE, "{ours}");
        let key = open(HKEY_CURRENT_USER, &scratch.path).unwrap();
        // Deleted under the open handle: every read of it now fails.
        drop(scratch);
        let raw = key.0 .0 as usize;
        let (done, ended) = mpsc::channel();
        std::thread::spawn(move || {
            // Borrowed: `key` closes the handle.
            let borrowed = std::mem::ManuallyDrop::new(Key(HKEY(raw as *mut _)));
            done.send(fx_fingerprint(&borrowed)).unwrap();
        });
        assert!(
            ended.recv_timeout(Duration::from_secs(5)).is_ok(),
            "the print never ends"
        );
        drop(key);
    }

    #[test]
    fn a_rewrite_of_the_effects_is_told_once_and_other_writes_not_at_all() {
        let scratch = Scratch::new();
        scratch.set(&format!(r"{ENDPOINT}\FxProperties"), COMPOSITE, "{ours}");
        let (told, heard) = mpsc::channel();
        let mut watch = watching(scratch.path.clone(), move || told.send(()).unwrap());
        scratch.set(&format!(r"{ENDPOINT}\Properties"), "name", "Micro");
        scratch.set_dword(ENDPOINT, "DeviceState", 1);
        assert!(
            heard.recv_timeout(Duration::from_millis(400)).is_err(),
            "told without a change of the effects"
        );
        // A driver update rewrites several values at once.
        for clsid in ["{driver}", "{driver-2}", "{driver-3}"] {
            scratch.set(&format!(r"{ENDPOINT}\FxProperties"), COMPOSITE, clsid);
        }
        heard
            .recv_timeout(Duration::from_secs(5))
            .expect("the rewrite is not told");
        assert!(
            heard.recv_timeout(Duration::from_millis(400)).is_err(),
            "one burst told twice"
        );
        assert_eq!(watch.stop(), Ok(()));
    }

    /// What `UnregisterEndpointNotificationCallback` answers for a client
    /// the enumerator does not know: `E_NOTFOUND`, documented since Windows
    /// Vista and Windows Server 2008.
    const NOT_REGISTERED: HRESULT = HRESULT::from_win32(ERROR_NOT_FOUND.0);

    /// True while `client` is registered with the device enumerator: only a
    /// registered client can be unregistered. Any answer but the documented
    /// one fails the test rather than pass for "not registered".
    fn still_registered(enumerator: &IMMDeviceEnumerator, client: &IMMNotificationClient) -> bool {
        // SAFETY: COM is initialised on the calling thread.
        match unsafe { enumerator.UnregisterEndpointNotificationCallback(client) } {
            Ok(()) => true,
            Err(error) if error.code() == NOT_REGISTERED => false,
            Err(error) => panic!("unregistering answered {error}"),
        }
    }

    #[test]
    fn the_client_is_registered_until_the_registration_ends() {
        let _com = ComScope::new(COINIT_MULTITHREADED);
        let (_shared, client) = client();
        let registration = Registration::new(client.clone()).unwrap();
        let enumerator = registration.enumerator.clone();
        assert_eq!(registration.end(), Ok(()), "the client was not registered");
        assert!(
            !still_registered(&enumerator, &client),
            "the client is still registered"
        );
    }

    #[test]
    fn a_dropped_registration_unregisters_its_client() {
        let _com = ComScope::new(COINIT_MULTITHREADED);
        let (_shared, client) = client();
        let registration = Registration::new(client.clone()).unwrap();
        let enumerator = registration.enumerator.clone();
        drop(registration);
        assert!(
            !still_registered(&enumerator, &client),
            "the client is still registered"
        );
    }

    #[test]
    fn an_end_windows_refuses_is_told() {
        let _com = ComScope::new(COINIT_MULTITHREADED);
        let (_shared, client) = client();
        // SAFETY: COM is initialised on this thread.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.unwrap();
        // Never registered: Windows refuses to unregister it.
        let registration = Registration {
            enumerator,
            client,
            registered: true,
        };
        assert_eq!(
            registration.end(),
            Err(windows_core::Error::from(NOT_REGISTERED).message()),
            "the refusal is not told"
        );
    }

    #[test]
    fn the_watch_registers_its_client_and_stops_cleanly() {
        let (failed, failure) = mpsc::channel();
        let mut watch = CaptureWatch::start(
            Duration::from_millis(50),
            || {},
            move |error| failed.send(error).unwrap(),
        )
        .unwrap();
        // Unregistering fails for a client that was not registered.
        assert_eq!(watch.stop(), Ok(()));
        assert_eq!(watch.stop(), Ok(()), "stopped twice");
        assert_eq!(
            failure.try_recv(),
            Err(mpsc::TryRecvError::Disconnected),
            "a failure told"
        );
    }

    /// A watch of `path` under `HKCU`, once its client is registered and
    /// the key watched.
    fn watching(path: String, on_change: impl FnMut() + Send + 'static) -> CaptureWatch {
        let (ready, started) = mpsc::channel();
        let failed = ready.clone();
        let place = Place {
            hive: Hive::CurrentUser,
            path,
        };
        let watch = CaptureWatch::start_at(
            place,
            Duration::from_millis(50),
            on_change,
            move |error| {
                let _told = failed.send(Err(error));
            },
            Registration::new,
            move || ready.send(Ok(())).unwrap(),
            wait_for,
        )
        .unwrap();
        assert_eq!(
            started.recv_timeout(Duration::from_secs(5)),
            Ok(Ok(())),
            "the watch never started"
        );
        watch
    }

    /// The audio service answering a registration once `released` says so
    /// (or after `longest`).
    fn late_service(
        released: mpsc::Receiver<()>,
        longest: Duration,
    ) -> impl FnOnce(IMMNotificationClient) -> Result<Registration, String> + Send {
        move |client| {
            let _answered = released.recv_timeout(longest);
            Registration::new(client)
        }
    }

    fn scratch_place(scratch: &Scratch) -> Place {
        Place {
            hive: Hive::CurrentUser,
            path: scratch.path.clone(),
        }
    }

    #[test]
    fn a_watch_starts_without_waiting_for_the_audio_service() {
        let scratch = Scratch::new();
        let (release, released) = mpsc::channel();
        let began = Instant::now();
        let mut watch = CaptureWatch::start_at(
            scratch_place(&scratch),
            Duration::from_millis(50),
            || {},
            |_| {},
            late_service(released, Duration::from_secs(5)),
            || {},
            wait_for,
        )
        .unwrap();
        let waited = began.elapsed();
        assert!(
            waited < Duration::from_secs(1),
            "the start waited {waited:?} for the audio service"
        );
        release.send(()).unwrap();
        assert_eq!(watch.stop(), Ok(()));
    }

    #[test]
    fn a_client_the_audio_service_refuses_is_told_once_started() {
        let scratch = Scratch::new();
        let (failed, failure) = mpsc::channel();
        let (ready, started) = mpsc::channel::<()>();
        let mut watch = CaptureWatch::start_at(
            scratch_place(&scratch),
            Duration::from_millis(50),
            || {},
            move |error| failed.send(error).unwrap(),
            |_client| Err("refused".to_owned()),
            move || ready.send(()).unwrap(),
            wait_for,
        )
        .expect("the start waited for the refusal");
        assert_eq!(
            failure.recv_timeout(Duration::from_secs(5)),
            Ok("refused".to_owned()),
            "the refusal is not told"
        );
        // Told once, and to `on_failure` only.
        assert_eq!(watch.stop(), Ok(()));
        assert_eq!(
            failure.try_recv(),
            Err(mpsc::TryRecvError::Disconnected),
            "told twice"
        );
        assert_eq!(
            started.try_recv(),
            Err(mpsc::TryRecvError::Disconnected),
            "ready without a client"
        );
    }

    #[test]
    fn a_stop_tells_an_end_the_audio_service_refuses() {
        let scratch = Scratch::new();
        let mut watch = CaptureWatch::start_at(
            scratch_place(&scratch),
            Duration::from_millis(50),
            || {},
            |_| {},
            |client| {
                // SAFETY: COM is initialised on the watching thread.
                let enumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                    .map_err(|error| error.message())?;
                // Never registered: the end is refused.
                Ok(Registration {
                    enumerator,
                    client,
                    registered: true,
                })
            },
            || {},
            wait_for,
        )
        .unwrap();
        assert_eq!(
            watch.stop(),
            Err(windows_core::Error::from(NOT_REGISTERED).message())
        );
    }

    #[test]
    fn a_stop_tells_a_watch_that_panicked() {
        let scratch = Scratch::new();
        let mut watch = CaptureWatch::start_at(
            scratch_place(&scratch),
            Duration::from_millis(50),
            || {},
            |_| {},
            |_client| panic!("the audio service panics (on purpose)"),
            || {},
            wait_for,
        )
        .unwrap();
        assert_eq!(watch.stop(), Err("the capture watch panicked".to_owned()));
    }

    #[test]
    fn a_wait_that_fails_is_told_once_and_the_client_unregistered() {
        let scratch = Scratch::new();
        let (failed, failure) = mpsc::channel();
        let (ready, started) = mpsc::channel::<()>();
        let mut watch = CaptureWatch::start_at(
            scratch_place(&scratch),
            Duration::from_millis(50),
            || {},
            move |error| failed.send(error).unwrap(),
            Registration::new,
            move || ready.send(()).unwrap(),
            |_handles: &[HANDLE], _ms| WAIT_FAILED,
        )
        .unwrap();
        started
            .recv_timeout(Duration::from_secs(5))
            .expect("the watch never started");
        assert_eq!(
            failure.recv_timeout(Duration::from_secs(5)),
            Ok(format!("wait {WAIT_FAILED:?}")),
            "a failed wait is not told"
        );
        // The watch ended there and unregistered its client: the stop says
        // so, and nothing more is told.
        assert_eq!(watch.stop(), Ok(()));
        assert_eq!(
            failure.try_recv(),
            Err(mpsc::TryRecvError::Disconnected),
            "told twice"
        );
    }

    #[test]
    fn a_stop_never_waits_long_for_the_audio_service() {
        let scratch = Scratch::new();
        let (release, released) = mpsc::channel();
        let mut watch = CaptureWatch::start_at(
            scratch_place(&scratch),
            Duration::from_millis(50),
            || {},
            |_| {},
            late_service(released, Duration::from_secs(10)),
            || {},
            wait_for,
        )
        .unwrap();
        let began = Instant::now();
        assert!(watch.stop().is_err(), "a stop that gave up is not told");
        let waited = began.elapsed();
        assert!(
            waited < STOP_WAIT + Duration::from_secs(1),
            "the stop waited {waited:?}"
        );
        // The thread left behind ends once the service answers.
        release.send(()).unwrap();
    }

    /// The capture key of a scratch tree, not made yet.
    fn capture_key(scratch: &Scratch) -> String {
        format!(r"{}\Capture", scratch.path)
    }

    fn told(heard: &mpsc::Receiver<()>, what: &str) {
        heard.recv_timeout(Duration::from_secs(5)).expect(what);
    }

    fn quiet(heard: &mpsc::Receiver<()>) -> bool {
        heard.recv_timeout(Duration::from_millis(400)).is_err()
    }

    #[test]
    fn a_watch_without_its_key_listens_then_watches_the_key_once_made() {
        let scratch = Scratch::new();
        let (tell, heard) = mpsc::channel();
        let mut watch = watching(capture_key(&scratch), move || tell.send(()).unwrap());
        let fx = format!(r"Capture\{ENDPOINT}\FxProperties");
        scratch.set(&fx, COMPOSITE, "{ours}");
        assert!(quiet(&heard), "told about a key not watched yet");
        windows_tells(&watch);
        told(&heard, "the first microphone is not told");
        scratch.set(&fx, COMPOSITE, "{driver}");
        told(&heard, "the key made since the start is not watched");
        assert_eq!(watch.stop(), Ok(()));
    }

    #[test]
    fn a_watch_whose_key_goes_away_watches_the_one_made_again() {
        let scratch = Scratch::new();
        let fx = format!(r"Capture\{ENDPOINT}\FxProperties");
        scratch.set(&fx, COMPOSITE, "{ours}");
        let (tell, heard) = mpsc::channel();
        let watch = watching(capture_key(&scratch), move || tell.send(()).unwrap());
        // Deleted under the watch's open handle.
        scratch.delete("Capture");
        told(&heard, "the key gone is not told");
        scratch.set(&fx, COMPOSITE, "{back}");
        assert!(quiet(&heard), "told about a key not watched yet");
        windows_tells(&watch);
        told(&heard, "the microphone back is not told");
        scratch.set(&fx, COMPOSITE, "{driver}");
        told(&heard, "the key made again is not watched");
        let (stopped, ended) = mpsc::channel();
        std::thread::spawn(move || {
            let mut watch = watch;
            stopped.send(watch.stop()).unwrap();
        });
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(5)),
            Ok(Ok(())),
            "the watch never stops"
        );
    }

    #[test]
    fn a_dropped_watch_ends_its_thread() {
        let (tell, heard) = mpsc::channel::<()>();
        let watch = CaptureWatch::start(
            Duration::from_millis(50),
            move || {
                let _ = &tell;
            },
            |_| {},
        )
        .unwrap();
        drop(watch);
        // `on_change` and its sender go with the thread.
        assert_eq!(
            heard.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected),
            "the thread outlived the watch"
        );
    }

    #[test]
    fn a_key_that_goes_away_is_told() {
        let scratch = Scratch::new();
        drop(create(scratch.root.0, "Capture"));
        let (tell, heard) = mpsc::channel();
        let mut watch = watching(capture_key(&scratch), move || tell.send(()).unwrap());
        // Empty: its deletion is the only write a signal can show.
        scratch.delete("Capture");
        told(&heard, "the key gone is not told");
        assert_eq!(watch.stop(), Ok(()));
    }
}
