//! Bounds of the live streams: a signed live URL outlives the longest live
//! by the usual expiry margin, never by much more.

use lc_protocol::{
    DEFAULT_LIVE_MAX_DURATION_SEC, LIVE_MAX_DURATION_LIMIT_SEC, LIVE_URL_TTL_MAX_SEC,
    MAX_PLAYBACK_REMAINING_MS, MEDIA_URL_EXPIRY_MARGIN_SEC,
};

// Checked when the test compiles: a wrong bound fails the build.
#[test]
fn a_live_url_lasts_the_longest_live_plus_the_margin() {
    const { assert!(DEFAULT_LIVE_MAX_DURATION_SEC <= LIVE_MAX_DURATION_LIMIT_SEC) };
    const { assert!(LIVE_MAX_DURATION_LIMIT_SEC * 1_000 <= MAX_PLAYBACK_REMAINING_MS) };
    const { assert!(LIVE_URL_TTL_MAX_SEC >= LIVE_MAX_DURATION_LIMIT_SEC + MEDIA_URL_EXPIRY_MARGIN_SEC) };
    const { assert!(LIVE_URL_TTL_MAX_SEC < 2 * LIVE_MAX_DURATION_LIMIT_SEC) };
}
