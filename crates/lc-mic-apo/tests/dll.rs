//! The real DLL, loaded with LoadLibrary and driven like audiodg drives it:
//! exports, aggregated creation (a refusal breaks the application's
//! microphone), format negotiation, the lock contract, and what the
//! applications hear — the microphone bit-exact without a live producer,
//! the soundboard mixed into every channel while it plays, integer streams
//! untouched, and nothing written past the locked buffers.
#![cfg(windows)]
#![allow(unsafe_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use common::{
    compressed, create_raw, factory, float, pcm16, Apo, GetClassObject, Outer, ProducerSection,
    TestRegistry, CLSID,
};
use lc_mic_ring::install::APO_VERSION;
use lc_mic_ring::{
    beat, endpoint_key, header_layout, produce, read_tap, set_tap_endpoint, snapshot, Reader,
    MAX_READERS, PRODUCER_TIMEOUT_MS,
};
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, HMODULE, S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::Apo::{
    IAudioProcessingObject, IAudioProcessingObjectConfiguration, IAudioProcessingObjectRT,
    IAudioSystemEffects, IAudioSystemEffects2, APOERR_ALREADY_UNLOCKED, APOERR_APO_LOCKED,
    APOERR_FORMAT_NOT_SUPPORTED, APOERR_NUM_CONNECTIONS_INVALID, APO_BUFFER_FLAGS,
    APO_CONNECTION_BUFFER_TYPE, APO_CONNECTION_DESCRIPTOR, APO_FLAG_DEFAULT, BUFFER_SILENT,
    BUFFER_VALID,
};
use windows::Win32::System::Com::{CoTaskMemFree, IClassFactory};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, HSTRING};

struct Dll {
    get_class_object: GetClassObject,
    can_unload: unsafe extern "system" fn() -> HRESULT,
}

/// The cdylib cargo built for this test. Older cargo puts it next to the
/// test (`deps/`, or uplifted one level up); newer cargo builds each unit in
/// its own hashed folder (`build/lc-mic-apo/<hash>/out/`), the test in one,
/// the library in a sibling. Several builds may have left one: the newest is
/// the one built for this run.
fn dll_path() -> PathBuf {
    const NAME: &str = "lc_mic_apo.dll";
    let exe = std::env::current_exe().unwrap();
    let here = exe.parent().unwrap();
    let mut candidates = vec![here.join(NAME)];
    if let Some(up) = here.parent() {
        candidates.push(up.join(NAME));
    }
    if let Some(package) = here.parent().and_then(Path::parent) {
        if let Ok(entries) = std::fs::read_dir(package) {
            candidates.extend(
                entries
                    .flatten()
                    .map(|entry| entry.path().join("out").join(NAME)),
            );
        }
    }
    candidates
        .into_iter()
        .filter_map(|path| {
            let modified = std::fs::metadata(&path)
                .ok()
                .filter(std::fs::Metadata::is_file)?
                .modified()
                .ok()?;
            Some((modified, path))
        })
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, path)| path)
        .unwrap_or_else(|| panic!("{NAME} not found near {}", exe.display()))
}

fn dll() -> &'static Dll {
    static DLL: OnceLock<Dll> = OnceLock::new();
    DLL.get_or_init(|| {
        common::use_test_section();
        let path = dll_path();
        // Never unloaded: the APO's section view lives as long as the process.
        let module: HMODULE = unsafe { LoadLibraryW(&HSTRING::from(path.as_os_str())) }.unwrap();
        let get = unsafe { GetProcAddress(module, windows_core::s!("DllGetClassObject")) }
            .expect("DllGetClassObject is exported");
        let can = unsafe { GetProcAddress(module, windows_core::s!("DllCanUnloadNow")) }
            .expect("DllCanUnloadNow is exported");
        Dll {
            get_class_object: unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, GetClassObject>(get)
            },
            can_unload: unsafe {
                std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn() -> HRESULT,
                >(can)
            },
        }
    })
}

/// One test at a time, with its own redirected HKLM (dropped first).
struct Serial {
    registry: TestRegistry,
    _lock: MutexGuard<'static, ()>,
}

/// `cargo test` runs these tests on threads of one process, which share
/// the DLL's section, its four reader slots and the HKLM redirection: one
/// test at a time.
fn serial() -> Serial {
    static SERIAL: Mutex<()> = Mutex::new(());
    let lock = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    Serial {
        registry: TestRegistry::new(),
        _lock: lock,
    }
}

