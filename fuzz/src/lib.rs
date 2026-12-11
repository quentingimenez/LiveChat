//! Fuzz entry points of the `livechat-fuzz` crate and their deterministic
//! seed test. Each `pub fn` below is driven by the matching target in
//! `fuzz/fuzz_targets/` and asserts the invariant the fuzzer must preserve.

use lc_protocol::{ClientMessage, Envelope, ServerMessage};

/// Envelope round-trip contract shared by both protocol message enums.
///
/// `serde` is not a direct dependency of this crate: the helper stays within
/// the dependencies already declared in `fuzz/Cargo.toml` (`libfuzzer-sys`,
/// `lc-protocol`, `lc-media`, `serde_json`), so `serde::Serialize` /
/// `serde::de::DeserializeOwned` cannot be named in a where clause. Passing
/// the three `serde_json` entry points as function pointers carries their
/// bounds from the concrete call sites while keeping a single generic body
/// for both message types.
fn envelope_roundtrip<M>(
    text: &str,
    parse: fn(&str) -> Result<Envelope<M>, serde_json::Error>,
    to_json: fn(&Envelope<M>) -> Result<serde_json::Value, serde_json::Error>,
    from_json: fn(serde_json::Value) -> Result<Envelope<M>, serde_json::Error>,
) where
    M: 'static,
{
    let Ok(envelope) = parse(text) else {
        return;
    };
    let Ok(v1) = to_json(&envelope) else {
        return;
    };
    let back: Envelope<M> = from_json(v1.clone()).unwrap_or_else(|err| {
        panic!(
            "Envelope<{}> did not survive the Value round-trip: {err}; input: {text:?}",
            std::any::type_name::<M>()
        )
    });
    let roundtripped = to_json(&back).unwrap_or_else(|err| {
        panic!(
            "Envelope<{}> failed to serialize after the Value round-trip: {err}; input: {text:?}",
            std::any::type_name::<M>()
        )
    });
    assert_eq!(
        roundtripped,
        v1,
        "Envelope<{}> is not stable across a Value round-trip; input: {text:?}",
        std::any::type_name::<M>()
    );
}

/// Round-trips any UTF-8 input that parses as an `Envelope<ClientMessage>`
/// or `Envelope<ServerMessage>` through `serde_json::Value` and asserts the
/// wire representation is stable.
pub fn protocol_frame(data: &[u8]) {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    envelope_roundtrip::<ClientMessage>(
        text,
        |input| serde_json::from_str::<Envelope<ClientMessage>>(input),
        |envelope| serde_json::to_value(envelope),
        |value| serde_json::from_value::<Envelope<ClientMessage>>(value),
    );
    envelope_roundtrip::<ServerMessage>(
        text,
        |input| serde_json::from_str::<Envelope<ServerMessage>>(input),
        |envelope| serde_json::to_value(envelope),
        |value| serde_json::from_value::<Envelope<ServerMessage>>(value),
    );
}

/// Feeds UTF-8 input through the SSRF guard and asserts that every accepted
/// redirect result stays on `http`/`https`.
pub fn media_url(data: &[u8]) {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(url) = lc_media::guard::parse_media_url(text) else {
        return;
    };
    let Ok(next) = lc_media::guard::resolve_redirect(&url, text) else {
        return;
    };
    assert!(
        matches!(next.scheme(), "http" | "https"),
        "resolved scheme `{}` is neither http nor https; input: {text:?}",
        next.scheme()
    );
}

/// Parses untrusted third-party HTML/JSON with byte indices; a panic on a
/// char boundary is the bug class this target looks for, so every result is
/// deliberately ignored.
pub fn html_parsers(data: &[u8]) {
    let s = String::from_utf8_lossy(data);
    let _ = lc_media::resolve::tiktok::parse_page_html(&s, "https://www.tiktok.com/@a/video/1");
    let _ = lc_media::resolve::tiktok::photo_slides_from_raw_html(&s);
    let _ = lc_media::resolve::tiktok::extract_item_id(&s);
    let _ = lc_media::resolve::twitter::sanitize_card_html(&s);
    let _ = lc_media::html::attributes(&s);
    let _ = lc_media::html::meta_content(&s, "og:video");
    let _ = lc_media::html::script_json(&s, "__NEXT_DATA__");
    let n = data.first().copied().unwrap_or(0) as usize;
    let _ = lc_media::html::find_ci(&s, "<script", n);
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
        let _ = lc_media::resolve::twitter::tweet_card_content(&v);
        let _ = lc_media::resolve::twitter::collect_variants(&v);
        let _ = lc_media::resolve::twitter::collect_photos(&v);
    }
}

/// Reads the header of an untrusted media file: no input may panic, and an
/// unknown container never states its duration.
pub fn media_header(data: &[u8]) {
    use lc_media::declared_duration::declares_duration;
    let received = data.len() as u64;
    for format in ["mov,mp4,m4a,3gp,3g2,mj2", "mp3"] {
        let _ = declares_duration(Some(format), &mut std::io::Cursor::new(data), received);
    }
    assert!(!declares_duration(
        None,
        &mut std::io::Cursor::new(data),
        received
    ));
    fragment_cut(data, received);
}

