//! `format_offset_seconds` writes the `startOffsetSec` / `#t=` value of a
//! signed media URL: at most two decimals, no trailing zeros, never negative.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_protocol::format_offset_seconds;
use proptest::prelude::*;

#[test]
fn format_offset_seconds_drops_trailing_zeros() {
    assert_eq!(format_offset_seconds(5.0), "5");
    assert_eq!(format_offset_seconds(1.2), "1.2");
    assert_eq!(format_offset_seconds(1.23), "1.23");
    assert_eq!(format_offset_seconds(12.34), "12.34");
}

#[test]
fn format_offset_seconds_rounds_to_the_centisecond() {
    assert_eq!(format_offset_seconds(1.234), "1.23");
    assert_eq!(format_offset_seconds(1.236), "1.24");
    assert_eq!(format_offset_seconds(0.004), "0");
}

#[test]
fn format_offset_seconds_clamps_a_negative_offset_to_zero() {
    assert_eq!(format_offset_seconds(-3.5), "0");
}

proptest! {
    /// Every whole number of centiseconds survives the round trip through
    /// the formatted string.
    #[test]
    fn format_offset_seconds_roundtrips_centiseconds(cs in 0_u32..10_000_000) {
        let formatted = format_offset_seconds(f64::from(cs) / 100.0);
        let parsed: f64 = formatted.parse().expect("a decimal number");
        prop_assert_eq!((parsed * 100.0).round(), f64::from(cs), "{}", formatted);
    }
}
