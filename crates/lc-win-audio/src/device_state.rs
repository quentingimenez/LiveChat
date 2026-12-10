//! Where a capture endpoint stands in Windows. On every OS: the overlay
//! builds and tests its microphone list everywhere.

/// Where a microphone stands in Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState {
    /// Plugged in and enabled: it records.
    Active,
    /// Turned off in the sound settings of Windows.
    Disabled,
    /// Unplugged, or its hardware is gone.
    Absent,
}
