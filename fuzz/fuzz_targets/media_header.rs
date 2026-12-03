//! Fuzz target `media_header`: feeds arbitrary input to the media header reader.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    livechat_fuzz::media_header(data);
});
