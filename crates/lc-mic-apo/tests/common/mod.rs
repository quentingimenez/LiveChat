//! Drives the APO the way audiodg does (Windows tests only): class
//! factory, aggregated or plain creation, initialisation, format queries,
//! lock, real-time calls; plus the producer side of a private test section.
#![allow(dead_code, unsafe_code)]

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

use lc_mic_apo::config::{TEST_SECTION_ENV, TEST_SECTION_PREFIX};
use lc_mic_ring::atomic::AtomicU32 as RingCell;
use lc_mic_ring::install::{APO_CLSID_U128, REGISTRY_KEY, VALUE_DISABLED, VALUE_USER_SID};
use lc_mic_ring::{
    header_layout, set_gain, set_voice_muted, Field, Header, View, RINGS_SAMPLES, RING_OFFSET,
    SECTION_BYTES, TAP_OFFSET, TAP_SAMPLES,
};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY,
    HANDLE, INVALID_HANDLE_VALUE, S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::Apo::{
    APOInitSystemEffects2, APOInitSystemEffects3, IAudioMediaType, IAudioMediaType_Impl,
    IAudioProcessingObject, IAudioProcessingObjectConfiguration, IAudioProcessingObjectRT,
    APO_BUFFER_FLAGS, APO_CONNECTION_BUFFER_TYPE, APO_CONNECTION_DESCRIPTOR,
    APO_CONNECTION_PROPERTY, UNCOMPRESSEDAUDIOFORMAT,
};
use windows::Win32::Media::Audio::WAVEFORMATEX;
use windows::Win32::Media::Audio::{
    IMMDevice, IMMDeviceCollection, IMMDeviceCollection_Impl, IMMDevice_Impl, DEVICE_STATE,
    DEVICE_STATE_ACTIVE,
};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::IClassFactory;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoTaskMemAlloc, CLSCTX, STGM};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ,
    FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteTreeW, RegDeleteValueW,
    RegOverridePredefKey, RegSetValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    KEY_ALL_ACCESS, REG_DWORD, REG_OPTION_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows_core::PWSTR;
use windows_core::{
    implement, IUnknown, IUnknown_Vtbl, Interface, Ref, BOOL, GUID, HRESULT, HSTRING, PCWSTR,
};

pub const CLSID: GUID = GUID::from_u128(APO_CLSID_U128);
const PCM: GUID = GUID::from_u128(0x0000_0001_0000_0010_8000_00aa_0038_9b71);

pub type GetClassObject =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;

// ---------------------------------------------------------------- devices

/// A device of the collection the engine initialises the APO with.
#[implement(IMMDevice)]
pub struct FakeDevice {
    id: String,
}

impl IMMDevice_Impl for FakeDevice_Impl {
    fn Activate(
        &self,
        _iid: *const GUID,
        _context: CLSCTX,
        _params: *const PROPVARIANT,
        _out: *mut *mut c_void,
    ) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn OpenPropertyStore(&self, _access: STGM) -> windows_core::Result<IPropertyStore> {
        Err(E_NOTIMPL.into())
    }

    /// The ID in memory of the COM allocator, which the caller frees.
    fn GetId(&self) -> windows_core::Result<PWSTR> {
        let wide: Vec<u16> = self.id.encode_utf16().chain([0]).collect();
        let raw = unsafe { CoTaskMemAlloc(wide.len() * 2) }.cast::<u16>();
        if raw.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        unsafe { std::ptr::copy_nonoverlapping(wide.as_ptr(), raw, wide.len()) };
        Ok(PWSTR(raw))
    }

    fn GetState(&self) -> windows_core::Result<DEVICE_STATE> {
        Ok(DEVICE_STATE_ACTIVE)
    }
}

#[implement(IMMDeviceCollection)]
pub struct FakeDevices {
    ids: Vec<String>,
}

impl IMMDeviceCollection_Impl for FakeDevices_Impl {
    fn GetCount(&self) -> windows_core::Result<u32> {
        Ok(self.ids.len() as u32)
    }

