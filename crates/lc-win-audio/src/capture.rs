//! A microphone held open: a WASAPI capture stream in shared mode, at the
//! endpoint's own mix format, polled and thrown away ([`CaptureStream`]).
//! Opening it is what makes Windows run the capture chain, so the LiveChat
//! APO taps the user's voice for the soundboard's meter; nothing is read.
#![allow(unsafe_code)]

use windows::core::{HRESULT, HSTRING};
use windows::Win32::Foundation::RPC_E_DISCONNECTED;
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
    AUDCLNT_SHAREMODE_SHARED,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::com::ComScope;

/// `HRESULT_FROM_WIN32(RPC_S_SERVER_UNAVAILABLE)`: the audio service's
/// process went away.
const RPC_SERVER_UNAVAILABLE: HRESULT = HRESULT::from_win32(1722);

/// The stream's buffer (100 ns units): 200 ms, room for a late drain.
const BUFFER_HNS: i64 = 2_000_000;

/// Why [`CaptureStream::drain`] stopped short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainError {
    /// The stream will never capture again: the audio service stopped or
    /// restarted (a change of the microphone component restarts it), the
    /// endpoint went away or was reset. Only a new stream captures.
    Lost(HRESULT),
    /// A failure that may pass: the rest is left for the next call.
    Passing(HRESULT),
}

impl DrainError {
    /// What `code`, the failure of a call on the stream, says of it.
    pub fn of(code: HRESULT) -> DrainError {
        let lost = code == AUDCLNT_E_DEVICE_INVALIDATED
            || code == AUDCLNT_E_SERVICE_NOT_RUNNING
            || code == AUDCLNT_E_RESOURCES_INVALIDATED
            || code == RPC_E_DISCONNECTED
            || code == RPC_SERVER_UNAVAILABLE;
        if lost {
            DrainError::Lost(code)
        } else {
            DrainError::Passing(code)
        }
    }
}

/// An open capture stream. Lives on the thread that opened it (its own COM
/// scope); stopped and released when dropped.
pub struct CaptureStream {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    /// Dropped last, after the interfaces.
    _com: ComScope,
}

