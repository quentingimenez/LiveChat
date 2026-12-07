//! The headphones: the active outputs ([`render_devices`]) and a WASAPI
//! stream to one of them ([`RenderStream`]), in shared mode, 32-bit float
//! at the device's own rate and channel count (the soundboard's monitor
//! resampler converts the mix to it). The stream is polled: the mixing
//! thread asks how many frames the device takes ([`RenderStream::writable`])
//! and writes them, keeping about the latency asked for queued.
#![allow(unsafe_code)]

use windows::core::{GUID, HSTRING};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::com::ComScope;
use crate::devices::{device_id, friendly_name};

/// `WAVE_FORMAT_EXTENSIBLE`.
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x0000_0003_0000_0010_8000_00aa_0038_9b71);
/// Size of the extension of `WAVEFORMATEXTENSIBLE` after `WAVEFORMATEX`.
const EXTENSIBLE_EXTRA: u16 = 22;
/// The device buffer (100 ms, in 100 ns units): room for a late tick.
const BUFFER_HNS: i64 = 1_000_000;

/// One output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderDevice {
    /// `{0.0.0.00000000}.{guid}`.
    pub id: String,
    /// The name shown in the sound settings.
    pub name: String,
    /// The default playback device (console role).
    pub default: bool,
}

/// The active outputs, in the order Windows lists them.
pub fn render_devices() -> Result<Vec<RenderDevice>, String> {
    let _com = ComScope::new(COINIT_MULTITHREADED);
    // SAFETY: COM is initialised on this thread for the whole function; every
    // interface is released when dropped.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.message())?;
        let default = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .ok()
            .and_then(|device| device_id(&device).ok());
        let collection = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| e.message())?;
        let count = collection.GetCount().map_err(|e| e.message())?;
        let mut devices = Vec::new();
        for index in 0..count {
            let Ok(device) = collection.Item(index) else {
                continue;
            };
            let Ok(id) = device_id(&device) else {
                continue;
            };
            let name = friendly_name(&device).unwrap_or_else(|| id.clone());
            devices.push(RenderDevice {
                default: default.as_deref() == Some(id.as_str()),
                id,
                name,
            });
        }
        Ok(devices)
    }
}

/// COM in the multithreaded apartment on this thread, for as long as a
/// [`RenderStream`] lives on it.
pub struct MtaScope {
    _com: ComScope,
}

impl MtaScope {
    pub fn enter() -> MtaScope {
        MtaScope {
            _com: ComScope::new(COINIT_MULTITHREADED),
        }
    }
}

/// Why the stream could not be opened or went away (unplugged, format
/// changed…): either way the caller opens it again later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// No such output (unplugged, or no output at all).
    NotFound,
    Other(String),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderError::NotFound => f.write_str("sortie introuvable"),
            RenderError::Other(error) => write!(f, "sortie en échec : {error}"),
        }
    }
}

impl std::error::Error for RenderError {}

fn render_error(error: &windows::core::Error) -> RenderError {
    RenderError::Other(error.message())
}

/// The mix format's speaker mask: its own when the format is extensible
/// (`extensible_mask` reads it), else the one Windows would give.
fn speaker_mask(tag: u16, extra: u16, channels: u16, extensible_mask: impl FnOnce() -> u32) -> u32 {
    if tag == FORMAT_EXTENSIBLE && extra >= EXTENSIBLE_EXTRA {
        extensible_mask()
    } else {
        default_mask(channels)
    }
}

/// Speaker mask of a channel count Windows would give (front left and right
/// first), for a mix format that has none.
fn default_mask(channels: u16) -> u32 {
    match channels {
        1 => 0x4,
        2 => 0x3,
        4 => 0x33,
        6 => 0x3F,
        8 => 0x63F,
        _ => 0,
    }
}

/// 32-bit float at `rate`, `channels` channels.
fn float_format(rate: u32, channels: u16, mask: u32) -> WAVEFORMATEXTENSIBLE {
    let block = channels.saturating_mul(4);
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: FORMAT_EXTENSIBLE,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate.saturating_mul(u32::from(block)),
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: EXTENSIBLE_EXTRA,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: mask,
        SubFormat: SUBTYPE_IEEE_FLOAT,
    }
}