/// Searches the entry of a fragmented file: it is always a place in the file.
fn fragment_cut(data: &[u8], received: u64) {
    use lc_media::fragment_cut::{CutSearch, CutState};
    for finished in [false, true] {
        let mut input = std::io::Cursor::new(data);
        match CutSearch::new(500, 0).advance(&mut input, received, finished) {
            CutState::Found(cut) => {
                assert!(cut.header_len <= cut.offset && cut.offset < received);
            }
            CutState::Waiting => assert!(!finished),
            CutState::Indexed | CutState::Unusable => {}
        }
    }
}

/// Bytes read one value at a time; missing bytes read as zero.
struct Script<'a> {
    data: &'a [u8],
}

impl Script<'_> {
    fn byte(&mut self) -> u8 {
        let (first, rest) = self
            .data
            .split_first()
            .map_or((0, &[][..]), |(b, r)| (*b, r));
        self.data = rest;
        first
    }

    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.byte(), self.byte(), self.byte(), self.byte()])
    }

    fn u64(&mut self) -> u64 {
        u64::from(self.u32()) | (u64::from(self.u32()) << 32)
    }
}

/// Runs a script of producer, reader and hostile-memory operations against a
/// small mic ring: neither side may panic, the applications never receive a
/// non-finite sample, and the producer and the tap stay within their rings.
pub fn mic_ring(data: &[u8]) {
    use lc_mic_ring::{
        beat, process_block, produce, read_tap, set_gain, set_voice_muted, snapshot, OwnedRing,
        Reader, MAX_SAMPLE,
    };
    use std::sync::atomic::Ordering;

    let mut script = Script { data };
    let ring_len = usize::from(script.byte() % 32);
    let tap_len = usize::from(script.byte() % 32);
    let owned = OwnedRing::with_sizes(ring_len, tap_len);
    let view = owned.view();
    view.reset();
    let mut readers: Vec<Reader> = Vec::new();
    let mut now: u64 = 1;
    while !script.data.is_empty() {
        now = now.wrapping_add(u64::from(script.byte()));
        match script.byte() % 10 {
            0 => {
                let fields = view.fields();
                let index = usize::from(script.byte()) % fields.len();
                fields[index].store(script.u64());
            }
            1 => {
                let cells: Vec<_> = view.rings().iter().chain(view.tap()).collect();
                let index = usize::from(script.byte());
                let bits = script.u32();
                if let Some(cell) = cells.get(index % cells.len().max(1)) {
                    cell.store(bits, Ordering::Relaxed);
                }
            }
            2 => {
                let rate = script.u32() % 400_000;
                let channels = u32::from(script.byte() % 40);
                if readers.len() < 6 {
                    readers.extend(Reader::claim(&view, now, std::process::id(), rate, channels));
                }
            }
            3 => {
                let index = usize::from(script.byte()) % readers.len().max(1);
                let len = usize::from(script.byte() % 48);
                let mic: Vec<f32> = (0..len).map(|_| f32::from_bits(script.u32())).collect();
                if let Some(reader) = readers.get_mut(index) {
                    let mut buf = mic.clone();
                    process_block(&view, reader, now, &mut buf);
                    assert!(buf.iter().all(|x| x.is_finite()), "{mic:?} -> {buf:?}");
                }
            }
            4 => {
                let target = u64::from(script.byte());
                let playing = script.byte() & 1 == 1;
                let bits = script.u32();
                for slot in beat(&view, now).into_iter().flatten() {
                    let written = produce(&view, slot, target, playing, || f32::from_bits(bits));
                    assert!(written <= (ring_len / 2) as u64);
                    assert!(playing || written == 0);
                }
            }
            5 => {
                let mut out = Vec::new();
                read_tap(&view, script.u64(), &mut out);
                assert!(out.len() <= tap_len);
                assert!(out.iter().all(|x| x.is_finite() && x.abs() <= MAX_SAMPLE));
            }
            6 => {
                set_gain(&view, f32::from_bits(script.u32()));
                set_voice_muted(&view, script.byte() & 1 == 1);
            }
            7 => {
                let index = usize::from(script.byte());
                if !readers.is_empty() {
                    readers.swap_remove(index % readers.len()).release(&view);
                }
            }
            8 => {
                let snap = snapshot(&view, now);
                assert!(snap.gain.is_finite());
            }
            _ => {
                now = script.u64();
                if script.byte() & 1 == 1 {
                    view.reset();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use lc_protocol::{ClientMessage, Envelope, ServerMessage};

    use super::{html_parsers, media_header, media_url, mic_ring, protocol_frame};

    fn read_seed_dir(dir: &str) -> Vec<std::path::PathBuf> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap_or_else(|err| panic!("failed to read seed dir {dir}: {err}"))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        entries.sort_by_key(|entry| entry.file_name());
        entries.into_iter().map(|entry| entry.path()).collect()
    }

    #[test]
    fn seeds_do_not_panic_or_violate_contracts() {
        let protocol_dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../crates/lc-protocol/tests/fixtures"
        );
        for path in read_seed_dir(protocol_dir) {
            let bytes = std::fs::read(&path).unwrap();
            protocol_frame(&bytes);
        }

        let media_dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../crates/lc-media/tests/fixtures"
        );
        for path in read_seed_dir(media_dir) {
            let bytes = std::fs::read(&path).unwrap();
            html_parsers(&bytes);
        }

        for url in [
            "https://www.tiktok.com/@a/video/1",
            "http://0x7f.1/",
            "http://[::ffff:127.0.0.1]/",
            "https://youtu.be/abc",
        ] {
            media_url(url.as_bytes());
        }

        for header in [
            &b"\x00\x00\x00\x10moov\x00\x00\x00\x08mvex\x00\x00\x00\x08moof"[..],
            b"\x00\x00\x00\x2csidx\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x1e\x00\x00\x00\x00",
            b"\x00\x00\x00\x01free\xff\xff\xff\xff\xff\xff\xff\xff",
            b"ID3\x04\x00\x10\x7f\x7f\x7f\x7f",
            b"\xff\xfb\x90\xc0\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00Info\x00\x00\x00\x03\x00\x00\x00\x19\xff\xff\xff\xff",
            b"\xff\xfb\x90\x40\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00VBRI\x00\x01\x00\x00\x00\x00\x00\x00\x10\x00\x00\x00\x00\x19",
        ] {
            media_header(header);
        }

        mic_ring(b"");
        mic_ring(MIC_RING_SEED);
        mic_ring(&MIC_RING_SEED[..MIC_RING_SEED.len() / 2]);
    }

    /// Claims two readers (48 kHz mono, then stereo), plays, mixes, mutes,
    /// reads the tap, scrambles the header and a ring cell, releases, jumps in
    /// time and resets: every opcode of `mic_ring` once.
    const MIC_RING_SEED: &[u8] = b"\x10\x10\
        \x01\x02\x80\xbb\x00\x00\x01\
        \x01\x02\x80\xbb\x00\x00\x02\
        \x01\x04\x08\x01\x00\x00\x80\x3f\
        \x01\x03\x00\x04\x00\x00\x00\x3f\x00\x00\x00\x3f\x00\x00\x00\x3f\x00\x00\x00\x3f\
        \x01\x06\x00\x00\x00\x40\x01\
        \x01\x03\x01\x02\x00\x00\xc0\x7f\x00\x00\x80\x7f\
        \x01\x05\x00\x00\x00\x00\x00\x00\x00\x00\
        \x01\x08\
        \x01\x00\x05\xff\xff\xff\xff\xff\xff\xff\xff\
        \x01\x01\x03\x00\x00\xc0\x7f\
        \x01\x03\x00\x02\x00\x00\x80\x3f\x00\x00\x80\x3f\
        \x01\x07\x00\
        \x01\x09\xff\xff\xff\xff\xff\xff\xff\xff\x01\
        \x01\x03\x00\x01\x00\x00\x80\x3f";

    /// Every protocol fixture must reserialize to exactly its committed
    /// golden value: the on-wire shape is pinned by the fixture files, not
    /// by the product code alone. A coherent product-side serde drift (a
    /// renamed field, a changed serialization attribute) that keeps the
    /// `Envelope<M>` round-trip STABILITY intact — everything the old
    /// `seeds_do_not_panic_or_violate_contracts` invariant can see — is
    /// caught here, because the reserialized envelope no longer equals the
    /// golden file value.
    #[test]
    fn golden_protocol_fixtures_match_their_file_value() {
        let protocol_dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../crates/lc-protocol/tests/fixtures"
        );
        for path in read_seed_dir(protocol_dir) {
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("failed to read fixture {}: {err}", path.display()));
            let file_value: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|err| {
                panic!("fixture {} is not valid JSON: {err}", path.display())
            });
            let reserialized = if let Ok(envelope) =
                serde_json::from_str::<Envelope<ClientMessage>>(&text)
            {
                serde_json::to_value(&envelope).unwrap_or_else(|err| {
                    panic!("fixture {} failed to reserialize: {err}", path.display())
                })
            } else if let Ok(envelope) = serde_json::from_str::<Envelope<ServerMessage>>(&text) {
                serde_json::to_value(&envelope).unwrap_or_else(|err| {
                    panic!("fixture {} failed to reserialize: {err}", path.display())
                })
            } else {
                panic!(
                        "fixture {} parses as neither Envelope<ClientMessage> nor Envelope<ServerMessage>",
                        path.display()
                    );
            };
            assert_eq!(
                reserialized,
                file_value,
                "fixture {} drifted from its golden file value: reserialized {} vs file {}",
                path.display(),
                reserialized,
                file_value
            );
        }
    }
}
