//! The OS-independent decisions of the APO: which formats it accepts (it
//! must never change the format, and must never refuse a stream it can
//! carry, or the application loses its microphone), how much of a buffer
//! one call may touch, how it reads the kill switch and the user SID, and
//! which test section names it accepts.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_mic_apo::config::{test_section_name, Config, TEST_SECTION_PREFIX};
use lc_mic_apo::format::{negotiate, Format, Locked, Negotiation};
use lc_mic_apo::log::{line, needs_rotation, MAX_LOG_BYTES};
use lc_mic_ring::{MAX_CHANNELS, MAX_RATE, MIN_RATE};
use proptest::prelude::*;

fn float(rate: f32, channels: u32) -> Format {
    Format {
        compressed: false,
        float: true,
        container_bytes: 4,
        valid_bits: 32,
        channels,
        rate,
    }
}

fn pcm16(rate: f32, channels: u32) -> Format {
    Format {
        compressed: false,
        float: false,
        container_bytes: 2,
        valid_bits: 16,
        channels,
        rate,
    }
}

#[test]
fn float_and_integer_streams_are_accepted_as_they_are() {
    let f = float(48_000.0, 2);
    assert_eq!(negotiate(Some(&f), None), Negotiation::Accept);
    assert_eq!(negotiate(Some(&f), Some(&f)), Negotiation::Accept);
    let p = pcm16(44_100.0, 1);
    assert_eq!(negotiate(Some(&p), None), Negotiation::Accept);
    assert_eq!(negotiate(Some(&p), Some(&p)), Negotiation::Accept);
}

#[test]
fn a_side_that_differs_from_the_other_gets_the_other_side_suggested() {
    let base = float(48_000.0, 2);
    for other in [
        float(44_100.0, 2),
        float(48_000.0, 1),
        pcm16(48_000.0, 2),
        Format {
            valid_bits: 24,
            ..base
        },
    ] {
        assert_eq!(
            negotiate(Some(&other), Some(&base)),
            Negotiation::SuggestOpposite,
            "{other:?}"
        );
    }
}

#[test]
fn formats_the_apo_cannot_copy_are_rejected() {
    let base = float(48_000.0, 2);
    let bad = [
        Format {
            compressed: true,
            ..base
        },
        Format {
            channels: 0,
            ..base
        },
        Format {
            channels: MAX_CHANNELS + 1,
            ..base
        },
        Format {
            container_bytes: 0,
            ..base
        },
        Format {
            container_bytes: 9,
            ..base
        },
        Format { rate: 0.0, ..base },
        Format {
            rate: -48_000.0,
            ..base
        },
        Format {
            rate: f32::NAN,
            ..base
        },
        Format {
            rate: f32::INFINITY,
            ..base
        },
    ];
    for format in bad {
        assert_eq!(
            negotiate(Some(&format), None),
            Negotiation::Reject,
            "{format:?}"
        );
        // An unusable opposite is never suggested either.
        assert_eq!(
            negotiate(Some(&base), Some(&format)),
            Negotiation::Reject,
            "{format:?}"
        );
    }
    assert_eq!(negotiate(None, Some(&base)), Negotiation::Reject);
    assert_eq!(negotiate(None, None), Negotiation::Reject);
}

#[test]
fn the_carried_limits_are_inclusive() {
    let base = float(48_000.0, 2);
    for format in [
        Format {
            channels: 1,
            ..base
        },
        Format {
            channels: MAX_CHANNELS,
            ..base
        },
        Format {
            container_bytes: 1,
            ..base
        },
        Format {
            container_bytes: 8,
            ..base
        },
    ] {
        assert!(format.frame_bytes().is_some(), "{format:?}");
    }
    assert_eq!(float(48_000.0, 2).frame_bytes(), Some(8));
    assert_eq!(pcm16(48_000.0, 6).frame_bytes(), Some(12));
}

#[test]
fn only_float32_at_a_ring_rate_is_mixed() {
    assert!(float(48_000.0, 2).mixes());
    assert!(float(MIN_RATE as f32, 1).mixes());
    assert!(float(MAX_RATE as f32, 1).mixes());
    assert!(!float((MIN_RATE - 1) as f32, 1).mixes());
    assert!(!float((MAX_RATE + 1) as f32, 1).mixes());
    assert!(!float(48_000.5, 2).mixes());
    assert!(!pcm16(48_000.0, 2).mixes());
    let f64_stream = Format {
        container_bytes: 8,
        valid_bits: 64,
        ..float(48_000.0, 2)
    };
    assert!(!f64_stream.mixes());
    assert!(!Format {
        compressed: true,
        ..float(48_000.0, 2)
    }
    .mixes());
    assert_eq!(float(44_100.0, 2).ring_rate(), Some(44_100));
    assert_eq!(float(1e12, 2).ring_rate(), None);
}

#[test]
fn a_lock_keeps_the_smaller_buffer_and_the_mix_format() {
    let f = float(48_000.0, 2);
    let locked = Locked::new(&f, &f, 480, 960).unwrap();
    assert_eq!(locked.max_frames, 480);
    assert_eq!(locked.frame_bytes, 8);
    assert_eq!(locked.mix, Some((48_000, 2)));
    let locked = Locked::new(&f, &f, 960, 441).unwrap();
    assert_eq!(locked.max_frames, 441);

    let p = pcm16(48_000.0, 2);
    let locked = Locked::new(&p, &p, 480, 480).unwrap();
    assert_eq!(locked.mix, None);
    assert_eq!(locked.samples(480), 0);
}

