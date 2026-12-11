//! The check after an installation, on this PC: each microphone just
//! equipped is opened in shared mode on a thread of its own, and the APO's
//! section is read until `lc_mic_setup::check::Watch` decides them all.
//! What is decided, and when, is `Watch`'s (tested on every OS); this
//! module only feeds it what the microphones and the section say.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lc_mic_ring::{endpoint_key, live_readers};
use lc_mic_setup::check::{Check, Watch, WAIT_MS};
use lc_mic_setup::cli::EndpointId;
use lc_win_audio::capture::CaptureStream;
use lc_win_audio::{capture_devices, now_ms, DeviceState, LinkError, MicLink};

/// How long a microphone may take to open: the engine has just restarted.
const OPEN_WAIT: Duration = Duration::from_secs(2);
/// Pause between two attempts to open a microphone.
const OPEN_RETRY: Duration = Duration::from_millis(100);
/// How often the section is read.
const POLL: Duration = Duration::from_millis(50);
/// How often a held microphone's packets are thrown away.
const DRAIN: Duration = Duration::from_millis(20);
/// The whole check gives up after this long: every microphone had its
/// opening time and a whole wait.
const GIVE_UP: Duration = Duration::from_millis(2_000 + WAIT_MS + 1_000);

/// What a microphone's thread says.
enum Held {
    Opened(usize),
    Failed(usize, String),
}

/// Opens `id` (retrying for `OPEN_WAIT`) and keeps it started until `stop`.
fn hold(index: usize, id: String, stop: Arc<AtomicBool>, tell: mpsc::Sender<Held>) {
    let until = Instant::now() + OPEN_WAIT;
    let mut stream = loop {
        match CaptureStream::open(&id) {
            Ok(stream) => break stream,
            Err(error) if Instant::now() >= until || stop.load(Ordering::Acquire) => {
                let _told = tell.send(Held::Failed(index, error));
                return;
            }
            Err(_) => std::thread::sleep(OPEN_RETRY),
        }
    };
    let _told = tell.send(Held::Opened(index));
    while !stop.load(Ordering::Acquire) {
        let _drained = stream.drain();
        std::thread::sleep(DRAIN);
    }
}

/// One answer per microphone of `endpoints`, in order.
pub fn check(endpoints: &[EndpointId]) -> Vec<Check> {
    let mut watch = Watch::new(endpoints.iter().map(|e| endpoint_key(&e.id)).collect());
    let devices = match capture_devices() {
        Ok(devices) => devices,
        Err(error) => {
            for index in 0..endpoints.len() {
                watch.skip(index, &format!("microphones not listed: {error}"));
            }
            return watch.finish();
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (tell, told) = mpsc::channel();
    let mut threads: Vec<JoinHandle<()>> = Vec::new();
    for (index, endpoint) in endpoints.iter().enumerate() {
        let state = devices
            .iter()
            .find(|device| device.id.eq_ignore_ascii_case(&endpoint.id))
            .map(|device| device.state);
        if state != Some(DeviceState::Active) {
            watch.skip(index, &format!("state {state:?}"));
            continue;
        }
        let (id, stop, tell) = (endpoint.id.clone(), Arc::clone(&stop), tell.clone());
        match std::thread::Builder::new()
            .name("lc-mic-setup-check".into())
            .spawn(move || hold(index, id, stop, tell))
        {
            Ok(thread) => threads.push(thread),
            Err(error) => watch.open_failed(index, &error.to_string()),
        }
    }
    drop(tell);

    let until = Instant::now() + GIVE_UP;
    let mut link: Option<MicLink> = None;
    while !watch.done() && Instant::now() < until {
        while let Ok(held) = told.try_recv() {
            match held {
                Held::Opened(index) => watch.opened(index, now_ms()),
                Held::Failed(index, why) => watch.open_failed(index, &why),
            }
        }
        if link.is_none() {
            match MicLink::open() {
                Ok(opened) => link = Some(opened),
                // No APO has run anywhere yet: no section.
                Err(LinkError::NotFound) => {}
                Err(error) => watch.section_failed(&format!("{error:?}")),
            }
        }
        let now = now_ms();
        let live: Vec<u64> = link
            .as_ref()
            .map(|link| {
                live_readers(&link.view(), now)
                    .into_iter()
                    .flatten()
                    .map(|slot| slot.endpoint)
                    .collect()
            })
            .unwrap_or_default();
        watch.readers(now, live);
        std::thread::sleep(POLL);
    }
    stop.store(true, Ordering::Release);
    for thread in threads {
        let _joined = thread.join();
    }
    watch.finish()
}
