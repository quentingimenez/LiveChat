//! Fuzz target `mic_ring`: runs arbitrary producer, reader and hostile-memory
//! scripts against the shared mic ring of the soundboard.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    livechat_fuzz::mic_ring(data);
});
