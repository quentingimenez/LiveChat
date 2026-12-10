//! One APO instance: registration, format negotiation, stream lock and the
//! real-time block processing (Windows).
//!
//! Never fails because of the soundboard: without a section, without a
//! slot, or with the kill switch on, the microphone passes through. Only a
//! structurally invalid call (wrong connection count, null pointer, format
//! that was never negotiated) gets an error.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use lc_mic_ring::install::APO_CLSID_U128;
use lc_mic_ring::{endpoint_key, free_dead_claims, process_block, Reader, View};
use windows::Win32::Foundation::{E_OUTOFMEMORY, E_POINTER, S_FALSE, S_OK};
use windows::Win32::Media::Audio::Apo::{
    APOInitBaseStruct, APOInitSystemEffects2, APOInitSystemEffects3, IAudioMediaType,
    IAudioProcessingObject, APOERR_ALREADY_UNLOCKED, APOERR_APO_LOCKED,
    APOERR_FORMAT_NOT_SUPPORTED, APOERR_NUM_CONNECTIONS_INVALID, APO_CONNECTION_DESCRIPTOR,
    APO_CONNECTION_PROPERTY, APO_FLAG_DEFAULT, APO_REG_PROPERTIES, BUFFER_SILENT, BUFFER_VALID,
    UNCOMPRESSEDAUDIOFORMAT,
};
use windows::Win32::Media::Audio::IMMDeviceCollection;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CoTaskMemAlloc, CoTaskMemFree};
use windows::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;
use windows_core::{Interface, BOOL, GUID, HRESULT};

use crate::format::{negotiate, Format, Locked, Negotiation};
use crate::log::log;
use crate::section;

/// CLSID of the APO.
pub(crate) const CLSID: GUID = GUID::from_u128(APO_CLSID_U128);

/// Shown in the registration properties (the setup helper writes the same).
pub(crate) const FRIENDLY_NAME: &str = "LiveChat Mic APO";

/// How often a stream without a slot tries to claim one again.
const CLAIM_RETRY_MS: u64 = 500;

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

pub(crate) struct MicApo {
    id: u32,
    /// The [`endpoint_key`] of the microphone `Initialize` named (0 when
    /// it named none): its readers carry it.
    endpoint: AtomicU64,
    /// Set by `LockForProcess`, cleared by `UnlockForProcess`. The engine
    /// never processes while it locks or unlocks, so the real-time path
    /// always gets it with `try_lock` (no wait, no allocation).
    stream: Mutex<Option<Stream>>,
}

struct Stream {
    locked: Locked,
    /// The section, when this stream mixes and it could be created.
    view: Option<View<'static>>,
    reader: Option<Reader>,
    last_claim_ms: u64,
}

impl Stream {
    fn release(&self) {
        if let (Some(view), Some(reader)) = (self.view.as_ref(), self.reader.as_ref()) {
            reader.release(view);
        }
    }
}

/// The ring's clock: the system's unbiased interrupt time in milliseconds,
/// which leaves sleep and hibernation out (the overlay reads the same).
fn now_ms() -> u64 {
    let mut time = 0u64;
    // SAFETY: writes the time, in 100 ns units, to `time`; cannot fail
    // since Windows 7.
    let _read = unsafe { QueryUnbiasedInterruptTime(&mut time) };
    time / lc_mic_ring::CLOCK_UNITS_PER_MS
}

/// The ID of the microphone the engine initialises the APO for: the last
/// device of the collection it passes (`APOInitSystemEffects2/3`); `None`
/// without one.
///
/// # Safety
/// `devices` is null or an `IMMDeviceCollection` alive for the call.
unsafe fn endpoint_of(devices: *mut c_void) -> Option<String> {
    // SAFETY: a live collection or null (then `None`), borrowed.
    let devices = unsafe { IMMDeviceCollection::from_raw_borrowed(&devices) }?;
    // SAFETY: plain COM calls on a live collection and device.
    let last = unsafe { devices.GetCount() }.ok()?.checked_sub(1)?;
    let device = unsafe { devices.Item(last) }.ok()?;
    let id = unsafe { device.GetId() }.ok()?;
    // SAFETY: `GetId` gives a NUL-terminated string of the COM allocator,
    // freed once read.
    let text = unsafe { id.to_string() };
    unsafe { CoTaskMemFree(Some(id.0.cast_const().cast())) };
    text.ok()
}

