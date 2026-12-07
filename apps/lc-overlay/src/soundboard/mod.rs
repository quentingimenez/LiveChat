//! Soundboard of the board window: sounds of the guild board played into the
//! user's own microphone through the LiveChat microphone APO.
//!
//! - [`mic_setup`]: installs, repairs and removes the APO (through the
//!   elevated `lc-mic-setup` helper) and plays a test sound into the
//!   microphone.

pub mod mic_setup;
