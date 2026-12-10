//! A section of this version laid out by another build (another
//! fingerprint), found by the first stream of an audiodg: the APO sets it
//! up again instead of reading it at the wrong offsets. A test binary of its
//! own, so a process of its own: the APO maps its section once per process,
//! and this test must create it first.
#![cfg(windows)]
#![allow(unsafe_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{factory, float, leave_state, ring_field, Apo, ProducerSection, TestRegistry};
use lc_mic_ring::{LAYOUT_HASH, MAX_READERS};
use windows::Win32::Foundation::S_OK;

#[test]
fn a_section_of_another_layout_is_set_up_again_at_the_first_stream() {
    let _registry = TestRegistry::new();
    let section = ProducerSection::create(common::use_test_section());
    let view = section.view();
    view.reset();
    // Every slot held: read as it is, the section leaves the stream none.
    leave_state(&view, MAX_READERS);
    ring_field(&view, "layout_hash", None).store(u64::from(LAYOUT_HASH ^ 1));

    let apo = Apo::plain(&factory(lc_mic_apo::DllGetClassObject));
    apo.initialize();
    assert_eq!(apo.lock(&float(48_000, 2), 480), S_OK);

    assert_eq!(view.check(), Ok(()));
    for (name, set_up) in [
        ("voice_muted", 0),
        ("gain_bits", u64::from(1.0f32.to_bits())),
        ("producer_heartbeat_ms", 0),
        ("tap_write_pos", 0),
    ] {
        assert_eq!(ring_field(&view, name, None).load(), set_up, "{name}");
    }
    let leases: Vec<u64> = (0..MAX_READERS)
        .map(|slot| ring_field(&view, "lease", Some(slot)).load())
        .collect();
    let held: Vec<u64> = leases.iter().copied().filter(|&lease| lease != 0).collect();
    assert_eq!(held.len(), 1, "leases {leases:x?}");
    assert_eq!(
        held[0] >> 32,
        u64::from(std::process::id()),
        "the stream did not claim"
    );
    assert_eq!(apo.unlock(), S_OK);
}