/// The fields the negotiation looks at; `None` when the type cannot be read.
fn format_of(media: &IAudioMediaType) -> Option<Format> {
    // SAFETY: plain COM calls on a live media type.
    let compressed = unsafe { media.IsCompressedFormat() }.ok()?.as_bool();
    if compressed {
        return Some(Format {
            compressed,
            float: false,
            container_bytes: 0,
            valid_bits: 0,
            channels: 0,
            rate: 0.0,
        });
    }
    let mut raw = UNCOMPRESSEDAUDIOFORMAT::default();
    // SAFETY: `raw` is a writable UNCOMPRESSEDAUDIOFORMAT.
    unsafe { media.GetUncompressedAudioFormat(&mut raw) }.ok()?;
    Some(Format {
        compressed,
        float: raw.guidFormatType == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        container_bytes: raw.dwBytesPerSampleContainer,
        valid_bits: raw.dwValidBitsPerSample,
        channels: raw.dwSamplesPerFrame,
        rate: raw.fFramesPerSecond,
    })
}

impl MicApo {
    pub(crate) fn new() -> MicApo {
        MicApo {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            endpoint: AtomicU64::new(0),
            stream: Mutex::new(None),
        }
    }

    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    /// `GetRegistrationProperties`: a CoTaskMem block the caller frees.
    pub(crate) fn registration_properties(&self, out: *mut *mut APO_REG_PROPERTIES) -> HRESULT {
        if out.is_null() {
            return E_POINTER;
        }
        let mut props = APO_REG_PROPERTIES {
            clsid: CLSID,
            Flags: APO_FLAG_DEFAULT,
            u32MajorVersion: lc_mic_ring::install::APO_VERSION,
            u32MinorVersion: 0,
            u32MinInputConnections: 1,
            u32MaxInputConnections: 1,
            u32MinOutputConnections: 1,
            u32MaxOutputConnections: 1,
            u32MaxInstances: u32::MAX,
            u32NumAPOInterfaces: 1,
            iidAPOInterfaceList: [IAudioProcessingObject::IID],
            ..Default::default()
        };
        // Leave the last unit 0: the names stay NUL-terminated.
        let name_room = props.szFriendlyName.len().saturating_sub(1);
        for (dst, src) in props
            .szFriendlyName
            .iter_mut()
            .take(name_room)
            .zip(FRIENDLY_NAME.encode_utf16())
        {
            *dst = src;
        }
        let copyright_room = props.szCopyrightInfo.len().saturating_sub(1);
        for (dst, src) in props
            .szCopyrightInfo
            .iter_mut()
            .take(copyright_room)
            .zip("LiveChat".encode_utf16())
        {
            *dst = src;
        }
        // SAFETY: CoTaskMemAlloc returns null or a block of the asked size.
        let block = unsafe { CoTaskMemAlloc(std::mem::size_of::<APO_REG_PROPERTIES>()) }
            .cast::<APO_REG_PROPERTIES>();
        if block.is_null() {
            return E_OUTOFMEMORY;
        }
        // SAFETY: `block` is a fresh allocation of the right size and
        // alignment (CoTaskMemAlloc aligns for any type), `out` is non-null.
        unsafe {
            block.write(props);
            *out = block;
        }
        S_OK
    }

    /// `Initialize`: logs the processing mode, never fails.
    pub(crate) fn initialize(&self, size: u32, data: *const u8) -> HRESULT {
        let size = usize::try_from(size).unwrap_or(0);
        let mut info = format!("apo#{}: Initialize size={size}", self.id);
        if !data.is_null() && size >= std::mem::size_of::<APOInitBaseStruct>() {
            // SAFETY: the engine passes `size` readable bytes; each field is
            // read unaligned, at its offset, only when `size` covers it.
            unsafe {
                let clsid = data
                    .add(offset_of!(APOInitBaseStruct, clsid))
                    .cast::<GUID>()
                    .read_unaligned();
                info.push_str(&format!(" clsid_ok={}", clsid == CLSID));
                let fields = if size == std::mem::size_of::<APOInitSystemEffects3>() {
                    Some((
                        offset_of!(APOInitSystemEffects3, AudioProcessingMode),
                        offset_of!(APOInitSystemEffects3, InitializeForDiscoveryOnly),
                        offset_of!(APOInitSystemEffects3, pDeviceCollection),
                    ))
                } else if size == std::mem::size_of::<APOInitSystemEffects2>() {
                    Some((
                        offset_of!(APOInitSystemEffects2, AudioProcessingMode),
                        offset_of!(APOInitSystemEffects2, InitializeForDiscoveryOnly),
                        offset_of!(APOInitSystemEffects2, pDeviceCollection),
                    ))
                } else {
                    None
                };
                if let Some((mode, discovery, devices)) = fields {
                    let mode = data.add(mode).cast::<GUID>().read_unaligned();
                    let discovery = data.add(discovery).cast::<BOOL>().read_unaligned();
                    info.push_str(&format!(" mode={mode:?} discovery={}", discovery.as_bool()));
                    let devices = data.add(devices).cast::<*mut c_void>().read_unaligned();
                    let endpoint = endpoint_of(devices);
                    let key = endpoint.as_deref().map_or(0, endpoint_key);
                    self.endpoint.store(key, Ordering::Relaxed);
                    info.push_str(&format!(" endpoint={endpoint:?}"));
                }
            }
        }
        log(&info);
        S_OK
    }

