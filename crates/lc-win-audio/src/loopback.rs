//! The captures of the replay recorder, each on a thread of its own, as
//! 48 kHz float:
//! - [`ProcessLoopback`]: the loopback of one process tree
//!   (`VAD\Process_Loopback`, Windows 10 2004 and later), in stereo: what
//!   the process plays, whatever output it plays on, before the endpoint
//!   volume. A process that plays nothing still delivers packets, of
//!   silence.
//! - [`MicCapture`]: one microphone (a capture endpoint), in mono, as the
//!   applications that record from it hear it.
//!
//! Each packet carries the performance-counter time of its first frame,
//! unless WASAPI flags that time as wrong, and says when frames were lost
//! before it.
#![allow(unsafe_code)]

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, E_FAIL, E_NOINTERFACE, HANDLE};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, IAgileObject, IAgileObject_Impl, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{implement, Interface, Ref, HRESULT, PCWSTR};

use crate::com::ComScope;

/// Rate of every capture.
pub const CAPTURE_RATE: u32 = 48_000;
/// Channels of a process loopback (interleaved).
pub const LOOPBACK_CHANNELS: usize = 2;
/// Channels of a microphone capture.
pub const MIC_CHANNELS: usize = 1;
/// `WAVE_FORMAT_IEEE_FLOAT`.
const IEEE_FLOAT: u16 = 3;
/// `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`: frames were lost before the
/// packet.
const DISCONTINUITY: u32 = 0x1;
/// `AUDCLNT_BUFFERFLAGS_SILENT`: the packet's data must be read as silence.
const SILENT: u32 = 0x2;
/// `AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR`: the packet's time is wrong.
const TIMESTAMP_ERROR: u32 = 0x4;
/// Buffer of the stream (100 ns units): 200 ms.
const BUFFER: i64 = 2_000_000;
/// The activation answers within this delay, or the capture fails.
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for a packet before the stop flag is checked again.
const WAIT_MS: u32 = 100;

/// One packet of the stream.
#[derive(Debug, Clone, Copy)]
pub struct Packet<'a> {
    /// Performance-counter time of the first frame (100 ns units); `None`
    /// when WASAPI flags it as wrong.
    pub ticks: Option<u64>,
    /// Frames were lost just before this packet: it does not follow the
    /// previous one.
    pub discontinuity: bool,
    /// Interleaved samples, stereo for a process and mono for a microphone
    /// (zeros for a packet flagged silent).
    pub samples: &'a [f32],
}

/// What the flags of a packet stamped `ticks` say of its time: whether
/// frames were lost before it, and its time unless flagged wrong.
fn packet_time(flags: u32, ticks: u64) -> (bool, Option<u64>) {
    (
        flags & DISCONTINUITY != 0,
        (flags & TIMESTAMP_ERROR == 0).then_some(ticks),
    )
}

/// What a capture records.
enum Source {
    /// The tree of this process.
    Process(u32),
    /// The capture endpoint of this ID.
    Microphone(String),
}

impl Source {
    fn channels(&self) -> usize {
        match self {
            Source::Process(_) => LOOPBACK_CHANNELS,
            Source::Microphone(_) => MIC_CHANNELS,
        }
    }

    fn thread_name(&self) -> String {
        match self {
            Source::Process(pid) => format!("loopback-{pid}"),
            Source::Microphone(_) => "mic-capture".to_owned(),
        }
    }
}

/// The capture of a process tree; dropping it stops the thread and waits
/// for it.
pub struct ProcessLoopback(Capture);