/// Runs its closure when dropped, a failed assert included: the tests share
/// the section in one process under `cargo test`, so what a test takes from
/// it (reader slots, the tap's microphone) is given back however it ends,
/// and never fails the next tests.
struct GiveBack<F: FnMut()>(F);

impl<F: FnMut()> Drop for GiveBack<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

fn apo_factory() -> IClassFactory {
    factory(dll().get_class_object)
}

/// A locked float stream and the producer's view of the section.
fn locked_float(channels: u16, frames: u32) -> (Apo, ProducerSection) {
    let apo = Apo::plain(&apo_factory());
    apo.initialize();
    assert_eq!(apo.lock(&float(48_000, channels), frames), S_OK);
    let section =
        ProducerSection::open(common::use_test_section()).expect("the APO created its section");
    (apo, section)
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}

#[test]
fn the_factory_serves_only_the_apo_clsid() {
    let _serial = serial();
    let dll = dll();
    let mut out = std::ptr::dangling_mut::<std::ffi::c_void>();
    let wrong = GUID::from_u128(1);
    assert_eq!(
        unsafe { (dll.get_class_object)(&wrong, &IClassFactory::IID, &mut out) },
        CLASS_E_CLASSNOTAVAILABLE
    );
    assert!(out.is_null());
    let mut out = std::ptr::null_mut();
    assert_eq!(
        unsafe { (dll.get_class_object)(&CLSID, &IUnknown::IID, &mut out) },
        S_OK
    );
    assert!(!out.is_null());
    assert_eq!(unsafe { (dll.can_unload)() }, S_FALSE);
}

#[test]
fn aggregated_creation_returns_the_inner_unknown_and_delegates_to_the_outer() {
    let _serial = serial();
    let factory = apo_factory();
    let outer = Outer::new();
    let (hr, inner) = create_raw(&factory, outer.as_raw(), &IUnknown::IID);
    assert_eq!(
        hr, S_OK,
        "audiodg aggregates the APO: a refusal breaks the microphone"
    );
    assert!(!inner.is_null());
    outer.set_inner(inner);

    let before = outer.refs();
    let outer_raw = outer.as_raw();
    let outer_unknown = unsafe { IUnknown::from_raw_borrowed(&outer_raw) }.unwrap();
    let apo: IAudioProcessingObject = outer_unknown.cast().unwrap();
    assert_eq!(
        outer.refs(),
        before + 1,
        "interfaces count references on the outer object"
    );
    let rt: IAudioProcessingObjectRT = apo.cast().unwrap();
    assert_eq!(outer.refs(), before + 2);
    drop((apo, rt));
    assert_eq!(outer.refs(), before);

    // Asking an aggregated creation for anything but IUnknown is refused.
    let (hr, out) = create_raw(&factory, outer.as_raw(), &IAudioProcessingObject::IID);
    assert_eq!(hr, CLASS_E_NOAGGREGATION);
    assert!(out.is_null());

    // The outer object releases the inner one last.
    let vtbl = unsafe { &**(inner as *const *const IUnknown_Vtbl) };
    assert_eq!(unsafe { (vtbl.Release)(inner) }, 0);
}

#[test]
fn plain_creation_exposes_every_apo_interface_and_its_registration() {
    let _serial = serial();
    let unknown: IUnknown = unsafe { apo_factory().CreateInstance(None) }.unwrap();
    let apo: IAudioProcessingObject = unknown.cast().unwrap();
    assert!(unknown.cast::<IAudioProcessingObjectRT>().is_ok());
    assert!(unknown
        .cast::<IAudioProcessingObjectConfiguration>()
        .is_ok());
    assert!(unknown.cast::<IAudioSystemEffects>().is_ok());
    let fx: IAudioSystemEffects2 = unknown.cast().unwrap();
    assert!(unknown.cast::<IClassFactory>().is_err());

    let mut ids = std::ptr::dangling_mut::<GUID>();
    let mut count = 7u32;
    unsafe { fx.GetEffectsList(&mut ids, &mut count, Default::default()) }.unwrap();
    assert!(ids.is_null());
    assert_eq!(count, 0);

    let props = unsafe { apo.GetRegistrationProperties() }.unwrap();
    let p = unsafe { &*props };
    assert_eq!(p.clsid, CLSID);
    assert_eq!(p.Flags, APO_FLAG_DEFAULT);
    assert_eq!(p.u32MajorVersion, APO_VERSION);
    assert_eq!(
        (
            p.u32MinInputConnections,
            p.u32MaxInputConnections,
            p.u32MinOutputConnections,
            p.u32MaxOutputConnections
        ),
        (1, 1, 1, 1)
    );
    assert_eq!((p.u32MinorVersion, p.u32MaxInstances), (0, u32::MAX));
    assert_eq!(p.u32NumAPOInterfaces, 1);
    assert_eq!(p.iidAPOInterfaceList[0], IAudioProcessingObject::IID);
    let name = String::from_utf16_lossy(&p.szFriendlyName);
    assert_eq!(name.trim_end_matches('\0'), "LiveChat Mic APO");
    unsafe { CoTaskMemFree(Some(props as *const _)) };
    assert_eq!(unsafe { apo.GetLatency() }.unwrap(), 0);
}

