//! A microphone held open: a WASAPI capture stream in shared mode, at the
//! endpoint's own mix format, polled and thrown away ([`CaptureStream`]).
//! Opening it is what makes Windows run the capture chain, so the LiveChat
//! APO taps the user's voice for the soundboard's meter; nothing is read.
#![allow(unsafe_code)]

use windows::core::HSTRING;
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::com::ComScope;

/// The stream's buffer (100 ns units): 200 ms, room for a late drain.
const BUFFER_HNS: i64 = 2_000_000;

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
    /// (endpoint unplugged…) leaves the rest for the next call.
    pub fn drain(&mut self) {
        loop {
            // SAFETY: a started stream of this thread.
            match unsafe { self.capture.GetNextPacketSize() } {
                Ok(0) => return,
                Ok(_) => {}
                Err(error) => {
                    tracing::debug!(error = %error.message(), "micro du vu-mètre illisible");
                    return;
                }
            }
            let mut data = std::ptr::null_mut();
            let (mut frames, mut flags) = (0u32, 0u32);
            // SAFETY: out-pointers to locals; the buffer is released at once
            // with the frame count `GetBuffer` gave, never read.
            unsafe {
                if self
                    .capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .is_err()
                {
                    return;
                }
                if self.capture.ReleaseBuffer(frames).is_err() {
                    return;
                }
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
    use super::CaptureStream;

    /// No real microphone is opened by the tests: only an endpoint that
    /// does not exist.
    #[test]
    fn an_unknown_microphone_does_not_open() {
        let opened = CaptureStream::open("{0.0.1.00000000}.{not-a-device}");
        assert!(opened.is_err());
    }
}
