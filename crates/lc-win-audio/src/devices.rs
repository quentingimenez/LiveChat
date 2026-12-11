//! The capture endpoints (microphones), by the ID `IMMDevice::GetId` gives:
//! the ID the microphone helper installs the APO on. The unplugged and
//! disabled ones are listed too, each with its state: the board shows those
//! the APO is still on.
#![allow(unsafe_code)]

use windows::core::PWSTR;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE,
    DEVICE_STATEMASK_ALL, DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};

use crate::com::ComScope;
use crate::DeviceState;

/// One microphone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureDevice {
    /// `{0.0.1.00000000}.{guid}`.
    pub id: String,
    /// The name shown in the sound settings.
    pub name: String,
    /// The default recording device (console role).
    pub default: bool,
    pub state: DeviceState,
}

/// The state `IMMDevice::GetState` gives, as the board tells it.
fn state_of(state: DEVICE_STATE) -> DeviceState {
    if state == DEVICE_STATE_ACTIVE {
        DeviceState::Active
    } else if state == DEVICE_STATE_DISABLED {
        DeviceState::Disabled
    } else {
        DeviceState::Absent
    }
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
            let state = device.GetState().map_or(DeviceState::Absent, state_of);
            devices.push(CaptureDevice {
                default: default.as_deref() == Some(id.as_str()),
                id,
                name,
                state,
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
    use windows::Win32::Media::Audio::{DEVICE_STATE_NOTPRESENT, DEVICE_STATE_UNPLUGGED};

    use super::*;

    #[test]
    fn a_disabled_microphone_is_not_an_unplugged_one() {
        assert_eq!(state_of(DEVICE_STATE_ACTIVE), DeviceState::Active);
        assert_eq!(state_of(DEVICE_STATE_DISABLED), DeviceState::Disabled);
        assert_eq!(state_of(DEVICE_STATE_UNPLUGGED), DeviceState::Absent);
        assert_eq!(state_of(DEVICE_STATE_NOTPRESENT), DeviceState::Absent);
        assert_eq!(state_of(DEVICE_STATE(0)), DeviceState::Absent);
    }

    #[test]
    fn the_default_microphone_is_one_of_the_microphones() {
        // Read without opening a microphone; none on a machine without one.
        let devices = capture_devices().unwrap();
        let default = default_capture_endpoint();
        let active = |device: &&CaptureDevice| device.state == DeviceState::Active;
        assert_eq!(default.is_some(), devices.iter().any(|d| active(&d)));
        if let Some(id) = &default {
            // A capture endpoint (`{0.0.0.` names an output), one of those
            // Windows lists as active.
            assert!(id.starts_with("{0.0.1."), "{id}");
            assert!(
                devices.iter().filter(active).any(|device| &device.id == id),
                "{id}"
            );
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
