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

    /// Throws away every packet captured since the last call. A failure
    /// stops there and says whether the stream is lost ([`DrainError`]).
    pub fn drain(&mut self) -> Result<(), DrainError> {
        let failed = |error: windows::core::Error| DrainError::of(error.code());
        loop {
            // SAFETY: a started stream of this thread.
            if unsafe { self.capture.GetNextPacketSize() }.map_err(failed)? == 0 {
                return Ok(());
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
mod tests {
    use windows::Win32::Foundation::{E_FAIL, E_OUTOFMEMORY};
    use windows::Win32::Media::Audio::{AUDCLNT_E_BUFFER_ERROR, AUDCLNT_E_OUT_OF_ORDER};

    use super::*;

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
