//! The active capture endpoints (microphones), by the ID `IMMDevice::GetId`
//! gives: the ID the microphone helper installs the APO on.
#![allow(unsafe_code)]

use windows::core::PWSTR;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};

use crate::com::ComScope;

/// One microphone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureDevice {
    /// `{0.0.1.00000000}.{guid}`.
    pub id: String,
    /// The name shown in the sound settings.
    pub name: String,
    /// The default recording device (console role).
    pub default: bool,
}

/// The active capture endpoints, in the order Windows lists them.
pub fn capture_devices() -> Result<Vec<CaptureDevice>, String> {
    let _com = ComScope::new(COINIT_MULTITHREADED);
    // SAFETY: COM is initialised on this thread for the whole function; every
    // interface is released when dropped.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.message())?;
        // No default device is not an error: the list just has none marked.
        let default = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .ok()
            .and_then(|device| device_id(&device).ok());
        let collection = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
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
            devices.push(CaptureDevice {
                default: default.as_deref() == Some(id.as_str()),
                id,
                name,
            });
        }
        Ok(devices)
    }
}

/// # Safety
/// COM must be initialised on this thread.
pub(crate) unsafe fn device_id(device: &IMMDevice) -> windows::core::Result<String> {
    let raw: PWSTR = device.GetId()?;
    let id = raw.to_string();
    CoTaskMemFree(Some(raw.0.cast_const().cast()));
    id.map_err(|_| windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED))
}

/// # Safety
/// COM must be initialised on this thread.
pub(crate) unsafe fn friendly_name(device: &IMMDevice) -> Option<String> {
    let store = device.OpenPropertyStore(STGM_READ).ok()?;
    let value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
    let name = value.to_string();
    (!name.is_empty()).then_some(name)
}