    fn Item(&self, index: u32) -> windows_core::Result<IMMDevice> {
        let id = self.ids.get(index as usize).ok_or(E_INVALIDARG)?;
        Ok(FakeDevice { id: id.clone() }.into())
    }
}

// ------------------------------------------------------------- media types

#[implement(IAudioMediaType)]
pub struct FakeType {
    wfx: WAVEFORMATEX,
    raw: UNCOMPRESSEDAUDIOFORMAT,
    compressed: bool,
}

impl IAudioMediaType_Impl for FakeType_Impl {
    fn IsCompressedFormat(&self) -> windows_core::Result<BOOL> {
        Ok(self.compressed.into())
    }
    fn IsEqual(&self, _other: Ref<'_, IAudioMediaType>) -> windows_core::Result<u32> {
        Ok(0)
    }
    fn GetAudioFormat(&self) -> *mut WAVEFORMATEX {
        &self.wfx as *const WAVEFORMATEX as *mut WAVEFORMATEX
    }
    fn GetUncompressedAudioFormat(
        &self,
        out: *mut UNCOMPRESSEDAUDIOFORMAT,
    ) -> windows_core::Result<()> {
        unsafe { *out = self.raw };
        Ok(())
    }
}

fn media(float: bool, bytes: u16, rate: u32, channels: u16, compressed: bool) -> IAudioMediaType {
    let tag = if float {
        WAVE_FORMAT_IEEE_FLOAT as u16
    } else {
        1
    };
    let block = bytes * channels;
    FakeType {
        wfx: WAVEFORMATEX {
            wFormatTag: tag,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: bytes * 8,
            cbSize: 0,
        },
        raw: UNCOMPRESSEDAUDIOFORMAT {
            guidFormatType: if float {
                KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            } else {
                PCM
            },
            dwSamplesPerFrame: u32::from(channels),
            dwBytesPerSampleContainer: u32::from(bytes),
            dwValidBitsPerSample: u32::from(bytes) * 8,
            fFramesPerSecond: rate as f32,
            dwChannelMask: 3,
        },
        compressed,
    }
    .into()
}

pub fn float(rate: u32, channels: u16) -> IAudioMediaType {
    media(true, 4, rate, channels, false)
}

pub fn pcm16(rate: u32, channels: u16) -> IAudioMediaType {
    media(false, 2, rate, channels, false)
}

pub fn compressed() -> IAudioMediaType {
    media(false, 2, 48_000, 2, true)
}

// ------------------------------------------------------------------ outer

/// A minimal aggregating object, like audiodg's: its QueryInterface hands
/// every interface but IUnknown to the inner non-delegating unknown, and
/// it counts its own references.
#[repr(C)]
pub struct Outer {
    vtbl: *const IUnknown_Vtbl,
    pub refs: AtomicU32,
    inner: std::cell::Cell<*mut c_void>,
}

unsafe extern "system" fn outer_qi(
    this: *mut c_void,
    iid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    let outer = unsafe { &*this.cast::<Outer>() };
    if unsafe { *iid } == IUnknown::IID {
        unsafe { *ppv = this };
        outer.refs.fetch_add(1, Ordering::SeqCst);
        return S_OK;
    }
    let inner = outer.inner.get();
    let vtbl = unsafe { &**(inner as *const *const IUnknown_Vtbl) };
    unsafe { (vtbl.QueryInterface)(inner, iid, ppv) }
}

unsafe extern "system" fn outer_addref(this: *mut c_void) -> u32 {
    unsafe { &*this.cast::<Outer>() }
        .refs
        .fetch_add(1, Ordering::SeqCst)
        + 1
}

unsafe extern "system" fn outer_release(this: *mut c_void) -> u32 {
    unsafe { &*this.cast::<Outer>() }
        .refs
        .fetch_sub(1, Ordering::SeqCst)
        - 1
}

static OUTER_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: outer_qi,
    AddRef: outer_addref,
    Release: outer_release,
};