#[test]
fn formats_are_kept_and_never_converted() {
    let _serial = serial();
    let apo = Apo::plain(&apo_factory());
    apo.initialize();
    let f48 = float(48_000, 2);
    let (hr, back) = apo.input_query(Some(&f48), Some(&f48));
    assert_eq!(hr, S_OK);
    assert_eq!(
        back.unwrap().as_raw(),
        f48.as_raw(),
        "the requested type itself"
    );

    let p16 = pcm16(48_000, 2);
    let (hr, back) = apo.input_query(None, Some(&p16));
    assert_eq!(hr, S_OK, "integer streams pass through instead of failing");
    assert_eq!(back.unwrap().as_raw(), p16.as_raw());

    let f44 = float(44_100, 2);
    let (hr, back) = apo.input_query(Some(&f48), Some(&f44));
    assert_eq!(hr, S_FALSE, "the other side's format is suggested");
    assert_eq!(back.unwrap().as_raw(), f48.as_raw());

    let (hr, back) = apo.input_query(None, Some(&compressed()));
    assert_eq!(hr, APOERR_FORMAT_NOT_SUPPORTED);
    assert!(back.is_none());
    let (hr, back) = apo.input_query(None, None);
    assert_eq!(hr, APOERR_FORMAT_NOT_SUPPORTED);
    assert!(back.is_none());
}

#[test]
fn without_a_live_producer_the_microphone_is_bit_exact() {
    let _serial = serial();
    let (apo, section) = locked_float(2, 480);
    let view = section.view();
    // Whatever an earlier test left, the producer must be long dead here.
    std::thread::sleep(Duration::from_millis(PRODUCER_TIMEOUT_MS + 50));
    let input: Vec<f32> = (0..960)
        .map(|i| match i % 5 {
            0 => -0.0,
            1 => f32::MIN_POSITIVE / 2.0,
            2 => 0.123_456_7,
            3 => -0.999,
            _ => 1.0e-3 * i as f32,
        })
        .collect();
    let mut output = vec![9.0f32; 960];
    for _ in 0..20 {
        let out = apo.process(&input, &mut output, 2, BUFFER_VALID);
        assert_eq!(out.u32ValidFrameCount, 480);
        assert_eq!(out.u32BufferFlags, BUFFER_VALID);
        assert_eq!(bits(&output), bits(&input));
    }
    let stats = snapshot(&view, common::now_ms());
    assert!(
        stats.readers.iter().any(|r| r.live && r.channels == 2),
        "{stats:?}"
    );
    assert_eq!(apo.unlock(), S_OK);
}

#[test]
fn a_playing_producer_is_mixed_into_every_channel_until_it_dies() {
    let _serial = serial();
    let (apo, section) = locked_float(2, 480);
    let view = section.view();
    let input: Vec<f32> = (0..960)
        .map(|i| if i % 2 == 0 { 0.1 } else { -0.1 })
        .collect();
    let mut output = vec![0f32; 960];
    let fed = common::feed(&view, 4_800, true, || 0.25);
    assert!(fed.rates.contains(&48_000), "{:?}", fed.rates);
    assert!(fed.written >= 480);
    apo.process(&input, &mut output, 2, BUFFER_VALID);
    for (frame_in, frame_out) in input.chunks(2).zip(output.chunks(2)) {
        for (i, o) in frame_in.iter().zip(frame_out) {
            assert!((o - (i + 0.25)).abs() < 1e-6, "in {i} out {o}");
        }
    }
    // The producer stops beating: past the timeout the voice is untouched.
    std::thread::sleep(Duration::from_millis(PRODUCER_TIMEOUT_MS + 50));
    apo.process(&input, &mut output, 2, BUFFER_VALID);
    assert_eq!(bits(&output), bits(&input));
    assert_eq!(apo.unlock(), S_OK);
}

