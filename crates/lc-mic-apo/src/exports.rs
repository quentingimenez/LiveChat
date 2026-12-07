//! DLL entry points and the class factory (Windows).
//!
//! The factory is a static object: `AddRef`/`Release` count nothing, and it
//! accepts aggregation (see `com`). The DLL never unloads (`S_FALSE`): the
//! section view lives as long as the process.
#![allow(unsafe_code)]

use std::ffi::c_void;

use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, E_NOINTERFACE, E_POINTER, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Vtbl};
use windows_core::{IUnknown, IUnknown_Vtbl, Interface, BOOL, GUID, HRESULT};

use crate::apo::{MicApo, CLSID};
use crate::com;
use crate::log::log;

#[repr(C)]
struct Factory {
    vtbl: *const IClassFactory_Vtbl,
}

// SAFETY: the factory only holds a pointer to a static, immutable vtable.
unsafe impl Sync for Factory {}

static FACTORY_VTBL: IClassFactory_Vtbl = IClassFactory_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: factory_qi,
        AddRef: factory_addref,
        Release: factory_release,
    },
    CreateInstance: factory_create,
    LockServer: factory_lock,
};

static FACTORY: Factory = Factory {
    vtbl: &FACTORY_VTBL,
};

unsafe extern "system" fn factory_qi(
    this: *mut c_void,
    iid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: both checked non-null.
    unsafe {
        if *iid == IUnknown::IID || *iid == IClassFactory::IID {
            *ppv = this;
            S_OK
        } else {
            *ppv = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn factory_addref(_this: *mut c_void) -> u32 {
    2
}

unsafe extern "system" fn factory_release(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn factory_create(
    _this: *mut c_void,
    outer: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    let core = MicApo::new();
    let id = core.id();
    // SAFETY: pointers come from COM; `create` checks them.
    let hr = unsafe { com::create(core, outer, riid, ppv) };
    let iid = if riid.is_null() {
        GUID::zeroed()
    } else {
        // SAFETY: checked non-null.
        unsafe { *riid }
    };
    log(&format!(
        "apo#{id}: CreateInstance aggregated={} iid={iid:?} hr={hr:?}",
        !outer.is_null()
    ));
    hr
}

unsafe extern "system" fn factory_lock(_this: *mut c_void, _lock: BOOL) -> HRESULT {
    S_OK
}

/// COM entry point: the class factory of the APO's CLSID.
///
/// # Safety
/// Pointers come from the COM runtime (`ppv` writable).
#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: `ppv` checked non-null; `clsid` read only when non-null.
    unsafe {
        *ppv = std::ptr::null_mut();
        if clsid.is_null() || *clsid != CLSID {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let this = (&FACTORY as *const Factory).cast_mut().cast::<c_void>();
        factory_qi(this, riid, ppv)
    }
}

/// COM entry point: the DLL stays loaded (the section view is per process).
#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}