impl Outer {
    pub fn new() -> Box<Outer> {
        Box::new(Outer {
            vtbl: &OUTER_VTBL,
            refs: AtomicU32::new(1),
            inner: std::cell::Cell::new(std::ptr::null_mut()),
        })
    }

    pub fn as_raw(&self) -> *mut c_void {
        (self as *const Outer).cast_mut().cast()
    }

    pub fn set_inner(&self, inner: *mut c_void) {
        self.inner.set(inner);
    }

    pub fn refs(&self) -> u32 {
        self.refs.load(Ordering::SeqCst)
    }
}

// ------------------------------------------------------------- the driver

pub fn factory(get: GetClassObject) -> IClassFactory {
    let mut raw = std::ptr::null_mut();
    unsafe { get(&CLSID, &IClassFactory::IID, &mut raw) }.unwrap();
    unsafe { IClassFactory::from_raw(raw) }
}

/// Raw `CreateInstance`, for the aggregated case and the refusals.
pub fn create_raw(
    factory: &IClassFactory,
    outer: *mut c_void,
    iid: &GUID,
) -> (HRESULT, *mut c_void) {
    let mut out = std::ptr::null_mut();
    let vtbl = factory.vtable();
    let hr = unsafe { (vtbl.CreateInstance)(factory.as_raw(), outer, iid, &mut out) };
    (hr, out)
}

pub struct Apo {
    pub apo: IAudioProcessingObject,
    pub rt: IAudioProcessingObjectRT,
    pub cfg: IAudioProcessingObjectConfiguration,
}

impl Apo {
    pub fn from_unknown(unknown: &IUnknown) -> Apo {
        Apo {
            apo: unknown.cast().unwrap(),
            rt: unknown.cast().unwrap(),
            cfg: unknown.cast().unwrap(),
        }
    }

    pub fn plain(factory: &IClassFactory) -> Apo {
        let unknown: IUnknown = unsafe { factory.CreateInstance(None) }.unwrap();
        Apo::from_unknown(&unknown)
    }

    /// Initialises the APO as the engine does for a microphone: the last
    /// device of the collection (`ids`, in order) is its endpoint; in the
    /// structure of Windows 11 (`three`) or of Windows 10.
    pub fn initialize_for(&self, ids: &[&str], three: bool) {
        let devices: IMMDeviceCollection = FakeDevices {
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        }
        .into();
        let hr = if three {
            let mut init = APOInitSystemEffects3::default();
            init.APOInit.cbSize = std::mem::size_of::<APOInitSystemEffects3>() as u32;
            init.APOInit.clsid = CLSID;
            init.pDeviceCollection = ManuallyDrop::new(Some(devices));
            let hr = unsafe { self.initialize_raw(&init) };
            unsafe { ManuallyDrop::drop(&mut init.pDeviceCollection) };
            hr
        } else {
            let mut init = APOInitSystemEffects2::default();
            init.APOInit.cbSize = std::mem::size_of::<APOInitSystemEffects2>() as u32;
            init.APOInit.clsid = CLSID;
            init.pDeviceCollection = ManuallyDrop::new(Some(devices));
            let hr = unsafe { self.initialize_raw(&init) };
            unsafe { ManuallyDrop::drop(&mut init.pDeviceCollection) };
            hr
        };
        assert_eq!(hr, S_OK);
    }

    /// `Initialize` with the bytes of `init`.
    ///
    /// # Safety
    /// `init` is one of the engine's initialisation structures.
    unsafe fn initialize_raw<T>(&self, init: &T) -> HRESULT {
        let initialize = self.apo.vtable().Initialize;
        unsafe {
            initialize(
                self.apo.as_raw(),
                std::mem::size_of::<T>() as u32,
                (init as *const T).cast::<u8>(),
            )
        }
    }