    /// `IsInputFormatSupported` / `IsOutputFormatSupported`: the format to
    /// hand back (AddRef'd) with the result.
    pub(crate) fn negotiate(
        &self,
        side: &str,
        opposite: Option<&IAudioMediaType>,
        requested: Option<&IAudioMediaType>,
    ) -> (HRESULT, Option<IAudioMediaType>) {
        let wanted = requested.and_then(format_of);
        let other = opposite.and_then(format_of);
        let answer = if opposite.is_some() && other.is_none() {
            Negotiation::Reject
        } else {
            negotiate(wanted.as_ref(), other.as_ref())
        };
        log(&format!(
            "apo#{}: {side} requested={wanted:?} opposite={other:?} -> {answer:?}",
            self.id
        ));
        match answer {
            Negotiation::Accept => (S_OK, requested.cloned()),
            Negotiation::SuggestOpposite => (S_FALSE, opposite.cloned()),
            Negotiation::Reject => (APOERR_FORMAT_NOT_SUPPORTED, None),
        }
    }

    /// `GetInputChannelCount`: the locked channel count (0 before a lock).
    pub(crate) fn input_channels(&self) -> u32 {
        self.stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map_or(0, |stream| stream.locked.format.channels)
    }

    /// `LockForProcess`.
    ///
    /// # Safety
    /// The pointers come from the engine: `inputs`/`outputs` hold
    /// `n_inputs`/`n_outputs` descriptor pointers.
    pub(crate) unsafe fn lock(
        &self,
        n_inputs: u32,
        inputs: *const *const APO_CONNECTION_DESCRIPTOR,
        n_outputs: u32,
        outputs: *const *const APO_CONNECTION_DESCRIPTOR,
    ) -> HRESULT {
        if n_inputs != 1 || n_outputs != 1 {
            return APOERR_NUM_CONNECTIONS_INVALID;
        }
        if inputs.is_null() || outputs.is_null() {
            return E_POINTER;
        }
        // SAFETY: one descriptor pointer each, checked non-null below.
        let (input, output) = unsafe { (*inputs, *outputs) };
        if input.is_null() || output.is_null() {
            return E_POINTER;
        }
        // SAFETY: valid descriptors for the duration of the call.
        let (input, output) = unsafe { (&*input, &*output) };
        let formats = (
            input.pFormat.as_ref().and_then(format_of),
            output.pFormat.as_ref().and_then(format_of),
        );
        let (Some(format_in), Some(format_out)) = formats else {
            log(&format!(
                "apo#{}: LockForProcess without readable formats",
                self.id
            ));
            return APOERR_FORMAT_NOT_SUPPORTED;
        };
        let Some(locked) = Locked::new(
            &format_in,
            &format_out,
            input.u32MaxFrameCount,
            output.u32MaxFrameCount,
        ) else {
            log(&format!(
                "apo#{}: LockForProcess with formats never accepted: {format_in:?} / {format_out:?}",
                self.id
            ));
            return APOERR_FORMAT_NOT_SUPPORTED;
        };
        let mut guard = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_some() {
            return APOERR_APO_LOCKED;
        }
        let config = section::read_config();
        let now = now_ms();
        let view = match locked.mix {
            Some(_) if !config.disabled => section::get_or_create(&config),
            _ => None,
        };
        // Off the real-time path: the claims of APOs whose audiodg died
        // while claiming are freed first, so they never pile up.
        let freed = view
            .as_ref()
            .map_or(0, |view| free_dead_claims(view, section::claimer_dead));
        let reader = match (view.as_ref(), locked.mix) {
            (Some(view), Some((rate, channels))) => Reader::claim_for(
                view,
                now_ms,
                std::process::id(),
                self.endpoint.load(Ordering::Relaxed),
                rate,
                channels,
            ),
            _ => None,
        };
        log(&format!(
            "apo#{}: LockForProcess {:?} max_frames={} mix={:?} disabled={} section={} \
             freed={freed} slot={:?}",
            self.id,
            locked.format,
            locked.max_frames,
            locked.mix,
            config.disabled,
            view.is_some(),
            reader.as_ref().map(Reader::slot),
        ));
        *guard = Some(Stream {
            locked,
            view,
            reader,
            last_claim_ms: now,
        });
        S_OK
    }