#[test]
fn two_streams_at_different_rates_each_hear_their_own_ring() {
    // A 48 kHz stereo stream and a 16 kHz mono one, as two microphones (or
    // two processing modes) give them: each mixes what was made for it.
    let _serial = serial();
    let (fast, section) = locked_float(2, 480);
    let slow = Apo::plain(&apo_factory());
    slow.initialize();
    assert_eq!(slow.lock(&float(16_000, 1), 160), S_OK);
    let view = section.view();
    let live: Vec<_> = beat(&view, common::now_ms())
        .into_iter()
        .flatten()
        .collect();
    let made = |rate: u32| if rate == 16_000 { 0.5 } else { 0.25 };
    for rate in [16_000, 48_000] {
        assert!(
            live.iter().any(|slot| slot.rate == rate),
            "{rate} Hz not live"
        );
    }
    for slot in live {
        assert!(produce(&view, slot, 4_800, true, || made(slot.rate)) >= 160);
    }
    let mut fast_out = [0f32; 960];
    fast.process(&[0f32; 960], &mut fast_out, 2, BUFFER_VALID);
    let mut slow_out = [0f32; 160];
    slow.process(&[0f32; 160], &mut slow_out, 1, BUFFER_VALID);
    assert!(
        fast_out.iter().all(|&s| (s - 0.25).abs() < 1e-6),
        "48 kHz: {:?}",
        &fast_out[..4]
    );
    assert!(
        slow_out.iter().all(|&s| (s - 0.5).abs() < 1e-6),
        "16 kHz: {:?}",
        &slow_out[..4]
    );
    assert_eq!(slow.unlock(), S_OK);
    assert_eq!(fast.unlock(), S_OK);
}

#[test]
fn silent_input_buffers_still_carry_the_soundboard() {
    let _serial = serial();
    let (apo, section) = locked_float(1, 480);
    let view = section.view();
    common::feed(&view, 4_800, true, || 0.5);
    let garbage = vec![0.75f32; 480];
    let mut output = vec![3.0f32; 480];
    let out = apo.process(&garbage, &mut output, 1, BUFFER_SILENT);
    assert_eq!(out.u32BufferFlags, BUFFER_VALID);
    assert!(
        output.iter().all(|&s| (s - 0.5).abs() < 1e-6),
        "{:?}",
        &output[..4]
    );
    assert_eq!(apo.unlock(), S_OK);
}

#[test]
fn integer_streams_pass_through_untouched_even_while_playing() {
    let _serial = serial();
    let (float_apo, section) = locked_float(2, 480);
    let view = section.view();
    let apo = Apo::plain(&apo_factory());
    assert_eq!(apo.lock(&pcm16(48_000, 2), 480), S_OK);
    common::feed(&view, 4_800, true, || 0.5);
    let input: Vec<u8> = (0..480 * 4).map(|i| (i * 7 % 251) as u8).collect();
    let mut output = vec![0u8; 480 * 4];
    let out = apo.process_raw(input.as_ptr(), output.as_mut_ptr(), 480, BUFFER_VALID);
    assert_eq!(out.u32ValidFrameCount, 480);
    assert_eq!(output, input);
    assert_eq!(apo.unlock(), S_OK);
    assert_eq!(float_apo.unlock(), S_OK);
}

#[test]
fn nothing_is_written_past_the_locked_buffers() {
    let _serial = serial();
    let (apo, section) = locked_float(2, 480);
    common::feed(&section.view(), 4_800, true, || 0.5);
    let input = vec![0.1f32; 2 * 600];
    let mut output = vec![7.0f32; 2 * 600];
    let out = apo.process_raw(
        input.as_ptr().cast(),
        output.as_mut_ptr().cast(),
        600,
        BUFFER_VALID,
    );
    assert_eq!(out.u32ValidFrameCount, 480, "capped at the locked maximum");
    assert!(output[..960].iter().all(|&s| s != 7.0));
    assert!(
        output[960..].iter().all(|&s| s == 7.0),
        "frames past the maximum are untouched"
    );
    assert_eq!(apo.unlock(), S_OK);
}