    pub fn initialize(&self) {
        let mut init = APOInitSystemEffects2::default();
        init.APOInit.cbSize = std::mem::size_of::<APOInitSystemEffects2>() as u32;
        init.APOInit.clsid = CLSID;
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&init as *const APOInitSystemEffects2).cast::<u8>(),
                init.APOInit.cbSize as usize,
            )
        };
        unsafe { self.apo.Initialize(bytes) }.unwrap();
    }

    /// Raw format query: (HRESULT, returned type).
    pub fn input_query(
        &self,
        opposite: Option<&IAudioMediaType>,
        requested: Option<&IAudioMediaType>,
    ) -> (HRESULT, Option<IAudioMediaType>) {
        let vtbl = self.apo.vtable();
        let mut out = std::ptr::null_mut();
        let hr = unsafe {
            (vtbl.IsInputFormatSupported)(
                self.apo.as_raw(),
                opposite.map_or(std::ptr::null_mut(), Interface::as_raw),
                requested.map_or(std::ptr::null_mut(), Interface::as_raw),
                &mut out,
            )
        };
        let format = (!out.is_null()).then(|| unsafe { IAudioMediaType::from_raw(out) });
        (hr, format)
    }

    /// `LockForProcess` with one connection each of `format`.
    pub fn lock(&self, format: &IAudioMediaType, max_frames: u32) -> HRESULT {
        let desc = || APO_CONNECTION_DESCRIPTOR {
            Type: APO_CONNECTION_BUFFER_TYPE(0),
            pBuffer: 0,
            u32MaxFrameCount: max_frames,
            pFormat: std::mem::ManuallyDrop::new(Some(format.clone())),
            u32Signature: 0x4150_4F43,
        };
        let (mut din, mut dout) = (desc(), desc());
        let pin: [*const APO_CONNECTION_DESCRIPTOR; 1] = [&din];
        let pout: [*const APO_CONNECTION_DESCRIPTOR; 1] = [&dout];
        let vtbl = self.cfg.vtable();
        let hr =
            unsafe { (vtbl.LockForProcess)(self.cfg.as_raw(), 1, pin.as_ptr(), 1, pout.as_ptr()) };
        unsafe {
            std::mem::ManuallyDrop::drop(&mut din.pFormat);
            std::mem::ManuallyDrop::drop(&mut dout.pFormat);
        }
        hr
    }

    pub fn unlock(&self) -> HRESULT {
        let vtbl = self.cfg.vtable();
        unsafe { (vtbl.UnlockForProcess)(self.cfg.as_raw()) }
    }

    /// One `APOProcess` call; returns the output connection.
    pub fn process_raw(
        &self,
        input: *const u8,
        output: *mut u8,
        frames: u32,
        flags: APO_BUFFER_FLAGS,
    ) -> APO_CONNECTION_PROPERTY {
        let cin = APO_CONNECTION_PROPERTY {
            pBuffer: input as usize,
            u32ValidFrameCount: frames,
            u32BufferFlags: flags,
            u32Signature: 0,
        };
        let mut cout = APO_CONNECTION_PROPERTY {
            pBuffer: output as usize,
            u32ValidFrameCount: 0,
            u32BufferFlags: APO_BUFFER_FLAGS(0),
            u32Signature: 0,
        };
        let pin: [*const APO_CONNECTION_PROPERTY; 1] = [&cin];
        let mut pout: [*mut APO_CONNECTION_PROPERTY; 1] = [&mut cout];
        unsafe { self.rt.APOProcess(1, pin.as_ptr(), 1, pout.as_mut_ptr()) };
        cout
    }

    /// `APOProcess` on f32 buffers.
    pub fn process(
        &self,
        input: &[f32],
        output: &mut [f32],
        channels: usize,
        flags: APO_BUFFER_FLAGS,
    ) -> APO_CONNECTION_PROPERTY {
        let frames = (input.len() / channels) as u32;
        self.process_raw(
            input.as_ptr().cast(),
            output.as_mut_ptr().cast(),
            frames,
            flags,
        )
    }
}

pub fn is_s_false(hr: HRESULT) -> bool {
    hr == S_FALSE
}

// ------------------------------------------------------ the test section

/// Names this process's private section and hands it to the APO through
/// the environment, once per process (the APO creates its section once).
pub fn use_test_section() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let name = format!("{TEST_SECTION_PREFIX}{}", std::process::id());
        std::env::set_var(TEST_SECTION_ENV, &name);
        name
    })
}