#[test]
fn a_lock_with_two_different_or_unusable_formats_is_refused() {
    let f = float(48_000.0, 2);
    assert_eq!(Locked::new(&f, &float(48_000.0, 1), 480, 480), None);
    let bad = Format { channels: 0, ..f };
    assert_eq!(Locked::new(&bad, &bad, 480, 480), None);
}

#[test]
fn one_call_never_touches_more_than_the_buffers_hold() {
    let f = float(48_000.0, 2);
    let locked = Locked::new(&f, &f, 480, 480).unwrap();
    assert_eq!(locked.frames(100), 100);
    assert_eq!(locked.frames(480), 480);
    assert_eq!(locked.frames(481), 480);
    assert_eq!(locked.frames(u32::MAX), 480);
    assert_eq!(locked.bytes(480), 480 * 8);
    assert_eq!(locked.samples(480), 960);
    assert_eq!(locked.bytes(0), 0);
}

#[test]
fn the_kill_switch_is_any_non_zero_value() {
    assert!(!Config::from_values(None, None).disabled);
    assert!(!Config::from_values(Some(0), None).disabled);
    assert!(Config::from_values(Some(1), None).disabled);
    assert!(Config::from_values(Some(u32::MAX), None).disabled);
}

#[test]
fn only_a_well_formed_sid_is_kept() {
    let ok = "S-1-5-21-1004336348-1177238915-682003330-1001";
    assert_eq!(
        Config::from_values(None, Some(ok)).user_sid.as_deref(),
        Some(ok)
    );
    for bad in ["", "S-1-5", "S-1-5-21-1)(A;;GA;;;WD", "garbage"] {
        assert_eq!(Config::from_values(None, Some(bad)).user_sid, None, "{bad}");
    }
    assert_eq!(Config::from_values(None, None).user_sid, None);
}

#[test]
fn test_sections_are_private_and_well_formed() {
    let ok = format!("{TEST_SECTION_PREFIX}1234-dll_A");
    assert_eq!(test_section_name(Some(&ok)), Some(ok.as_str()));
    let long_ok = format!(
        "{TEST_SECTION_PREFIX}{}",
        "a".repeat(128 - TEST_SECTION_PREFIX.len())
    );
    assert_eq!(test_section_name(Some(&long_ok)), Some(long_ok.as_str()));
    let too_long = format!("{long_ok}a");
    for bad in [
        String::new(),
        TEST_SECTION_PREFIX.to_owned(),
        r"Global\LiveChat.MicRing.v1".to_owned(),
        r"Global\LiveChat.MicRing.test.1".to_owned(),
        format!("{TEST_SECTION_PREFIX}a b"),
        format!("{TEST_SECTION_PREFIX}a\\b"),
        format!("{TEST_SECTION_PREFIX}é"),
        too_long,
    ] {
        assert_eq!(test_section_name(Some(&bad)), None, "{bad}");
    }
    assert_eq!(test_section_name(None), None);
}

#[test]
fn the_log_starts_over_at_one_mebibyte() {
    assert!(!needs_rotation(0));
    assert!(!needs_rotation(MAX_LOG_BYTES - 1));
    assert!(needs_rotation(MAX_LOG_BYTES));
    assert_eq!(MAX_LOG_BYTES, 1 << 20);
    assert_eq!(line(12, 34, "hello"), "[12] pid=34 hello");
}

fn any_format() -> impl Strategy<Value = Format> {
    (
        any::<bool>(),
        any::<bool>(),
        0u32..10,
        prop_oneof![Just(16u32), Just(24), Just(32)],
        0u32..40,
        prop_oneof![
            Just(48_000.0f32),
            Just(44_100.0),
            Just(0.0),
            Just(f32::NAN),
            Just(7_999.0),
            any::<f32>()
        ],
    )
        .prop_map(
            |(compressed, float, container_bytes, valid_bits, channels, rate)| Format {
                compressed,
                float,
                container_bytes,
                valid_bits,
                channels,
                rate,
            },
        )
}

proptest! {
    /// Whatever the engine proposes, the APO never ends up with an input
    /// different from its output: it accepts the requested format only
    /// when it equals the opposite one, and otherwise suggests the opposite.
    #[test]
    fn the_negotiation_never_lets_input_and_output_differ(
        requested in any_format(),
        opposite in proptest::option::of(any_format()),
    ) {
        match negotiate(Some(&requested), opposite.as_ref()) {
            Negotiation::Accept => {
                prop_assert!(requested.frame_bytes().is_some());
                if let Some(opposite) = opposite {
                    prop_assert_eq!(requested, opposite);
                }
            }
            Negotiation::SuggestOpposite => {
                let opposite = opposite.unwrap();
                prop_assert!(opposite.frame_bytes().is_some());
                prop_assert_ne!(requested, opposite);
            }
            Negotiation::Reject => {}
        }
    }

    /// A locked stream never reads or writes past its buffers, whatever
    /// valid frame count a call carries.
    #[test]
    fn a_call_stays_within_the_locked_buffers(
        format in any_format(),
        max_in in 0u32..10_000,
        max_out in 0u32..10_000,
        valid in any::<u32>(),
    ) {
        if let Some(locked) = Locked::new(&format, &format, max_in, max_out) {
            let frames = locked.frames(valid);
            prop_assert!(frames <= max_in && frames <= max_out);
            let capacity = (max_in.min(max_out) as usize) * locked.frame_bytes;
            prop_assert!(locked.bytes(frames) <= capacity);
            if let Some((_, channels)) = locked.mix {
                prop_assert_eq!(locked.samples(frames) * 4, locked.bytes(frames));
                prop_assert_eq!(channels, format.channels);
            }
        }
    }
}