impl ProcessLoopback {
    /// Starts capturing the tree of process `pid`; `on_packet` runs on the
    /// capture thread for every packet. Fails when Windows refuses the
    /// capture (no such process, an older Windows).
    pub fn start(
        pid: u32,
        on_packet: impl FnMut(Packet<'_>) + Send + 'static,
    ) -> Result<ProcessLoopback, String> {
        Capture::start(Source::Process(pid), on_packet).map(ProcessLoopback)
    }

    /// The capture still runs (it ends when the process exits or its
    /// stream fails).
    pub fn is_running(&self) -> bool {
        self.0.is_running()
    }
}

/// The capture of a microphone; dropping it stops the thread and waits for
/// it.
pub struct MicCapture(Capture);

impl MicCapture {
    /// Starts capturing the capture endpoint `endpoint_id` (as
    /// `IMMDevice::GetId` names it), in mono; `on_packet` runs on the
    /// capture thread for every packet. Fails when Windows refuses the
    /// capture (no such microphone, one held in exclusive mode).
    pub fn start(
        endpoint_id: &str,
        on_packet: impl FnMut(Packet<'_>) + Send + 'static,
    ) -> Result<MicCapture, String> {
        Capture::start(Source::Microphone(endpoint_id.to_owned()), on_packet).map(MicCapture)
    }

    /// The capture still runs (it ends when the microphone is unplugged or
    /// its stream fails).
    pub fn is_running(&self) -> bool {
        self.0.is_running()
    }
}

/// A running capture thread; dropping it stops the thread and waits for it.
struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    fn start(
        source: Source,
        on_packet: impl FnMut(Packet<'_>) + Send + 'static,
    ) -> Result<Capture, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready, started) = mpsc::sync_channel(1);
        let flag = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name(source.thread_name())
            .spawn(move || run(&source, &flag, &ready, on_packet))
            .map_err(|error| error.to_string())?;
        let outcome = started
            .recv_timeout(ACTIVATION_TIMEOUT + Duration::from_secs(1))
            .unwrap_or_else(|_| Err("the capture did not start".to_owned()));
        let capture = Capture {
            stop,
            thread: Some(thread),
        };
        // On failure, dropping the capture stops and joins the thread.
        outcome.map(|()| capture)
    }

    fn is_running(&self) -> bool {
        self.thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            drop(thread.join());
        }
    }
}

/// The capture thread: opens the stream, reports, then hands every packet
/// to `on_packet` until stopped or the stream fails.
fn run(
    source: &Source,
    stop: &AtomicBool,
    ready: &mpsc::SyncSender<Result<(), String>>,
    mut on_packet: impl FnMut(Packet<'_>),
) {
    let _com = ComScope::new(COINIT_MULTITHREADED);
    // SAFETY: COM is initialised on this thread, which owns the stream
    // until it ends.
    let stream = match unsafe { Stream::open(source) } {
        Ok(stream) => stream,
        Err(error) => {
            drop(ready.send(Err(error.message())));
            return;
        }
    };
    drop(ready.send(Ok(())));
    let mut silence = Vec::new();
    while !stop.load(Ordering::Acquire) {
        // SAFETY: the event belongs to the stream, alive for the loop.
        unsafe { WaitForSingleObject(stream.event, WAIT_MS) };
        // SAFETY: as above; the stream is started.
        if unsafe { stream.drain(&mut silence, &mut on_packet) }.is_err() {
            break;
        }
    }
}

/// Signals the activation's completion to the waiting thread. Agile, as
/// `ActivateAudioInterfaceAsync` requires.
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Activated(Mutex<Option<mpsc::Sender<()>>>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        if let Some(sender) = self.0.lock().ok().and_then(|mut slot| slot.take()) {
            sender.send(()).ok();
        }
        Ok(())
    }
}

impl IAgileObject_Impl for Activated_Impl {}

/// An open, started capture stream; stopped and released on drop, its
/// event closed last (the client may signal it until released).
struct Stream {
    client: ManuallyDrop<IAudioClient>,
    capture: ManuallyDrop<IAudioCaptureClient>,
    event: HANDLE,
    /// Channels of its packets.
    channels: usize,
}

