//! A section of this layout that outlived the previous audiodg (the overlay
//! holds it), found by the first stream of the next one: the APO keeps it as
//! it is, readers, gain and positions, and only claims a free slot. A test
//! binary of its own, so a process of its own: the APO maps its section once
//! per process, and this test must create it first.
#![cfg(windows)]
#![allow(unsafe_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{factory, float, leave_state, Apo, ProducerSection, TestRegistry};
use lc_mic_ring::{header_layout, Field, MAX_READERS};
use windows::Win32::Foundation::S_OK;

#[test]
fn a_section_of_this_layout_is_kept_as_it_is_at_the_first_stream() {
    let _registry = TestRegistry::new();
    let section = ProducerSection::create(common::use_test_section());
    let view = section.view();
    view.reset();
    let free = MAX_READERS - 1;
    leave_state(&view, free);
    let before: Vec<u64> = view.fields().iter().map(Field::load).collect();

    let apo = Apo::plain(&factory(lc_mic_apo::DllGetClassObject));
    apo.initialize();
    assert_eq!(apo.lock(&float(48_000, 2), 480), S_OK);

    assert_eq!(view.check(), Ok(()));
    // Every field as left, but those of the free slot the stream claimed
    // and the lease count it drew from.
    let after: Vec<u64> = view.fields().iter().map(Field::load).collect();
    let layout = header_layout();
    let first_slot = layout
        .iter()
        .position(|(name, _)| *name == "lease")
        .unwrap();
    let per_slot = (layout.len() - first_slot) / MAX_READERS;
    let claimed = first_slot + free * per_slot..first_slot + (free + 1) * per_slot;
    for (index, (name, _)) in layout.iter().enumerate() {
        if !claimed.contains(&index) && *name != "next_lease" {
            assert_eq!(after[index], before[index], "{name} (field {index})");
        }
    }
    assert_eq!(
        after[claimed.start] >> 32,
        u64::from(std::process::id()),
        "the stream did not claim the free slot"
    );
    assert_eq!(apo.unlock(), S_OK);
}
