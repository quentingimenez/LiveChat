//! The Windows calls the overlay makes for the microphone APO: the SID it
//! grants the section to, the capture endpoint IDs it installs on, and the
//! section itself (opened, refused, freed with its last handle, and shared
//! with the APO's side).
#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, unsafe_code)]

use lc_mic_ring::{is_valid_sid, process_block, produce, Block, Reader, SECTION_BYTES};
use lc_mic_setup::cli::parse_endpoint;
use lc_win_audio::{capture_devices, current_user_sid, now_ms, LinkError, LocalSection, MicLink};

#[test]
fn the_user_sid_is_one_the_section_descriptor_accepts() {
    let sid = current_user_sid().unwrap();
    assert!(is_valid_sid(&sid), "{sid}");
    assert!(sid.starts_with("S-1-5-"), "{sid}");
}

#[test]
fn every_capture_endpoint_id_is_one_the_helper_installs_on() {
    // A machine without a microphone (a CI runner) lists none.
    let devices = capture_devices().unwrap();
    for device in &devices {
        assert!(parse_endpoint(&device.id).is_some(), "{}", device.id);
        assert!(!device.name.is_empty());
    }
    assert!(devices.iter().filter(|device| device.default).count() <= 1);
}

#[test]
fn the_capture_endpoints_are_listed_when_windows_has_some() {
    // The legacy waveIn API counts the active capture devices on its own.
    // SAFETY: plain call without arguments.
    let wave_in = unsafe { windows::Win32::Media::Audio::waveInGetNumDevs() };
    let listed = capture_devices().unwrap().len();
    assert_eq!(wave_in > 0, listed > 0, "waveIn {wave_in}, listed {listed}");
}

#[test]
fn the_heartbeat_clock_runs() {
    let before = now_ms();
    std::thread::sleep(std::time::Duration::from_millis(60));
    let elapsed = now_ms() - before;
    assert!((30..5_000).contains(&elapsed), "{elapsed} ms");
}

#[test]
fn a_name_outside_any_namespace_is_another_failure() {
    assert!(matches!(
        MicLink::open_named(r"NoSuchNamespace\LiveChat.MicRing").err(),
        Some(LinkError::Other(_))
    ));
}

#[test]
fn the_section_lives_until_its_last_handle_closes() {
    let section = LocalSection::create(SECTION_BYTES).unwrap();
    section.view().unwrap().reset();
    let name = section.name().to_owned();
    let link = MicLink::open_named(&name).unwrap();
    drop(section);
    assert!(
        MicLink::open_named(&name).is_ok(),
        "the overlay's link keeps the section"
    );
    drop(link);
    assert_eq!(MicLink::open_named(&name).err(), Some(LinkError::NotFound));
}

#[test]
fn each_local_section_has_its_own_name() {
    let first = LocalSection::create(SECTION_BYTES).unwrap();
    let second = LocalSection::create(SECTION_BYTES).unwrap();
    assert_ne!(first.name(), second.name());
    assert!(first.name().starts_with(r"Local\"), "{}", first.name());
}

#[test]
fn a_missing_section_is_not_found() {
    let name = format!(r"Local\LiveChat.MicRing.none.{}", std::process::id());
    assert_eq!(MicLink::open_named(&name).err(), Some(LinkError::NotFound));
}

#[test]
fn a_section_without_the_layout_is_incompatible() {
    let section = LocalSection::create(SECTION_BYTES).unwrap();
    assert!(matches!(
        MicLink::open_named(section.name()).err(),
        Some(LinkError::Incompatible(_))
    ));
}

#[test]
fn a_section_smaller_than_the_layout_is_refused() {
    let section = LocalSection::create(64 * 1024).unwrap();
    assert!(
        section.view().is_none(),
        "no view of a section smaller than the layout"
    );
    assert!(matches!(
        MicLink::open_named(section.name()).err(),
        Some(LinkError::Other(_))
    ));
}

#[test]
fn what_the_overlay_produces_reaches_the_apo_side() {
    let section = LocalSection::create(SECTION_BYTES).unwrap();
    let apo = section.view().unwrap();
    apo.reset();
    let link = MicLink::open_named(section.name()).unwrap();
    let mut reader = Reader::claim(&apo, now_ms(), 48_000, 1).unwrap();

    let produced = produce(&link.view(), now_ms(), 4_800, true, || 0.25);
    assert_eq!(produced.readers, 1);
    assert_eq!(produced.rate, Some(48_000));
    assert_eq!(produced.written, 4_800);

    let mut block = vec![0.0f32; 960];
    let result = process_block(&apo, &mut reader, now_ms(), &mut block);
    assert_eq!(result, Block::Mixed { injected: 960 });
    // After the fade-in, the silent microphone carries the soundboard.
    assert_eq!(block.last().copied(), Some(0.25));
}