#[test]
fn in_place_buffers_are_processed() {
    let _serial = serial();
    let (apo, section) = locked_float(2, 480);
    common::feed(&section.view(), 4_800, true, || 0.25);
    let mut buf = vec![0.5f32; 960];
    let ptr = buf.as_mut_ptr();
    apo.process_raw(ptr.cast_const().cast(), ptr.cast(), 480, BUFFER_VALID);
    assert!(buf.iter().all(|&s| (s - 0.75).abs() < 1e-6));
    assert_eq!(apo.unlock(), S_OK);
}

#[test]
fn lock_and_unlock_follow_the_apo_contract() {
    let _serial = serial();
    let fresh = Apo::plain(&apo_factory());
    assert_eq!(unsafe { fresh.apo.GetInputChannelCount() }.unwrap(), 0);
    let (apo, section) = locked_float(2, 480);
    assert_eq!(unsafe { apo.apo.GetInputChannelCount() }.unwrap(), 2);
    let view = section.view();
    assert_eq!(apo.lock(&float(48_000, 2), 480), APOERR_APO_LOCKED);
    let held = snapshot(&view, common::now_ms())
        .readers
        .iter()
        .filter(|r| r.live)
        .count();
    assert_eq!(apo.unlock(), S_OK);
    let after = snapshot(&view, common::now_ms())
        .readers
        .iter()
        .filter(|r| r.live)
        .count();
    assert_eq!(after + 1, held, "unlocking gives the slot back");
    assert_eq!(apo.unlock(), APOERR_ALREADY_UNLOCKED);

    // An unlocked APO leaves the buffers alone.
    let input = vec![0.1f32; 960];
    let mut output = vec![7.0f32; 960];
    let out = apo.process(&input, &mut output, 2, BUFFER_VALID);
    assert_eq!(out.u32ValidFrameCount, 0);
    assert!(output.iter().all(|&s| s == 7.0));
}

#[test]
fn wrong_connection_counts_are_refused() {
    let _serial = serial();
    let apo = Apo::plain(&apo_factory());
    let format = float(48_000, 2);
    let desc = APO_CONNECTION_DESCRIPTOR {
        Type: APO_CONNECTION_BUFFER_TYPE(0),
        pBuffer: 0,
        u32MaxFrameCount: 480,
        pFormat: std::mem::ManuallyDrop::new(Some(format.clone())),
        u32Signature: 0,
    };
    let two: [*const APO_CONNECTION_DESCRIPTOR; 2] = [&desc, &desc];
    let one: [*const APO_CONNECTION_DESCRIPTOR; 1] = [&desc];
    let vtbl = apo.cfg.vtable();
    let hr = unsafe { (vtbl.LockForProcess)(apo.cfg.as_raw(), 2, two.as_ptr(), 1, one.as_ptr()) };
    assert_eq!(hr, APOERR_NUM_CONNECTIONS_INVALID);
    let mut desc = desc;
    unsafe { std::mem::ManuallyDrop::drop(&mut desc.pFormat) };

    assert_eq!(apo.lock(&format, 480), S_OK);
    let input = vec![0.1f32; 960];
    let mut output = vec![7.0f32; 960];
    let cin = windows::Win32::Media::Audio::Apo::APO_CONNECTION_PROPERTY {
        pBuffer: input.as_ptr() as usize,
        u32ValidFrameCount: 480,
        u32BufferFlags: BUFFER_VALID,
        u32Signature: 0,
    };
    let mut cout = windows::Win32::Media::Audio::Apo::APO_CONNECTION_PROPERTY {
        pBuffer: output.as_mut_ptr() as usize,
        u32ValidFrameCount: 0,
        u32BufferFlags: APO_BUFFER_FLAGS(0),
        u32Signature: 0,
    };
    let pin = [&cin as *const _];
    let mut pout = [&mut cout as *mut _];
    unsafe { apo.rt.APOProcess(0, pin.as_ptr(), 1, pout.as_mut_ptr()) };
    assert!(output.iter().all(|&s| s == 7.0));
    assert_eq!(apo.unlock(), S_OK);
}

