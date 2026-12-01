//! Fuzz target `mp4_head`: exercises the progressive MP4 header parser on
//! arbitrary input.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    livechat_fuzz::mp4_head(data);
});