    /// `UnlockForProcess`: gives the slot back.
    pub(crate) fn unlock(&self) -> HRESULT {
        let stream = self
            .stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        log(&format!(
            "apo#{}: UnlockForProcess (locked={})",
            self.id,
            stream.is_some()
        ));
        match stream {
            Some(stream) => {
                stream.release();
                S_OK
            }
            None => APOERR_ALREADY_UNLOCKED,
        }
    }

    /// `APOProcess`, on the real-time thread: no allocation, no wait, no
    /// panic, no log.
    ///
    /// # Safety
    /// The pointers come from the engine: `inputs`/`outputs` hold
    /// `n_inputs`/`n_outputs` connection pointers whose buffers hold the
    /// locked maximum frame count.
    pub(crate) unsafe fn process(
        &self,
        n_inputs: u32,
        inputs: *const *const APO_CONNECTION_PROPERTY,
        n_outputs: u32,
        outputs: *mut *mut APO_CONNECTION_PROPERTY,
    ) {
        if n_inputs != 1 || n_outputs != 1 || inputs.is_null() || outputs.is_null() {
            return;
        }
        // SAFETY: one connection pointer each, checked non-null below.
        let (input, output) = unsafe { (*inputs, *outputs) };
        if input.is_null() || output.is_null() {
            return;
        }
        // SAFETY: valid connections for the duration of the call.
        let (input, output) = unsafe { (&*input, &mut *output) };
        let Ok(mut guard) = self.stream.try_lock() else {
            return;
        };
        let Some(stream) = guard.as_mut() else {
            return;
        };
        let frames = stream.locked.frames(input.u32ValidFrameCount);
        let bytes = stream.locked.bytes(frames);
        let dst = output.pBuffer as *mut u8;
        if dst.is_null() {
            return;
        }
        let src = input.pBuffer as *const u8;
        let silent = input.u32BufferFlags == BUFFER_SILENT || src.is_null();
        // SAFETY: both buffers hold at least `max_frames` frames of the
        // locked format and `frames <= max_frames`; `copy` allows overlap.
        unsafe {
            if silent {
                std::ptr::write_bytes(dst, 0, bytes);
            } else if src != dst.cast_const() {
                std::ptr::copy(src, dst, bytes);
            }
        }
        if let (Some(view), Some((rate, channels))) = (stream.view, stream.locked.mix) {
            let now = now_ms();
            if stream.reader.is_none() && now.saturating_sub(stream.last_claim_ms) >= CLAIM_RETRY_MS
            {
                stream.last_claim_ms = now;
                stream.reader = Reader::claim_for(
                    &view,
                    now_ms,
                    std::process::id(),
                    self.endpoint.load(Ordering::Relaxed),
                    rate,
                    channels,
                );
            }
            if let Some(reader) = stream.reader.as_mut() {
                if dst.align_offset(std::mem::align_of::<f32>()) == 0 {
                    let samples = stream.locked.samples(frames);
                    // SAFETY: a mixing stream is 32-bit float, so the
                    // `bytes` copied above are exactly `samples` f32s,
                    // aligned (checked), and nothing else aliases them.
                    let buf = unsafe { std::slice::from_raw_parts_mut(dst.cast::<f32>(), samples) };
                    process_block(&view, reader, now_ms, buf);
                }
            }
        }
        output.u32ValidFrameCount = frames;
        output.u32BufferFlags = BUFFER_VALID;
    }
}

impl Drop for MicApo {
    fn drop(&mut self) {
        if let Some(stream) = self
            .stream
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            stream.release();
        }
        log(&format!("apo#{}: released", self.id));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_apo_reads_the_overlays_clock() {
        // Read in turn, the overlay's time falls between two of the APO's:
        // same unit, same source (a clock counting sleep, or another unit,
        // would be far off).
        let before = super::now_ms();
        let overlay = lc_win_audio::now_ms();
        let after = super::now_ms();
        assert!(
            before <= overlay && overlay <= after,
            "APO {before}..{after} ms, overlay {overlay} ms"
        );
    }
}