impl Stream {
    /// # Safety
    /// COM must be initialised on this thread.
    unsafe fn open(source: &Source) -> windows::core::Result<Stream> {
        // Windows converts the endpoint's format to 48 kHz float, and
        // resamples at its default quality.
        let convert = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
        // SAFETY: see the function's contract.
        let (client, flags) = unsafe {
            match source {
                Source::Process(pid) => (activate(*pid)?, convert | AUDCLNT_STREAMFLAGS_LOOPBACK),
                Source::Microphone(id) => (
                    endpoint_client(id)?,
                    convert | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                ),
            }
        };
        let channels = source.channels();
        let format = capture_format(channels);
        // SAFETY: a live client and a format of the size it reads.
        unsafe {
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER, 0, &format, None)?;
        }
        // SAFETY: an unnamed auto-reset event, closed by `Drop`.
        let event = unsafe { CreateEventW(None, false, false, PCWSTR::null())? };
        // SAFETY: the client is initialised; from here `Drop` releases the
        // event (and stops the client) on every path.
        unsafe {
            let capture = match client
                .SetEventHandle(event)
                .and_then(|()| client.GetService::<IAudioCaptureClient>())
            {
                Ok(capture) => capture,
                Err(error) => {
                    drop(CloseHandle(event));
                    return Err(error);
                }
            };
            let stream = Stream {
                client: ManuallyDrop::new(client),
                capture: ManuallyDrop::new(capture),
                event,
                channels,
            };
            stream.client.Start()?;
            Ok(stream)
        }
    }

    /// Hands every packet waiting to `on_packet`.
    ///
    /// # Safety
    /// The stream is started, on the thread that opened it.
    unsafe fn drain(
        &self,
        silence: &mut Vec<f32>,
        on_packet: &mut impl FnMut(Packet<'_>),
    ) -> windows::core::Result<()> {
        loop {
            // SAFETY: see the function's contract.
            if unsafe { self.capture.GetNextPacketSize()? } == 0 {
                return Ok(());
            }
            let mut data = std::ptr::null_mut();
            let (mut frames, mut flags, mut ticks) = (0u32, 0u32, 0u64);
            // SAFETY: out-pointers to locals; the buffer stays valid until
            // `ReleaseBuffer`.
            unsafe {
                self.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    None,
                    Some(&mut ticks),
                )?;
            }
            let count = frames as usize * self.channels;
            // SAFETY: the stream was initialised as 32-bit float of
            // `channels` channels: the buffer holds `frames` frames of that
            // many `f32`, and WASAPI buffers are aligned for their sample
            // type.
            let samples =
                unsafe { packet_samples(flags, data.cast::<f32>().cast_const(), count, silence) };
            let (discontinuity, ticks) = packet_time(flags, ticks);
            on_packet(Packet {
                ticks,
                discontinuity,
                samples,
            });
            // SAFETY: releases what `GetBuffer` gave, once.
            unsafe { self.capture.ReleaseBuffer(frames)? };
        }
    }
}

/// The samples of a packet: silence when WASAPI flags it silent or gives no
/// buffer, else the `count` samples at `data`.
///
/// # Safety
/// Unless the packet is flagged silent or `data` is null, `data` points at
/// `count` aligned `f32` that stay valid as long as the slice returned.
unsafe fn packet_samples(
    flags: u32,
    data: *const f32,
    count: usize,
    silence: &mut Vec<f32>,
) -> &[f32] {
    if flags & SILENT != 0 || data.is_null() {
        silence.clear();
        silence.resize(count, 0.0);
        silence
    } else {
        // SAFETY: see the function's contract.
        unsafe { std::slice::from_raw_parts(data, count) }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: the client, its service and the event are this stream's
        // own; each is released once, the event after the client that
        // signals it.
        unsafe {
            drop(self.client.Stop());
            ManuallyDrop::drop(&mut self.capture);
            ManuallyDrop::drop(&mut self.client);
            drop(CloseHandle(self.event));
        }
    }
}

