//! The capture endpoints (microphones), by the ID `IMMDevice::GetId` gives:
//! the ID the microphone helper installs the APO on. The unplugged and
//! disabled ones are listed too, marked inactive: the board shows those the
//! APO is still on.
#![allow(unsafe_code)]

use windows::core::PWSTR;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE,
    DEVICE_STATEMASK_ALL, DEVICE_STATE_ACTIVE,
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
    /// Plugged in and enabled (`DEVICE_STATE_ACTIVE`).
    pub active: bool,
}

/// Every capture endpoint, whatever its state, in the order Windows lists
/// them.
pub fn capture_devices() -> Result<Vec<CaptureDevice>, String> {
    let _com = ComScope::new(COINIT_MULTITHREADED);
    // SAFETY: COM is initialised on this thread for the whole function; every
    // interface is released when dropped.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.message())?;
        // No default device is not an error: the list just has none marked.
        let default = default_id(&enumerator);
        let collection = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE(DEVICE_STATEMASK_ALL))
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
            let active = device
                .GetState()
                .is_ok_and(|state| state == DEVICE_STATE_ACTIVE);
            devices.push(CaptureDevice {
                default: default.as_deref() == Some(id.as_str()),
                id,
                name,
                active,
            });
        }
        Ok(devices)
    }
}

/// The default recording device (console role), as `GetId` names it;
/// `None` when Windows has none. No microphone is opened.
pub fn default_capture_endpoint() -> Option<String> {
    let _com = ComScope::new(COINIT_MULTITHREADED);
    // SAFETY: COM is initialised on this thread for the whole function; every
    // interface is released when dropped.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        default_id(&enumerator)
    }
}

/// # Safety
/// COM must be initialised on this thread.
unsafe fn default_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
    enumerator
        .GetDefaultAudioEndpoint(eCapture, eConsole)
        .ok()
        .and_then(|device| device_id(&device).ok())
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_default_microphone_is_one_of_the_microphones() {
        // Read without opening a microphone; none on a machine without one.
        let devices = capture_devices().unwrap();
        let default = default_capture_endpoint();
        assert_eq!(default.is_some(), !devices.is_empty());
        if let Some(id) = &default {
            // A capture endpoint (`{0.0.0.` names an output), one of those
            // Windows lists as active.
            assert!(id.starts_with("{0.0.1."), "{id}");
            assert!(devices.iter().any(|device| &device.id == id), "{id}");
        }
        // The list marks it, and only it.
        let marked: Vec<String> = devices
            .into_iter()
            .filter(|device| device.default)
            .map(|device| device.id)
            .collect();
        assert_eq!(marked, default.into_iter().collect::<Vec<_>>());
    }
}
