//! Hand-written, aggregatable COM object around `MicApo` (Windows).
//!
//! audiodg creates mode and stream effects aggregated: `CreateInstance`
//! with an outer unknown and `IID_IUnknown`. windows-rs `#[implement]`
//! cannot be aggregated, and a refused creation makes the application's
//! capture stream fail to open (P0 finding). Layout: one vtable pointer per
//! interface; the `IUnknown` methods of every interface delegate to the
//! controlling unknown (the outer object, or our own non-delegating
//! unknown when not aggregated).
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_NOINTERFACE, E_POINTER, HANDLE, S_OK};
use windows::Win32::Media::Audio::Apo::{
    IAudioMediaType, IAudioProcessingObject, IAudioProcessingObjectConfiguration,
    IAudioProcessingObjectConfiguration_Vtbl, IAudioProcessingObjectRT,
    IAudioProcessingObjectRT_Vtbl, IAudioProcessingObject_Vtbl, IAudioSystemEffects,
    IAudioSystemEffects2, IAudioSystemEffects2_Vtbl, IAudioSystemEffects_Vtbl,
    APO_CONNECTION_DESCRIPTOR, APO_CONNECTION_PROPERTY, APO_REG_PROPERTIES,
};
use windows_core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT};

use crate::apo::MicApo;

#[repr(C)]
struct Obj {
    nd: *const IUnknown_Vtbl,
    apo: *const IAudioProcessingObject_Vtbl,
    rt: *const IAudioProcessingObjectRT_Vtbl,
    cfg: *const IAudioProcessingObjectConfiguration_Vtbl,
    fx: *const IAudioSystemEffects2_Vtbl,
    refs: AtomicU32,
    /// Controlling unknown; not reference-counted (aggregation rules).
    outer: *mut c_void,
    core: MicApo,
}

const OFF_APO: usize = offset_of!(Obj, apo);
const OFF_RT: usize = offset_of!(Obj, rt);
const OFF_CFG: usize = offset_of!(Obj, cfg);
const OFF_FX: usize = offset_of!(Obj, fx);

/// The object from an interface pointer `OFF` bytes into it.
///
/// # Safety
/// `this` is a pointer this module handed out for the interface at `OFF`.
unsafe fn obj<'a, const OFF: usize>(this: *mut c_void) -> &'a Obj {
    // SAFETY: per the contract, `this - OFF` is the start of a live Obj.
    unsafe { &*(this.cast::<u8>().sub(OFF).cast::<Obj>()) }
}

/// # Safety
/// `outer` is a live COM object.
unsafe fn outer_vtbl(outer: *mut c_void) -> &'static IUnknown_Vtbl {
    // SAFETY: a COM object starts with its vtable pointer.
    unsafe { &**(outer as *const *const IUnknown_Vtbl) }
}

// ---------------------------------------------------- non-delegating IUnknown

unsafe extern "system" fn nd_qi(
    this: *mut c_void,
    iid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: `this` is the non-delegating unknown (offset 0).
    let o = unsafe { obj::<0>(this) };
    // SAFETY: checked non-null.
    let iid = unsafe { *iid };
    let base = (o as *const Obj).cast_mut().cast::<u8>();
    let offset = if iid == IUnknown::IID {
        // SAFETY: `ppv` is non-null; our own unknown is AddRef'd on itself.
        unsafe {
            *ppv = this;
            nd_addref(this);
        }
        return S_OK;
    } else if iid == IAudioProcessingObject::IID {
        OFF_APO
    } else if iid == IAudioProcessingObjectRT::IID {
        OFF_RT
    } else if iid == IAudioProcessingObjectConfiguration::IID {
        OFF_CFG
    } else if iid == IAudioSystemEffects::IID || iid == IAudioSystemEffects2::IID {
        OFF_FX
    } else {
        // SAFETY: `ppv` is non-null.
        unsafe { *ppv = std::ptr::null_mut() };
        return E_NOINTERFACE;
    };
    // SAFETY: `offset` is a field of Obj; interfaces AddRef the controlling
    // unknown.
    unsafe {
        *ppv = base.add(offset).cast();
        (outer_vtbl(o.outer).AddRef)(o.outer);
    }
    S_OK
}

unsafe extern "system" fn nd_addref(this: *mut c_void) -> u32 {
    // SAFETY: `this` is the non-delegating unknown.
    let refs = &unsafe { obj::<0>(this) }.refs;
    refs.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
}