/// The producer's mapping of the section the APO created.
pub struct ProducerSection {
    handle: HANDLE,
    base: *mut c_void,
}

impl ProducerSection {
    pub fn open(name: &str) -> Option<ProducerSection> {
        // Read and write, as the section grants the user (like the overlay).
        let access = FILE_MAP_READ | FILE_MAP_WRITE;
        let handle = unsafe { OpenFileMappingW(access.0, false, &HSTRING::from(name)) }.ok()?;
        let view = unsafe { MapViewOfFile(handle, access, 0, 0, SECTION_BYTES) };
        if view.Value.is_null() {
            unsafe { CloseHandle(handle) }.ok();
            return None;
        }
        Some(ProducerSection {
            handle,
            base: view.Value,
        })
    }

    /// Creates the section before any APO of this process maps it, as an
    /// earlier audiodg (or another build) would have left it: zeroed until
    /// the test writes it.
    pub fn create(name: &str) -> ProducerSection {
        let size = u32::try_from(SECTION_BYTES).unwrap();
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size,
                &HSTRING::from(name),
            )
        }
        .unwrap();
        assert_ne!(
            unsafe { GetLastError() },
            ERROR_ALREADY_EXISTS,
            "{name} existed"
        );
        let access = FILE_MAP_READ | FILE_MAP_WRITE;
        let view = unsafe { MapViewOfFile(handle, access, 0, 0, SECTION_BYTES) };
        assert!(!view.Value.is_null(), "{name} could not be mapped");
        ProducerSection {
            handle,
            base: view.Value,
        }
    }

    pub fn view(&self) -> View<'_> {
        let start = self.base.cast::<u8>().cast_const();
        unsafe {
            View::new(
                &*start.cast::<Header>(),
                std::slice::from_raw_parts(
                    start.add(RING_OFFSET).cast::<RingCell>(),
                    RINGS_SAMPLES,
                ),
                std::slice::from_raw_parts(start.add(TAP_OFFSET).cast::<RingCell>(), TAP_SAMPLES),
            )
        }
    }
}

impl Drop for ProducerSection {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.base }).ok();
            CloseHandle(self.handle).ok();
        }
    }
}

/// Milliseconds on the overlay's clock, the one the producer beats with:
/// the APO must judge those beats with the same.
pub fn now_ms() -> u64 {
    lc_win_audio::now_ms()
}

/// The atomic named `name` of the header (`slot: None`) or of reader slot
/// `slot`, as another process finds it in the section.
pub fn ring_field<'a>(view: &View<'a>, name: &str, slot: Option<usize>) -> Field<'a> {
    header_layout()
        .iter()
        .enumerate()
        .filter(|(_, (field, _))| *field == name)
        .nth(slot.unwrap_or(0))
        .map(|(index, _)| view.fields()[index])
        .unwrap_or_else(|| panic!("no field {name}"))
}

/// A process other than this one, whose readers hold slots.
pub const OTHER_PID: u32 = 0xa11e;

/// What an earlier audiodg (or another build) leaves in a section: the
/// voice muted, gain 2, a producer beat, a tap position, and the first
/// `slots` slots held by live readers of `OTHER_PID`.
pub fn leave_state(view: &View<'_>, slots: usize) {
    set_voice_muted(view, true);
    set_gain(view, 2.0);
    // Ahead of the clock, within `BEAT_AHEAD_MS`: fresh for six seconds.
    let beat = now_ms() + 5_000;
    ring_field(view, "producer_heartbeat_ms", None).store(beat);
    ring_field(view, "tap_write_pos", None).store(1_234);
    for slot in 0..slots {
        let lease = u64::from(OTHER_PID) << 32 | (slot as u64 + 1);
        ring_field(view, "lease", Some(slot)).store(lease);
        ring_field(view, "rate", Some(slot)).store(48_000);
        ring_field(view, "channels", Some(slot)).store(2);
        ring_field(view, "heartbeat_ms", Some(slot)).store(beat);
    }
}