/// A playing stream to one output. Lives on the thread that opened it (COM
/// apartment of an [`MtaScope`]).
pub struct RenderStream {
    client: IAudioClient,
    render: IAudioRenderClient,
    rate: u32,
    channels: usize,
    target_frames: u32,
}

impl RenderStream {
    /// Opens `device_id` (`None`: the default output), keeping about
    /// `latency_ms` queued. COM must be initialised on this thread.
    pub fn open(device_id: Option<&str>, latency_ms: u32) -> Result<RenderStream, RenderError> {
        // SAFETY: COM is initialised on this thread (the caller's
        // `MtaScope`); the mix format is read then freed once; every
        // interface is released when dropped.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|error| RenderError::Other(error.message()))?;
            let device = match device_id {
                Some(id) => enumerator.GetDevice(&HSTRING::from(id)),
                None => enumerator.GetDefaultAudioEndpoint(eRender, eConsole),
            }
            .map_err(|_| RenderError::NotFound)?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|error| render_error(&error))?;
            let mix = client
                .GetMixFormat()
                .map_err(|error| render_error(&error))?;
            let mix_format = std::ptr::read_unaligned(mix);
            let mask = speaker_mask(
                mix_format.wFormatTag,
                mix_format.cbSize,
                mix_format.nChannels,
                || std::ptr::read_unaligned(mix.cast::<WAVEFORMATEXTENSIBLE>()).dwChannelMask,
            );
            CoTaskMemFree(Some(mix.cast_const().cast()));
            let (rate, channels) = (mix_format.nSamplesPerSec, mix_format.nChannels);
            // The mix format itself, as float: nothing to convert (an odd
            // format makes `Initialize` fail).
            let format = float_format(rate, channels, mask);
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    0,
                    BUFFER_HNS,
                    0,
                    std::ptr::from_ref(&format).cast::<WAVEFORMATEX>(),
                    None,
                )
                .map_err(|error| render_error(&error))?;
            let buffer_frames = client
                .GetBufferSize()
                .map_err(|error| render_error(&error))?;
            let render: IAudioRenderClient =
                client.GetService().map_err(|error| render_error(&error))?;
            client.Start().map_err(|error| render_error(&error))?;
            let target = u64::from(rate) * u64::from(latency_ms.max(1)) / 1000;
            let target_frames = u32::try_from(target)
                .unwrap_or(u32::MAX)
                .clamp(1, buffer_frames.max(1));
            Ok(RenderStream {
                client,
                render,
                rate,
                channels: usize::from(channels),
                target_frames,
            })
        }
    }

    /// `(rate, channels)` of the stream (the device's mix format).
    pub fn format(&self) -> (u32, usize) {
        (self.rate, self.channels)
    }

    /// Frames the device takes now to keep the latency asked for queued.
    pub fn writable(&mut self) -> Result<usize, RenderError> {
        // SAFETY: a started client of this thread.
        let padding =
            unsafe { self.client.GetCurrentPadding() }.map_err(|error| render_error(&error))?;
        Ok(self.target_frames.saturating_sub(padding) as usize)
    }

    /// Writes interleaved frames (`frames × channels` samples, at most what
    /// [`RenderStream::writable`] gave).
    pub fn write(&mut self, interleaved: &[f32]) -> Result<(), RenderError> {
        if !interleaved.len().is_multiple_of(self.channels) {
            return Err(RenderError::Other("trame incomplète".to_owned()));
        }
        let Ok(count) = u32::try_from(interleaved.len() / self.channels) else {
            return Err(RenderError::Other("trop de trames".to_owned()));
        };
        if count == 0 {
            return Ok(());
        }
        // SAFETY: `GetBuffer` gives room for `count` frames of the stream's
        // format (`channels` f32 each, aligned for them), all filled from
        // `interleaved`, which holds exactly that many samples, then released
        // with that count.
        unsafe {
            let data = self
                .render
                .GetBuffer(count)
                .map_err(|error| render_error(&error))?;
            let room =
                std::slice::from_raw_parts_mut(data.cast::<f32>(), count as usize * self.channels);
            room.copy_from_slice(interleaved);
            self.render
                .ReleaseBuffer(count, 0)
                .map_err(|error| render_error(&error))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn the_float_format_is_extensible_32_bit() {
        let format = float_format(44_100, 2, 0x3);
        let base = format.Format;
        assert_eq!(
            (base.wFormatTag, base.nChannels, base.nSamplesPerSec),
            (FORMAT_EXTENSIBLE, 2, 44_100)
        );
        assert_eq!((base.nBlockAlign, base.wBitsPerSample), (8, 32));
        let bytes_per_second = base.nAvgBytesPerSec;
        assert_eq!(bytes_per_second, 44_100 * 8);
        assert_eq!(
            usize::from(base.cbSize),
            std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()
        );
        let subtype = format.SubFormat;
        assert_eq!(subtype, SUBTYPE_IEEE_FLOAT);
    }

    #[test]
    fn the_speaker_mask_is_the_formats_own_or_windows_default() {
        let own = || 0x60F;
        assert_eq!(
            speaker_mask(FORMAT_EXTENSIBLE, EXTENSIBLE_EXTRA, 6, own),
            0x60F
        );
        // Not extensible, or extended too little: the mask is not read.
        let unread = || panic!("read a mask the format does not carry");
        assert_eq!(speaker_mask(1, EXTENSIBLE_EXTRA, 6, unread), 0x3F);
        assert_eq!(
            speaker_mask(FORMAT_EXTENSIBLE, EXTENSIBLE_EXTRA - 1, 2, unread),
            0x3
        );
        let masks: Vec<u32> = (1..=8).map(default_mask).collect();
        assert_eq!(masks, [0x4, 0x3, 0, 0x33, 0, 0x3F, 0, 0x63F]);
    }

    #[test]
    fn every_failure_says_what_went_wrong() {
        let not_found = RenderError::NotFound.to_string();
        let other = RenderError::Other("pilote absent".to_owned()).to_string();
        assert!(!not_found.trim().is_empty());
        assert!(other.contains("pilote absent") && other != "pilote absent");
        assert_ne!(not_found, other);
    }

    #[test]
    fn the_outputs_are_listed_with_at_most_one_default() {
        let devices = render_devices().unwrap();
        assert!(devices.iter().filter(|device| device.default).count() <= 1);
        assert!(devices.iter().all(|device| !device.id.is_empty()));
        let _output = crate::one_output_at_a_time();
        let _com = MtaScope::enter();
        // A default output that opens is listed, as the default.
        if RenderStream::open(None, 30).is_ok() {
            assert_eq!(devices.iter().filter(|device| device.default).count(), 1);
        }
    }

    #[test]
    fn an_unknown_output_is_not_found() {
        let _output = crate::one_output_at_a_time();
        let _com = MtaScope::enter();
        let opened = RenderStream::open(Some("{0.0.0.00000000}.{not-a-device}"), 30);
        assert_eq!(opened.err(), Some(RenderError::NotFound));
    }

    #[test]
    fn the_default_output_takes_silence_up_to_the_latency() {
        let _output = crate::one_output_at_a_time();
        let _com = MtaScope::enter();
        // A machine without any output (the CI runner) has nothing to test.
        let mut stream = match RenderStream::open(None, 30) {
            Ok(stream) => stream,
            Err(RenderError::NotFound) => return,
            Err(error) => panic!("{error}"),
        };
        let (rate, channels) = stream.format();
        assert!((8_000..=384_000).contains(&rate) && channels >= 1);
        // Nothing queued yet: the whole latency asked for.
        let first = stream.writable().unwrap();
        assert_eq!(first, rate as usize * 30 / 1000);
        if channels > 1 {
            let part = vec![0.0; first * channels + 1];
            assert!(stream.write(&part).is_err(), "part of a frame");
        }
        stream.write(&vec![0.0; first * channels]).unwrap();
        // Queued now: the device takes less until it plays some.
        assert!(stream.writable().unwrap() < first);
    }
}
