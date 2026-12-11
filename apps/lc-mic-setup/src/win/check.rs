//! The check after an installation, on this PC: what
//! `lc_mic_setup::check::run` needs from Windows. Which microphones are
//! opened, how long each is waited for, what is decided and when are
//! `run`'s and `Watch`'s (tested on every OS); this module only lists the
//! microphones, opens them and reads the APO's section.

use std::sync::Arc;

use lc_mic_ring::live_readers;
use lc_mic_setup::check::{run, Check, Held, Opener, Section, TIMING};
use lc_mic_setup::cli::EndpointId;
use lc_win_audio::capture::CaptureStream;
use lc_win_audio::{capture_devices, now_ms, CaptureDevice, DeviceState, LinkError, MicLink};

/// A microphone held open in shared mode.
struct Mic(CaptureStream);

impl Held for Mic {
    fn drain(&mut self) {
        let _drained = self.0.drain();
    }
}

/// One read of the section: opened once, then read at `now`.
fn read_section(link: &mut Option<MicLink>, now: u64) -> Section {
    if link.is_none() {
        match MicLink::open() {
            Ok(opened) => *link = Some(opened),
            // No APO has run anywhere yet: no section.
            Err(LinkError::NotFound) => return Section::Missing,
            Err(error) => return Section::Unreadable(format!("{error:?}")),
        }
    }
    link.as_ref().map_or(Section::Missing, |link| {
        Section::Readers(
            live_readers(&link.view(), now)
                .into_iter()
                .flatten()
                .map(|slot| slot.endpoint)
                .collect(),
        )
    })
}

/// The microphones Windows lists, each with whether it can record: only
/// an active one is opened.
fn listed(devices: Vec<CaptureDevice>) -> Vec<(String, bool)> {
    devices
        .into_iter()
        .map(|device| (device.id, device.state == DeviceState::Active))
        .collect()
}

/// One answer per microphone of `endpoints`, in order, `witnesses` opened
/// beside them.
pub fn check(endpoints: &[EndpointId], witnesses: &[EndpointId]) -> Vec<Check> {
    let ids: Vec<String> = endpoints.iter().map(|e| e.id.clone()).collect();
    let witnesses: Vec<String> = witnesses.iter().map(|e| e.id.clone()).collect();
    let listed = capture_devices().map(listed);
    let open: Opener<Mic> = Arc::new(|id: &str| CaptureStream::open(id).map(Mic));
    let mut link = None;
    run(
        &ids,
        &witnesses,
        listed,
        &open,
        &mut |now| read_section(&mut link, now),
        &now_ms,
        &TIMING,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_active_microphone_is_listed_as_one_to_open() {
        let device = |id: &str, state| CaptureDevice {
            id: id.to_owned(),
            name: id.to_owned(),
            default: false,
            state,
        };
        let devices = vec![
            device("active", DeviceState::Active),
            device("disabled", DeviceState::Disabled),
            device("absent", DeviceState::Absent),
        ];
        assert_eq!(
            listed(devices),
            [
                ("active".to_owned(), true),
                ("disabled".to_owned(), false),
                ("absent".to_owned(), false),
            ]
        );
    }
}