/// The 32-bit float format of a capture of `channels` channels at
/// [`CAPTURE_RATE`].
fn capture_format(channels: usize) -> WAVEFORMATEX {
    // One or two channels: the sizes fit.
    let channels = channels as u16;
    let block = channels * 4;
    WAVEFORMATEX {
        wFormatTag: IEEE_FLOAT,
        nChannels: channels,
        nSamplesPerSec: CAPTURE_RATE,
        nAvgBytesPerSec: CAPTURE_RATE * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// The audio client of the capture endpoint `id`.
///
/// # Safety
/// COM must be initialised on this thread.
unsafe fn endpoint_client(id: &str) -> windows::core::Result<IAudioClient> {
    // SAFETY: see the function's contract; every interface is released
    // when dropped.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        enumerator
            .GetDevice(&HSTRING::from(id))?
            .Activate(CLSCTX_ALL, None)
    }
}

/// Activates the process loopback client of `pid`'s tree.
///
/// # Safety
/// COM must be initialised on this thread.
unsafe fn activate(pid: u32) -> windows::core::Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // Points at `params` on this stack: never cleared as a PROPVARIANT
    // (that would free memory it does not own).
    let blob = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&raw mut params).cast(),
                    },
                },
            }),
        },
    });
    let (sender, done) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler =
        Activated(Mutex::new(Some(sender))).into();
    // SAFETY: `params` and `blob` outlive the call, which copies them; the
    // handler is agile.
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&raw const *blob),
            &handler,
        )?
    };
    done.recv_timeout(ACTIVATION_TIMEOUT)
        .map_err(|_| windows::core::Error::new(E_FAIL, "process loopback activation timed out"))?;
    let mut result = HRESULT(0);
    let mut interface = None;
    // SAFETY: the operation completed (its handler was called).
    unsafe { operation.GetActivateResult(&mut result, &mut interface)? };
    result.ok()?;
    interface
        .ok_or_else(|| windows::core::Error::from(E_NOINTERFACE))?
        .cast()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use super::*;

    /// A microphone as Windows names it (a made-up ID).
    const MIC: &str = "{0.0.1.00000000}.{00000000-0000-4000-8000-0000000000a1}";

    #[test]
    fn a_process_is_captured_in_stereo_and_a_microphone_in_mono() {
        // The recorder's lanes: A3 and up stereo, A1 mono.
        assert_eq!(Source::Process(7).channels(), 2);
        assert_eq!(Source::Microphone(MIC.to_owned()).channels(), 1);
    }

    #[test]
    fn each_capture_thread_is_named_after_its_source() {
        let names = [
            Source::Process(7).thread_name(),
            Source::Process(8).thread_name(),
            Source::Microphone(MIC.to_owned()).thread_name(),
        ];
        assert!(names[0].contains('7'), "{names:?}");
        assert!(names.iter().all(|name| !name.is_empty()), "{names:?}");
        assert!(
            names[0] != names[1] && names[0] != names[2] && names[1] != names[2],
            "{names:?}"
        );
    }

    /// A capture whose thread stands in for the WASAPI one (no audio
    /// device is opened): it runs until stopped, or has already ended.
    fn stand_in(running: bool) -> Capture {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while running && !flag.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        while !running && !thread.is_finished() {
            std::thread::yield_now();
        }
        Capture {
            stop,
            thread: Some(thread),
        }
    }

    #[test]
    fn a_capture_runs_until_its_thread_ends() {
        assert!(MicCapture(stand_in(true)).is_running());
        assert!(!MicCapture(stand_in(false)).is_running());
        assert!(ProcessLoopback(stand_in(true)).is_running());
        assert!(!ProcessLoopback(stand_in(false)).is_running());
    }

    /// The performance counter now, in 100 ns units.
    fn now_100ns() -> u64 {
        let ticks = u128::from(crate::qpc_now()) * 10_000_000 / u128::from(crate::qpc_frequency());
        u64::try_from(ticks).unwrap()
    }

    #[test]
    fn a_packet_flagged_late_or_mistimed_says_so() {
        assert_eq!(packet_time(0, 7), (false, Some(7)));
        assert_eq!(packet_time(DISCONTINUITY, 7), (true, Some(7)));
        assert_eq!(packet_time(TIMESTAMP_ERROR, 7), (false, None));
        assert_eq!(
            packet_time(DISCONTINUITY | TIMESTAMP_ERROR, 7),
            (true, None)
        );
        // Silence says nothing of the time.
        assert_eq!(packet_time(SILENT, 7), (false, Some(7)));
        assert_eq!(
            packet_time(!(DISCONTINUITY | TIMESTAMP_ERROR), 7),
            (false, Some(7))
        );
        // The flags are WASAPI's.
        assert_eq!([DISCONTINUITY, SILENT, TIMESTAMP_ERROR], [0x1, 0x2, 0x4]);
    }

    #[test]
    fn a_capture_asks_for_48_khz_float_of_its_channels() {
        for (channels, block) in [(MIC_CHANNELS, 4), (LOOPBACK_CHANNELS, 8)] {
            let format = capture_format(channels);
            assert_eq!(
                (
                    format.wFormatTag,
                    format.nChannels,
                    format.nSamplesPerSec,
                    format.nBlockAlign,
                    format.wBitsPerSample,
                    format.cbSize
                ),
                (IEEE_FLOAT, channels as u16, 48_000, block, 32, 0)
            );
            let per_second = format.nAvgBytesPerSec;
            assert_eq!(per_second, 48_000 * u32::from(block));
        }
        assert_eq!((MIC_CHANNELS, LOOPBACK_CHANNELS), (1, 2));
    }

    /// No real microphone is opened by the tests: only IDs no endpoint
    /// has.
    #[test]
    fn a_microphone_that_does_not_exist_is_not_captured() {
        for id in [
            "{0.0.1.00000000}.{00000000-0000-0000-0000-000000000000}",
            "not an endpoint",
        ] {
            let started = Instant::now();
            let refused = MicCapture::start(id, move |_| panic!("a packet from {id}"));
            assert!(refused.is_err(), "{id}");
            assert!(started.elapsed() < Duration::from_secs(2), "{id}");
        }
    }

    #[test]
    fn a_packet_flagged_silent_reads_as_silence() {
        let sound = [0.5f32; 8];
        // Left over from an earlier packet: never read back.
        let mut silence = vec![1.0f32; 3];
        // SAFETY: `sound` holds the 8 samples read and outlives them.
        let heard = unsafe { packet_samples(0, sound.as_ptr(), 8, &mut silence) };
        assert_eq!(heard, sound.as_slice());
        // Another flag set beside it (a discontinuity) changes nothing.
        // SAFETY: as above.
        let flagged = unsafe { packet_samples(SILENT | 0x1, sound.as_ptr(), 8, &mut silence) };
        assert_eq!(flagged, [0.0f32; 8].as_slice());
        // SAFETY: a null buffer is never read.
        let missing = unsafe { packet_samples(0, std::ptr::null(), 4, &mut silence) };
        assert_eq!(missing, [0.0f32; 4].as_slice());
    }

    /// Longest wait for the first packets of a capture. On an idle machine
    /// the first one comes in tens of milliseconds; on the CI's Windows
    /// runner (no audio output, 4 CPUs) kept busy by 16 spinning
    /// processes, it came 0.9 to 1.1 s after the capture began, then one
    /// every 10 ms.
    const FIRST_PACKET: Duration = Duration::from_secs(10);

    /// The capture of this test process, which plays nothing: no sound of
    /// the user is ever captured. Only the plumbing is checked (start,
    /// packets of silence stamped by the performance counter, stop);
    /// hearing a real application is a manual test. The CI's Windows
    /// runners have no audio output and still capture a process; a machine
    /// that refuses the activation must have no output either, and the
    /// test then says so.
    #[test]
    fn capturing_a_silent_process_starts_hears_nothing_and_stops() {
        let packets = Arc::new(AtomicUsize::new(0));
        let loud = Arc::new(AtomicUsize::new(0));
        let mistimed = Arc::new(AtomicUsize::new(0));
        let (count, heard, wrong) = (
            Arc::clone(&packets),
            Arc::clone(&loud),
            Arc::clone(&mistimed),
        );
        let capture = ProcessLoopback::start(std::process::id(), move |packet| {
            count.fetch_add(1, Ordering::Relaxed);
            if packet.samples.iter().any(|sample| *sample != 0.0) {
                heard.fetch_add(1, Ordering::Relaxed);
            }
            assert_eq!(packet.samples.len() % LOOPBACK_CHANNELS, 0);
            // Stamped by the performance counter in 100 ns units, a moment
            // ago (at most the 200 ms buffer and a scheduling delay).
            let now = now_100ns();
            match packet.ticks {
                Some(ticks) if ticks <= now && now - ticks < 10_000_000 => {}
                _ => {
                    wrong.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        let capture = match capture {
            Ok(capture) => capture,
            // Only a machine without sound may refuse the activation:
            // there is nothing to capture there. With an output, the
            // capture must start.
            Err(error) => {
                let outputs = crate::sessions::active_outputs().unwrap_or(0);
                assert_eq!(outputs, 0, "refused with {outputs} output(s): {error}");
                eprintln!("process loopback unavailable here: {error}");
                return;
            }
        };
        // A loaded machine delays the first packet: wait for the packets
        // (about 100 ms of them) rather than for a fixed time.
        let began = Instant::now();
        while packets.load(Ordering::Relaxed) < 10 && began.elapsed() < FIRST_PACKET {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(capture.is_running());
        assert!(
            packets.load(Ordering::Relaxed) >= 10,
            "{} packets in {FIRST_PACKET:?}: a silent process still delivers some",
            packets.load(Ordering::Relaxed)
        );
        let stopping = Instant::now();
        drop(capture);
        assert!(stopping.elapsed() < Duration::from_secs(1));
        let stopped_at = packets.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            packets.load(Ordering::Relaxed),
            stopped_at,
            "packets after the stop"
        );
        assert_eq!(loud.load(Ordering::Relaxed), 0);
        assert_eq!(
            mistimed.load(Ordering::Relaxed),
            0,
            "packets stamped off the counter"
        );
        eprintln!("{} packets", packets.load(Ordering::Relaxed));
    }
}