fn live_readers(section: &ProducerSection) -> usize {
    snapshot(&section.view(), common::now_ms())
        .readers
        .iter()
        .filter(|r| r.live)
        .count()
}

#[test]
fn an_apo_released_while_locked_gives_its_slot_back() {
    let _serial = serial();
    let (apo, section) = locked_float(2, 480);
    let held = live_readers(&section);
    drop(apo);
    assert_eq!(live_readers(&section) + 1, held);
}

/// A child that waits for its input to close, with no console at all (no
/// window, no console host).
fn waiting_child() -> std::process::Child {
    use std::os::windows::process::CommandExt as _;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    std::process::Command::new("findstr")
        .arg("x")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(DETACHED_PROCESS)
        .spawn()
        .unwrap()
}

/// An audiodg that died in the middle of a claim leaves the slot claimed:
/// the next stream to lock frees it once the process is proven ended, and
/// never while it lives.
#[test]
fn a_claim_left_by_a_dead_process_is_freed_when_a_stream_locks() {
    let _serial = serial();
    let mut claimer = waiting_child();
    let (first, section) = locked_float(2, 480);
    let view = section.view();
    // Every other slot held, as other microphones hold them; the claimer
    // process left one claim in progress.
    let squatters: Vec<Reader> = (0..MAX_READERS)
        .filter_map(|_| Reader::claim(&view, common::now_ms(), std::process::id(), 48_000, 2))
        .collect();
    let left = squatters[0].slot();
    let lease = header_layout()
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| *name == "lease")
        .nth(left)
        .map(|(index, _)| view.fields()[index])
        .unwrap();
    let claim = u64::from(claimer.id()) << 32 | 1 << 31 | 77;
    lease.store(claim);
    // Releasing a reader whose slot was taken over does nothing.
    let _give_back = GiveBack(|| {
        if lease.load() == claim {
            lease.store(0);
        }
        for squatter in &squatters {
            squatter.release(&view);
        }
    });
    let lock = || {
        let apo = Apo::plain(&apo_factory());
        apo.initialize();
        assert_eq!(apo.lock(&float(48_000, 2), 480), S_OK);
        apo
    };

    // Its process lives (it may only be stalled): the claim stays.
    let kept = lock();
    assert_eq!(lease.load(), claim, "a live process's claim was freed");
    assert_eq!(kept.unlock(), S_OK);

    // Its process ended: freed, and claimed by the stream. The test still
    // holds the process, so no live process can take its ID meanwhile.
    drop(claimer.stdin.take());
    claimer.wait().unwrap();
    let freed = lock();
    drop(claimer);
    let now = lease.load();
    assert_eq!(
        now >> 32,
        u64::from(std::process::id()),
        "not claimed again"
    );
    assert_eq!(now & 1 << 31, 0, "the claim did not end");
    assert_eq!(freed.unlock(), S_OK);
    assert_eq!(first.unlock(), S_OK);
}

/// The kill switch the setup helper writes: read at each stream start, it
/// leaves the microphone untouched even while the soundboard plays.
#[test]
fn the_kill_switch_passes_the_microphone_through() {
    let serial = serial();
    // An earlier stream created the section.
    let (apo, section) = locked_float(1, 480);
    assert_eq!(apo.unlock(), S_OK);
    drop(apo);
    let input = vec![0.1f32; 480];
    let mut output = vec![0f32; 480];

    serial.registry.set_disabled(Some(1));
    let apo = Apo::plain(&apo_factory());
    apo.initialize();
    assert_eq!(apo.lock(&float(48_000, 1), 480), S_OK);
    let fed = common::feed(&section.view(), 4_800, true, || 0.5);
    assert!(fed.rates.is_empty(), "a disabled stream claims no slot");
    apo.process(&input, &mut output, 1, BUFFER_VALID);
    assert_eq!(bits(&output), bits(&input));
    assert_eq!(apo.unlock(), S_OK);

    // Switched back on (0, as the overlay's « Réactiver » writes it).
    serial.registry.set_disabled(Some(0));
    let (apo, section) = locked_float(1, 480);
    common::feed(&section.view(), 4_800, true, || 0.5);
    apo.process(&input, &mut output, 1, BUFFER_VALID);
    assert!(
        output.iter().all(|&s| (s - 0.6).abs() < 1e-6),
        "{:?}",
        &output[..4]
    );
    assert_eq!(apo.unlock(), S_OK);
}

