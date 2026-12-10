//! The overlay's end of the microphone APO's shared section: the APO
//! (audiodg) creates it when an application opens the microphone, and the
//! overlay opens it by name to produce the soundboard into the ring.
//! [`LocalSection`] stands in for the APO's section in tests.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32 as Counter, Ordering};

use lc_mic_ring::atomic::AtomicU32;
use lc_mic_ring::{
    Header, LayoutError, View, RINGS_SAMPLES, RING_OFFSET, SECTION_BYTES, SECTION_NAME, TAP_OFFSET,
    TAP_SAMPLES,
};
use windows::core::HSTRING;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;

/// Milliseconds on the clock of the section's heartbeats, the APO's: the
/// system's unbiased interrupt time, which leaves sleep and hibernation out.
pub fn now_ms() -> u64 {
    let mut time = 0u64;
    // SAFETY: writes the time, in 100 ns units, to `time`; cannot fail
    // since Windows 7.
    let _read = unsafe { QueryUnbiasedInterruptTime(&mut time) };
    time / lc_mic_ring::CLOCK_UNITS_PER_MS
}

/// Why the section could not be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// No section: no application has opened the microphone since the
    /// audio engine started, or the APO is not installed.
    NotFound,
    /// The section is granted to another user.
    AccessDenied,
    /// The section has another layout (an APO of another version).
    Incompatible(LayoutError),
    /// Any other failure.
    Other(String),
}

/// A mapped view of the section, unmapped on drop.
pub struct MicLink {
    handle: HANDLE,
    base: *mut c_void,
}

// SAFETY: the view is plain shared memory made of atomics; the handle and
// the address may be used and released from any thread.
unsafe impl Send for MicLink {}
// SAFETY: as above; `view` hands out shared references to atomics only.
unsafe impl Sync for MicLink {}

impl MicLink {
    /// Opens and maps the APO's section, and checks its layout.
    pub fn open() -> Result<MicLink, LinkError> {
        MicLink::open_named(SECTION_NAME)
    }

    /// [`MicLink::open`] on another name: the tests open a `Local\` section
    /// they create, as a standard user cannot create a `Global\` one.
    pub fn open_named(name: &str) -> Result<MicLink, LinkError> {
        // SAFETY: plain call with a valid name.
        let handle = unsafe {
            OpenFileMappingW(
                (FILE_MAP_READ | FILE_MAP_WRITE).0,
                false,
                &HSTRING::from(name),
            )
        }
        .map_err(|error| {
            if error.code() == ERROR_FILE_NOT_FOUND.to_hresult() {
                LinkError::NotFound
            } else if error.code() == ERROR_ACCESS_DENIED.to_hresult() {
                LinkError::AccessDenied
            } else {
                LinkError::Other(error.message())
            }
        })?;
        // SAFETY: `handle` is a section handle; the size asked for makes the
        // call fail if the section is smaller than our layout.
        let view =
            unsafe { MapViewOfFile(handle, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, SECTION_BYTES) };
        if view.Value.is_null() {
            // SAFETY: closes the handle opened above, once.
            drop(unsafe { CloseHandle(handle) });
            return Err(LinkError::Other(
                "the section could not be mapped".to_owned(),
            ));
        }
        let link = MicLink {
            handle,
            base: view.Value,
        };
        link.view().check().map_err(LinkError::Incompatible)?;
        Ok(link)
    }

    /// The section, as `lc-mic-ring` reads and writes it.
    pub fn view(&self) -> View<'_> {
        // SAFETY: `base` is a live view of `SECTION_BYTES` bytes until drop,
        // and the view borrows `self`.
        unsafe { view_at(self.base) }
    }
}

impl Drop for MicLink {
    fn drop(&mut self) {
        // SAFETY: what `open` mapped and opened; no `View` outlives `self`.
        unsafe { release(self.handle, self.base) }
    }
}

/// The section at `base`, as `lc-mic-ring` reads and writes it.
///
/// # Safety
///
/// `base` is a live view of at least `SECTION_BYTES` bytes for `'a`. It is
/// page aligned, so the `#[repr(C)]` header and the rings at their offsets
/// are aligned; every byte belongs to an atomic, so the concurrent accesses
/// of the other side are sound, and any bit pattern is a valid value of
/// every field.
unsafe fn view_at<'a>(base: *mut c_void) -> View<'a> {
    let start = base.cast::<u8>().cast_const();
    // SAFETY: see the function's contract.
    unsafe {
        View::new(
            &*start.cast::<Header>(),
            std::slice::from_raw_parts(start.add(RING_OFFSET).cast::<AtomicU32>(), RINGS_SAMPLES),
            std::slice::from_raw_parts(start.add(TAP_OFFSET).cast::<AtomicU32>(), TAP_SAMPLES),
        )
    }
}

/// Unmaps `base` and closes `handle`.
///
/// # Safety
///
/// Called once, on a view and a handle of the caller's, with no `View` of
/// them left.
unsafe fn release(handle: HANDLE, base: *mut c_void) {
    // SAFETY: see the function's contract.
    unsafe {
        drop(UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: base }));
        drop(CloseHandle(handle));
    }
}

/// A zeroed section of this session (`Local\`), mapped as the APO maps
/// its own: the tests stand in for audiodg with it, as a standard user
/// cannot create a `Global\` section. [`MicLink::open_named`] opens it by
/// [`LocalSection::name`].
pub struct LocalSection {
    name: String,
    handle: HANDLE,
    base: *mut c_void,
    bytes: usize,
}

impl LocalSection {
    /// A section of `bytes` bytes, named uniquely within this process.
    pub fn create(bytes: usize) -> Result<LocalSection, String> {
        static NEXT: Counter = Counter::new(0);
        let name = format!(
            r"Local\LiveChat.MicRing.test.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let size = u32::try_from(bytes).map_err(|_| "section too large".to_owned())?;
        // SAFETY: a pagefile-backed section of `size` bytes, named.
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size,
                &HSTRING::from(name.as_str()),
            )
        }
        .map_err(|error| error.message())?;
        // SAFETY: maps the whole section just created.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, bytes) };
        if view.Value.is_null() {
            // SAFETY: closes the handle created above, once.
            drop(unsafe { CloseHandle(handle) });
            return Err("the section could not be mapped".to_owned());
        }
        Ok(LocalSection {
            name,
            handle,
            base: view.Value,
            bytes,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The APO's view; `None` for a section smaller than the layout.
    pub fn view(&self) -> Option<View<'_>> {
        // SAFETY: a live view of `bytes` bytes until drop, borrowed by the
        // view.
        (self.bytes >= SECTION_BYTES).then(|| unsafe { view_at(self.base) })
    }
}

impl Drop for LocalSection {
    fn drop(&mut self) {
        // SAFETY: what `create` mapped and created; no `View` outlives
        // `self`.
        unsafe { release(self.handle, self.base) }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::now_ms;

    #[test]
    fn the_clock_counts_milliseconds() {
        let (start, began) = (now_ms(), Instant::now());
        std::thread::sleep(Duration::from_millis(300));
        let ms = now_ms() - start;
        let elapsed = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
        // The interrupt time moves at each timer tick (about 16 ms).
        assert!(
            ms.abs_diff(elapsed) <= 25,
            "{ms} ms on the clock for {elapsed} ms"
        );
    }
}