unsafe extern "system" fn nd_release(this: *mut c_void) -> u32 {
    // SAFETY: `this` is the non-delegating unknown.
    let refs = &unsafe { obj::<0>(this) }.refs;
    let left = refs.fetch_sub(1, Ordering::AcqRel).wrapping_sub(1);
    if left == 0 {
        // SAFETY: the last reference: the Box made in `create` is freed once.
        drop(unsafe { Box::from_raw(this.cast::<Obj>()) });
    }
    left
}

static ND_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: nd_qi,
    AddRef: nd_addref,
    Release: nd_release,
};

// -------------------------------------------------------- delegating IUnknown

unsafe extern "system" fn d_qi<const OFF: usize>(
    this: *mut c_void,
    iid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: `this` is our interface at OFF; the outer object is alive
    // while any of its interfaces is.
    unsafe {
        let o = obj::<OFF>(this);
        (outer_vtbl(o.outer).QueryInterface)(o.outer, iid, ppv)
    }
}

unsafe extern "system" fn d_addref<const OFF: usize>(this: *mut c_void) -> u32 {
    // SAFETY: as in `d_qi`.
    unsafe {
        let o = obj::<OFF>(this);
        (outer_vtbl(o.outer).AddRef)(o.outer)
    }
}

unsafe extern "system" fn d_release<const OFF: usize>(this: *mut c_void) -> u32 {
    // SAFETY: as in `d_qi`.
    unsafe {
        let o = obj::<OFF>(this);
        (outer_vtbl(o.outer).Release)(o.outer)
    }
}

const fn unknown<const OFF: usize>() -> IUnknown_Vtbl {
    IUnknown_Vtbl {
        QueryInterface: d_qi::<OFF>,
        AddRef: d_addref::<OFF>,
        Release: d_release::<OFF>,
    }
}

// ------------------------------------------------- IAudioProcessingObject

unsafe extern "system" fn apo_reset(_this: *mut c_void) -> HRESULT {
    S_OK
}

unsafe extern "system" fn apo_latency(_this: *mut c_void, out: *mut i64) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = 0 };
    S_OK
}

unsafe extern "system" fn apo_regprops(
    this: *mut c_void,
    out: *mut *mut APO_REG_PROPERTIES,
) -> HRESULT {
    // SAFETY: `this` is our IAudioProcessingObject.
    unsafe { obj::<OFF_APO>(this) }
        .core
        .registration_properties(out)
}

unsafe extern "system" fn apo_init(this: *mut c_void, size: u32, data: *const u8) -> HRESULT {
    // SAFETY: `this` is our IAudioProcessingObject.
    unsafe { obj::<OFF_APO>(this) }.core.initialize(size, data)
}

/// Shared body of the two format queries.
///
/// # Safety
/// `opposite`/`requested` are null or live `IAudioMediaType`s.
unsafe fn format_query(
    core: &MicApo,
    side: &str,
    opposite: *mut c_void,
    requested: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: borrowed for the call, never released by us.
    let (opposite, requested) = unsafe {
        (
            IAudioMediaType::from_raw_borrowed(&opposite),
            IAudioMediaType::from_raw_borrowed(&requested),
        )
    };
    let (hr, format) = core.negotiate(side, opposite, requested);
    // SAFETY: `out` is non-null; the returned type carries its own AddRef.
    unsafe { *out = format.map_or(std::ptr::null_mut(), Interface::into_raw) };
    hr
}

unsafe extern "system" fn apo_in_fmt(
    this: *mut c_void,
    opposite: *mut c_void,
    requested: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: `this` is our IAudioProcessingObject; pointers from COM.
    unsafe {
        let core = &obj::<OFF_APO>(this).core;
        format_query(core, "IsInputFormatSupported", opposite, requested, out)
    }
}

unsafe extern "system" fn apo_out_fmt(
    this: *mut c_void,
    opposite: *mut c_void,
    requested: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: as in `apo_in_fmt`.
    unsafe {
        let core = &obj::<OFF_APO>(this).core;
        format_query(core, "IsOutputFormatSupported", opposite, requested, out)
    }
}

unsafe extern "system" fn apo_channels(this: *mut c_void, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: `this` is our IAudioProcessingObject; `out` is non-null.
    unsafe { *out = obj::<OFF_APO>(this).core.input_channels() };
    S_OK
}

static APO_VTBL: IAudioProcessingObject_Vtbl = IAudioProcessingObject_Vtbl {
    base__: unknown::<OFF_APO>(),
    Reset: apo_reset,
    GetLatency: apo_latency,
    GetRegistrationProperties: apo_regprops,
    Initialize: apo_init,
    IsInputFormatSupported: apo_in_fmt,
    IsOutputFormatSupported: apo_out_fmt,
    GetInputChannelCount: apo_channels,
};