/// `size` bytes of `fill` ending exactly at a page that cannot be read:
/// any read past them faults (and fails the test).
struct Guarded {
    base: *mut std::ffi::c_void,
    page: usize,
}

impl Guarded {
    fn new() -> Guarded {
        use windows::Win32::System::Memory::{
            VirtualAlloc, VirtualProtect, MEM_COMMIT, MEM_RESERVE, PAGE_NOACCESS,
            PAGE_PROTECTION_FLAGS, PAGE_READWRITE,
        };
        let page = 4096;
        let base =
            unsafe { VirtualAlloc(None, 2 * page, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        assert!(!base.is_null());
        let mut old = PAGE_PROTECTION_FLAGS::default();
        unsafe {
            VirtualProtect(
                base.cast::<u8>().add(page).cast(),
                page,
                PAGE_NOACCESS,
                &mut old,
            )
        }
        .unwrap();
        Guarded { base, page }
    }

    fn tail(&self, bytes: &[u8]) -> *const u8 {
        assert!(bytes.len() <= self.page);
        unsafe {
            let start = self.base.cast::<u8>().add(self.page - bytes.len());
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), start, bytes.len());
            start
        }
    }
}

impl Drop for Guarded {
    fn drop(&mut self) {
        use windows::Win32::System::Memory::{VirtualFree, MEM_RELEASE};
        unsafe { VirtualFree(self.base, 0, MEM_RELEASE) }.unwrap();
    }
}

/// The engine names the microphone it initialises the APO for (the last
/// device of its collection): the APO's reader carries it, so its clean
/// microphone reaches the tap while the overlay names that microphone (the
/// voice's), and leaves it when the overlay names another.
#[test]
fn the_tap_holds_the_microphone_the_apo_serves_only_while_it_is_chosen() {
    const HEADSET: &str = "{0.0.1.00000000}.{8f0c7c3e-1f2a-4b5c-9d6e-0a1b2c3d4e5f}";
    const OTHER: &str = "{0.0.1.00000000}.{11111111-2222-3333-4444-555555555555}";
    let _serial = serial();
    for three in [true, false] {
        let apo = Apo::plain(&apo_factory());
        apo.initialize_for(&[OTHER, HEADSET], three);
        assert_eq!(apo.lock(&float(48_000, 1), 4), S_OK);
        let section =
            ProducerSection::open(common::use_test_section()).expect("the APO created its section");
        let view = section.view();
        let input = [0.25f32; 4];
        let mut output = [0f32; 4];
        // Windows writes an endpoint ID in either case.
        set_tap_endpoint(&view, endpoint_key(&HEADSET.to_uppercase()));
        let from = read_tap(&view, u64::MAX, &mut Vec::new()).next;
        apo.process(&input, &mut output, 1, BUFFER_VALID);
        let mut tapped = Vec::new();
        let from = read_tap(&view, from, &mut tapped).next;
        assert_eq!(tapped, input, "Windows 11's structure: {three}");
        set_tap_endpoint(&view, endpoint_key(OTHER));
        apo.process(&input, &mut output, 1, BUFFER_VALID);
        let mut tapped = Vec::new();
        read_tap(&view, from, &mut tapped);
        assert!(
            tapped.is_empty(),
            "Windows 11's structure: {three}: {tapped:?}"
        );
        set_tap_endpoint(&view, 0);
        assert_eq!(apo.unlock(), S_OK);
    }
}

/// P3.1 of the review of 2026-12-11: in the post-mix effect, the engine
/// initialises the APO with the structure of Windows 10
/// (`APOInitSystemEffects2`: `Initialize size=88` in the APO's log on the
/// PC of the defect), whose collection ends with the microphone. The
/// reader the APO claims names that microphone: the setup helper's check
/// looks for it there. That Windows passes the collection to a post-mix
/// effect is checked by hand (docs/rust/soundboard-mic.md).
#[test]
fn a_post_mix_instance_names_its_microphone_in_its_reader() {
    const STEAM: &str = "{0.0.1.00000000}.{b561a736-4331-45af-b205-c494dbb59fb1}";
    const OTHER: &str = "{0.0.1.00000000}.{11111111-2222-3333-4444-555555555555}";
    let _serial = serial();
    let apo = Apo::plain(&apo_factory());
    apo.initialize_for(&[OTHER, STEAM], false);
    assert_eq!(apo.lock(&float(48_000, 1), 4), S_OK);
    let section =
        ProducerSection::open(common::use_test_section()).expect("the APO created its section");
    let view = section.view();
    let input = [0.25f32; 4];
    let mut output = [0f32; 4];
    apo.process(&input, &mut output, 1, BUFFER_VALID);
    let named: Vec<u64> = beat(&view, common::now_ms())
        .iter()
        .flatten()
        .map(|slot| slot.endpoint)
        .collect();
    assert!(named.contains(&endpoint_key(STEAM)), "{named:?}");
    assert_eq!(apo.unlock(), S_OK);
}