impl CaptureStream {
    /// Opens the capture endpoint `endpoint_id` and starts it.
    pub fn open(endpoint_id: &str) -> Result<CaptureStream, String> {
        let com = ComScope::new(COINIT_MULTITHREADED);
        // SAFETY: COM is initialised on this thread for as long as the
        // stream lives (`com` moves into it); the mix format is freed once,
        // after `Initialize` copied it; every interface is released when
        // dropped.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|error| error.message())?;
            let device = enumerator
                .GetDevice(&HSTRING::from(endpoint_id))
                .map_err(|error| error.message())?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|error| error.message())?;
            let mix = client.GetMixFormat().map_err(|error| error.message())?;
            let initialized =
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, mix, None);
            CoTaskMemFree(Some(mix.cast_const().cast()));
            initialized.map_err(|error| error.message())?;
            let capture: IAudioCaptureClient =
                client.GetService().map_err(|error| error.message())?;
            client.Start().map_err(|error| error.message())?;
            Ok(CaptureStream {
                capture,
                client,
                _com: com,
            })
        }
    }

    /// Throws away every packet captured since the last call: how many.
    /// A failure stops there and says whether the stream is lost
    /// ([`DrainError`]).
    pub fn drain(&mut self) -> Result<u32, DrainError> {
        let failed = |error: windows::core::Error| DrainError::of(error.code());
        let mut packets = 0u32;
        loop {
            // SAFETY: a started stream of this thread.
            if unsafe { self.capture.GetNextPacketSize() }.map_err(failed)? == 0 {
                return Ok(packets);
            }
            let mut data = std::ptr::null_mut();
            let (mut frames, mut flags) = (0u32, 0u32);
            // SAFETY: out-pointers to locals; the buffer is released at once
            // with the frame count `GetBuffer` gave, never read.
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .map_err(failed)?;
                self.capture.ReleaseBuffer(frames).map_err(failed)?;
            }
            packets = packets.saturating_add(1);
        }
    }
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        // SAFETY: the stream's own started client, on its thread; the
        // interfaces are released after, then COM.
        drop(unsafe { self.client.Stop() });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex, MutexGuard};

    use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL, E_OUTOFMEMORY, HANDLE};
    use windows::Win32::Media::Audio::{
        IAudioCaptureClient_Impl, IAudioClient_Impl, AUDCLNT_E_BUFFER_ERROR,
        AUDCLNT_E_OUT_OF_ORDER, AUDCLNT_SHAREMODE, WAVEFORMATEX,
    };
    use windows_core::{implement, Interface, GUID};

    use super::*;

    /// What a fake stream holds and was asked.
    #[derive(Default)]
    struct Calls {
        /// The frame counts of the packets waiting.
        packets: VecDeque<u32>,
        /// The call that fails (`"next"`, `"get"` or `"release"`), and how.
        fails: Option<(&'static str, HRESULT)>,
        /// The frame counts released, in order.
        released: Vec<u32>,
        stopped: bool,
    }

    /// A started stream without a device: its packets and its failures are
    /// the test's.
    #[implement(IAudioClient, IAudioCaptureClient)]
    struct FakeStream(Arc<Mutex<Calls>>);

    impl FakeStream_Impl {
        fn answer(&self, call: &str) -> windows_core::Result<MutexGuard<'_, Calls>> {
            let calls = self.0.lock().unwrap();
            match calls.fails {
                Some((failing, code)) if failing == call => Err(code.into()),
                _ => Ok(calls),
            }
        }
    }

    impl IAudioCaptureClient_Impl for FakeStream_Impl {
        fn GetBuffer(
            &self,
            data: *mut *mut u8,
            frames: *mut u32,
            flags: *mut u32,
            _position: *mut u64,
            _counter: *mut u64,
        ) -> windows_core::Result<()> {
            let count = self.answer("get")?.packets.pop_front().unwrap_or(0);
            // SAFETY: the caller's out-pointers.
            unsafe {
                *data = std::ptr::null_mut();
                *frames = count;
                *flags = 0;
            }
            Ok(())
        }

        fn ReleaseBuffer(&self, frames: u32) -> windows_core::Result<()> {
            self.answer("release")?.released.push(frames);
            Ok(())
        }

        fn GetNextPacketSize(&self) -> windows_core::Result<u32> {
            Ok(self.answer("next")?.packets.front().copied().unwrap_or(0))
        }
    }

    impl IAudioClient_Impl for FakeStream_Impl {
        fn Initialize(
            &self,
            _mode: AUDCLNT_SHAREMODE,
            _flags: u32,
            _buffer: i64,
            _period: i64,
            _format: *const WAVEFORMATEX,
            _session: *const GUID,
        ) -> windows_core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn GetBufferSize(&self) -> windows_core::Result<u32> {
            Err(E_NOTIMPL.into())
        }

        fn GetStreamLatency(&self) -> windows_core::Result<i64> {
            Err(E_NOTIMPL.into())
        }

        fn GetCurrentPadding(&self) -> windows_core::Result<u32> {
            Err(E_NOTIMPL.into())
        }

        fn IsFormatSupported(
            &self,
            _mode: AUDCLNT_SHAREMODE,
            _format: *const WAVEFORMATEX,
            _closest: *mut *mut WAVEFORMATEX,
        ) -> HRESULT {
            E_NOTIMPL
        }

        fn GetMixFormat(&self) -> windows_core::Result<*mut WAVEFORMATEX> {
            Err(E_NOTIMPL.into())
        }

        fn GetDevicePeriod(
            &self,
            _default: *mut i64,
            _minimum: *mut i64,
        ) -> windows_core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn Start(&self) -> windows_core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn Stop(&self) -> windows_core::Result<()> {
            self.0.lock().unwrap().stopped = true;
            Ok(())
        }

        fn Reset(&self) -> windows_core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn SetEventHandle(&self, _event: HANDLE) -> windows_core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn GetService(
            &self,
            _iid: *const GUID,
            _out: *mut *mut c_void,
        ) -> windows_core::Result<()> {
            Err(E_NOTIMPL.into())
        }
    }

    /// A stream over a fake with `packets` waiting and the failure `fails`.
    fn fake(
        packets: &[u32],
        fails: Option<(&'static str, HRESULT)>,
    ) -> (CaptureStream, Arc<Mutex<Calls>>) {
        let calls = Arc::new(Mutex::new(Calls {
            packets: packets.iter().copied().collect(),
            fails,
            ..Calls::default()
        }));
        let client: IAudioClient = FakeStream(Arc::clone(&calls)).into();
        let stream = CaptureStream {
            capture: client.cast().unwrap(),
            client,
            _com: ComScope::new(COINIT_MULTITHREADED),
        };
        (stream, calls)
    }

    fn released(calls: &Mutex<Calls>) -> Vec<u32> {
        calls.lock().unwrap().released.clone()
    }

    /// Every packet waiting is released at its own size, then the drain
    /// returns; a stream dropped is stopped.
    #[test]
    fn a_drain_releases_every_packet_waiting_then_returns() {
        let (mut stream, calls) = fake(&[3, 2], None);
        assert_eq!(stream.drain(), Ok(2));
        assert_eq!(released(&calls), [3, 2]);
        assert_eq!(stream.drain(), Ok(0), "none left");
        assert_eq!(released(&calls), [3, 2]);
        drop(stream);
        assert!(calls.lock().unwrap().stopped);
    }

    /// A failure of any call stops the drain there and tells a lost stream
    /// from a failure that may pass; what is left waits for the next drain.
    #[test]
    fn a_drain_stops_at_a_failure_and_tells_whether_the_stream_is_lost() {
        for call in ["next", "get", "release"] {
            for (code, told) in [
                (
                    AUDCLNT_E_DEVICE_INVALIDATED,
                    DrainError::Lost(AUDCLNT_E_DEVICE_INVALIDATED),
                ),
                (E_FAIL, DrainError::Passing(E_FAIL)),
            ] {
                let (mut stream, calls) = fake(&[3, 2], Some((call, code)));
                assert_eq!(stream.drain(), Err(told), "{call} {code}");
                assert_eq!(released(&calls), [], "{call} {code}");
                calls.lock().unwrap().fails = None;
                // A failed release lost its packet; the others still wait.
                let left: &[u32] = if call == "release" { &[2] } else { &[3, 2] };
                assert_eq!(stream.drain(), Ok(left.len() as u32), "{call} {code}");
                assert_eq!(released(&calls), left, "{call} {code}");
            }
        }
    }

    /// No real microphone is opened by the tests: only an endpoint that
    /// does not exist.
    #[test]
    fn an_unknown_microphone_does_not_open() {
        let opened = CaptureStream::open("{0.0.1.00000000}.{not-a-device}");
        assert!(opened.is_err());
    }

    /// After a restart of the audio service a stream answers one of these
    /// forever: only they say it is lost; any other failure may pass.
    #[test]
    fn a_drain_tells_a_dead_stream_from_a_failure_that_may_pass() {
        for code in [
            AUDCLNT_E_DEVICE_INVALIDATED,
            AUDCLNT_E_SERVICE_NOT_RUNNING,
            AUDCLNT_E_RESOURCES_INVALIDATED,
            RPC_E_DISCONNECTED,
            HRESULT(0x8007_06BA_u32 as i32),
        ] {
            assert_eq!(DrainError::of(code), DrainError::Lost(code), "{code}");
        }
        for code in [
            E_FAIL,
            E_OUTOFMEMORY,
            AUDCLNT_E_BUFFER_ERROR,
            AUDCLNT_E_OUT_OF_ORDER,
        ] {
            assert_eq!(DrainError::of(code), DrainError::Passing(code), "{code}");
        }
    }
}