/// What [`feed`] did.
pub struct Fed {
    /// Samples written, every reader's together.
    pub written: u64,
    /// The rates of the live readers it fed.
    pub rates: Vec<u32>,
}

/// The overlay's producer: beats, then tops every live reader's ring up to
/// `target` samples with `next()`.
pub fn feed(view: &View<'_>, target: u64, playing: bool, mut next: impl FnMut() -> f32) -> Fed {
    let mut fed = Fed {
        written: 0,
        rates: Vec::new(),
    };
    for slot in lc_mic_ring::beat(view, now_ms()).into_iter().flatten() {
        fed.written += lc_mic_ring::produce(view, slot, target, playing, &mut next);
        fed.rates.push(slot.rate);
    }
    fed
}

// ------------------------------------------------------- the test registry

/// Parent of the scratch keys, under HKCU (not the setup helper's: a
/// volatile parent would refuse its tests' persistent keys).
const SCRATCH: &str = r"Software\LiveChat.apo-test";

/// HKLM redirected to a volatile scratch key of this user while the guard
/// lives, holding what the setup helper writes: the user SID the section
/// is granted to, and the kill switch when a test sets it. The APO reads
/// them at each stream start; nothing of the PC is read or changed. The
/// redirection is process-wide: one guard at a time, under the tests'
/// serial lock.
pub struct TestRegistry {
    root: HKEY,
    path: String,
}

impl TestRegistry {
    pub fn new() -> TestRegistry {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = format!(
            r"{SCRATCH}\{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let root = create_key(HKEY_CURRENT_USER, &path);
        // SAFETY: redirects this process's HKLM to the open scratch key.
        let redirected = unsafe { RegOverridePredefKey(HKEY_LOCAL_MACHINE, Some(root)) };
        assert!(redirected.is_ok(), "redirect HKLM: {redirected:?}");
        let registry = TestRegistry { root, path };
        let sid = lc_win_audio::current_user_sid().unwrap();
        let text: Vec<u8> = sid
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        registry.set(VALUE_USER_SID, Some((REG_SZ, &text)));
        registry
    }

    /// The kill switch (`None`: no value).
    pub fn set_disabled(&self, value: Option<u32>) {
        let bytes = value.map(u32::to_le_bytes);
        self.set(
            VALUE_DISABLED,
            bytes.as_ref().map(|data| (REG_DWORD, data.as_slice())),
        );
    }

    fn set(&self, name: &str, value: Option<(REG_VALUE_TYPE, &[u8])>) {
        let key = create_key(HKEY_LOCAL_MACHINE, REGISTRY_KEY);
        // SAFETY: an open key and data that live for the call.
        let status = unsafe {
            match value {
                Some((kind, data)) => {
                    RegSetValueExW(key, &HSTRING::from(name), None, kind, Some(data))
                }
                None => RegDeleteValueW(key, &HSTRING::from(name)),
            }
        };
        // SAFETY: closes the key opened above, once.
        let _closed = unsafe { RegCloseKey(key) };
        assert!(status.is_ok() || value.is_none(), "set {name}: {status:?}");
    }
}

impl Drop for TestRegistry {
    fn drop(&mut self) {
        // SAFETY: undoes `new` on the handle and the keys it created.
        unsafe {
            let _restored = RegOverridePredefKey(HKEY_LOCAL_MACHINE, None);
            let _closed = RegCloseKey(self.root);
            let path = HSTRING::from(self.path.as_str());
            let _tree = RegDeleteTreeW(HKEY_CURRENT_USER, &path);
            let _key = RegDeleteKeyW(HKEY_CURRENT_USER, &path);
            let _parent = RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(SCRATCH));
        }
    }
}

/// Creates (or opens) a volatile key: it goes away at logoff at the latest.
fn create_key(parent: HKEY, path: &str) -> HKEY {
    let mut key = HKEY::default();
    // SAFETY: `key` receives the handle; the string lives for the call.
    let created = unsafe {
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
    assert!(created.is_ok(), "create {path}: {created:?}");
    key
}