// ----------------------------------------------- IAudioProcessingObjectRT

unsafe extern "system" fn rt_process(
    this: *mut c_void,
    n_inputs: u32,
    inputs: *const *const APO_CONNECTION_PROPERTY,
    n_outputs: u32,
    outputs: *mut *mut APO_CONNECTION_PROPERTY,
) {
    // SAFETY: `this` is our IAudioProcessingObjectRT; pointers from the engine.
    unsafe {
        obj::<OFF_RT>(this)
            .core
            .process(n_inputs, inputs, n_outputs, outputs)
    }
}

unsafe extern "system" fn rt_calc_in(_this: *mut c_void, frames: u32) -> u32 {
    frames
}

unsafe extern "system" fn rt_calc_out(_this: *mut c_void, frames: u32) -> u32 {
    frames
}

static RT_VTBL: IAudioProcessingObjectRT_Vtbl = IAudioProcessingObjectRT_Vtbl {
    base__: unknown::<OFF_RT>(),
    APOProcess: rt_process,
    CalcInputFrames: rt_calc_in,
    CalcOutputFrames: rt_calc_out,
};

// ------------------------------------- IAudioProcessingObjectConfiguration

unsafe extern "system" fn cfg_lock(
    this: *mut c_void,
    n_inputs: u32,
    inputs: *const *const APO_CONNECTION_DESCRIPTOR,
    n_outputs: u32,
    outputs: *const *const APO_CONNECTION_DESCRIPTOR,
) -> HRESULT {
    // SAFETY: `this` is our configuration interface; pointers from the engine.
    unsafe {
        obj::<OFF_CFG>(this)
            .core
            .lock(n_inputs, inputs, n_outputs, outputs)
    }
}

unsafe extern "system" fn cfg_unlock(this: *mut c_void) -> HRESULT {
    // SAFETY: `this` is our configuration interface.
    unsafe { obj::<OFF_CFG>(this) }.core.unlock()
}

static CFG_VTBL: IAudioProcessingObjectConfiguration_Vtbl =
    IAudioProcessingObjectConfiguration_Vtbl {
        base__: unknown::<OFF_CFG>(),
        LockForProcess: cfg_lock,
        UnlockForProcess: cfg_unlock,
    };

// ------------------------------------------------------ IAudioSystemEffects2

unsafe extern "system" fn fx_list(
    _this: *mut c_void,
    ids: *mut *mut GUID,
    count: *mut u32,
    _event: HANDLE,
) -> HRESULT {
    if ids.is_null() || count.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null. No effect is reported to the UI.
    unsafe {
        *ids = std::ptr::null_mut();
        *count = 0;
    }
    S_OK
}

static FX_VTBL: IAudioSystemEffects2_Vtbl = IAudioSystemEffects2_Vtbl {
    base__: IAudioSystemEffects_Vtbl {
        base__: unknown::<OFF_FX>(),
    },
    GetEffectsList: fx_list,
};

/// Creates an instance for the class factory. Aggregated (`outer` not
/// null), the caller must ask for `IID_IUnknown` and receives the
/// non-delegating unknown.
///
/// # Safety
/// `outer` is null or a live IUnknown; `riid`/`ppv` come from COM.
pub(crate) unsafe fn create(
    core: MicApo,
    outer: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    // SAFETY: both checked non-null.
    let iid = unsafe {
        *ppv = std::ptr::null_mut();
        *riid
    };
    if !outer.is_null() && iid != IUnknown::IID {
        return CLASS_E_NOAGGREGATION;
    }
    let raw = Box::into_raw(Box::new(Obj {
        nd: &ND_VTBL,
        apo: &APO_VTBL,
        rt: &RT_VTBL,
        cfg: &CFG_VTBL,
        fx: &FX_VTBL,
        refs: AtomicU32::new(1),
        outer,
        core,
    }));
    let nd = raw.cast::<c_void>();
    if outer.is_null() {
        // Not aggregated: we are our own controlling unknown. QueryInterface
        // takes the caller's reference, then the creation one is dropped
        // (freeing the object if the interface is unknown).
        // SAFETY: `raw` is the fresh object; `riid`/`ppv` checked above.
        unsafe {
            (*raw).outer = nd;
            let hr = nd_qi(nd, riid, ppv);
            nd_release(nd);
            hr
        }
    } else {
        // SAFETY: `ppv` is non-null; the creation reference goes to the outer.
        unsafe { *ppv = nd };
        S_OK
    }
}