/// A stream that found every slot taken when it locked claims one in
/// `process` once one is free: that reader carries the microphone the
/// engine named too, so the tap carries it while the overlay names it.
#[test]
fn a_slot_claimed_late_carries_the_microphone_the_apo_serves() {
    const HEADSET: &str = "{0.0.1.00000000}.{8f0c7c3e-1f2a-4b5c-9d6e-0a1b2c3d4e5f}";
    let _serial = serial();
    let (first, section) = locked_float(1, 4);
    let view = section.view();
    let squatters: Vec<Reader> = (0..MAX_READERS)
        .filter_map(|_| Reader::claim(&view, common::now_ms(), std::process::id(), 48_000, 1))
        .collect();
    // Releasing the reader that gave its slot back already does nothing.
    let _give_back = GiveBack(|| {
        set_tap_endpoint(&view, 0);
        for squatter in &squatters {
            squatter.release(&view);
        }
    });
    assert_eq!(squatters.len(), MAX_READERS - 1, "the other slots");
    let late = Apo::plain(&apo_factory());
    late.initialize_for(&[HEADSET], true);
    assert_eq!(late.lock(&float(48_000, 1), 4), S_OK);
    let freed = squatters[0].slot();
    squatters[0].release(&view);
    set_tap_endpoint(&view, endpoint_key(HEADSET));
    let from = read_tap(&view, u64::MAX, &mut Vec::new()).next;
    // A claim is tried again only this long after the one at the lock.
    std::thread::sleep(Duration::from_millis(600));
    let input = [0.25f32; 4];
    let mut output = [0f32; 4];
    late.process(&input, &mut output, 1, BUFFER_VALID);
    let live = beat(&view, common::now_ms());
    assert_eq!(
        live[freed].map(|slot| slot.endpoint),
        Some(endpoint_key(HEADSET)),
        "the slot claimed late"
    );
    let mut tapped = Vec::new();
    read_tap(&view, from, &mut tapped);
    assert_eq!(tapped, input);
    assert_eq!(late.unlock(), S_OK);
    assert_eq!(first.unlock(), S_OK);
}

/// `Initialize` reads only the bytes the engine passes, whatever their
/// size: the structures it knows, the base one, less, or none at all.
#[test]
fn initialize_reads_only_the_bytes_it_is_given() {
    use windows::Win32::Media::Audio::Apo::{
        APOInitBaseStruct, APOInitSystemEffects2, APOInitSystemEffects3,
    };
    let _serial = serial();
    let apo = Apo::plain(&apo_factory());
    let initialize = apo.apo.vtable().Initialize;
    let largest = std::mem::size_of::<APOInitSystemEffects3>()
        .max(std::mem::size_of::<APOInitSystemEffects2>());
    let mut whole = vec![0u8; largest];
    whole[..4].copy_from_slice(&(largest as u32).to_le_bytes());
    let guarded = Guarded::new();
    for size in [
        std::mem::size_of::<APOInitSystemEffects3>(),
        std::mem::size_of::<APOInitSystemEffects2>(),
        std::mem::size_of::<APOInitBaseStruct>(),
        std::mem::size_of::<APOInitBaseStruct>() - 1,
        4,
        1,
    ] {
        let data = guarded.tail(&whole[..size]);
        let hr = unsafe { initialize(apo.apo.as_raw(), size as u32, data) };
        assert_eq!(hr, S_OK, "{size} bytes");
    }
    // No data at all, whatever size comes with it.
    let size = std::mem::size_of::<APOInitSystemEffects3>() as u32;
    assert_eq!(
        unsafe { initialize(apo.apo.as_raw(), size, std::ptr::null()) },
        S_OK
    );
}
