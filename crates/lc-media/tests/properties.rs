//! Property-based tests for the `lc-media` SSRF guard and `yt-dlp` argument
//! building.
//!
//! Every property reads the security contract of a pure helper and checks it
//! over a whole generated input space, complementing the example-based unit
//! tests inside `src/`:
//!
//! - any address generated inside each blocked IPv4/IPv6 range is rejected;
//! - an IPv4-mapped IPv6 address always carries the verdict of its IPv4;
//! - every alternate IPv4 host spelling (single `u32`, `0x` hex, dotted
//!   octal, dotted hex) parses to the blocked literal it encodes;
//! - `parse_media_url` never panics and only accepts bare `http`/`https`;
//! - `resolve_redirect` never produces a non-HTTP(S) target;
//! - `build_ytdlp_args` always places the url last, right after a `--`
//!   terminator, so the url can never be read as a `yt-dlp` option;
//! - the X syndication token of any tweet id is a non-empty base-36 string
//!   without `0` or `.`, and a later tweet id never carries an earlier date;
//! - reading an oEmbed quote, which X writes and the server does not control,
//!   never panics and always returns trimmed text with a normalised language.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use lc_media::config::MediaConfig;
use lc_media::download::{build_ytdlp_args, YtdlpOptions};
use lc_media::error::MediaErrorCode;
use lc_media::guard::{
    ip_block_reason, parse_media_url, resolve_redirect, ValidatedTarget, MAX_ERROR_BODY_BYTES,
    MAX_TEXT_RESPONSE_BYTES,
};
use lc_media::resolve::twitter::{oembed_tweet_text, syndication_token, tweet_created_at_from_id};
use proptest::prelude::*;
// Extra imports besides the prelude: the regex-backed string strategy and
// the error type used to fail a single generated case without aborting the
// whole test binary.
use proptest::string::string_regex;
use proptest::test_runner::TestCaseError;
use url::{Host, Url};

/// Number of distinct blocked IPv4 ranges covered by [`blocked_ipv4`].
const BLOCKED_V4_RANGE_COUNT: usize = 13;
/// Number of distinct blocked IPv6 kinds covered by [`blocked_ipv6`].
const BLOCKED_V6_KIND_COUNT: usize = 6;

/// Builds an address inside blocked IPv4 range number `range`.
///
/// Each branch pins exactly the octets its CIDR range defines and lets the
/// remaining filler bytes vary, so the generator can produce an address in
/// every range listed by the SSRF policy.
fn blocked_ipv4(range: usize, fill: [u8; 4]) -> Ipv4Addr {
    let [a, b, c, d] = fill;
    match range {
        0 => Ipv4Addr::new(0, b, c, d),                 // 0.0.0.0/8
        1 => Ipv4Addr::new(10, b, c, d),                // 10.0.0.0/8
        2 => Ipv4Addr::new(100, 64 | (a & 0x3f), c, d), // 100.64.0.0/10
        3 => Ipv4Addr::new(127, b, c, d),               // 127.0.0.0/8
        4 => Ipv4Addr::new(169, 254, c, d),             // 169.254.0.0/16
        5 => Ipv4Addr::new(172, 16 | (a & 0x0f), c, d), // 172.16.0.0/12
        6 => Ipv4Addr::new(192, 0, 2, d),               // 192.0.2.0/24
        7 => Ipv4Addr::new(192, 168, c, d),             // 192.168.0.0/16
        8 => Ipv4Addr::new(198, 18 | (a & 0x01), c, d), // 198.18.0.0/15
        9 => Ipv4Addr::new(198, 51, 100, d),            // 198.51.100.0/24
        10 => Ipv4Addr::new(203, 0, 113, d),            // 203.0.113.0/24
        11 => Ipv4Addr::new(224 | (a & 0x0f), b, c, d), // 224.0.0.0/4
        12 => Ipv4Addr::new(240 | (a & 0x0f), b, c, d), // 240.0.0.0/4
        other => panic!("unknown blocked IPv4 range index: {other}"),
    }
}

/// Builds an address inside blocked IPv6 kind number `kind`.
///
/// Fixed kinds (`::1`, `::`) plus generated addresses inside every listed
/// prefix; the low bits vary so the whole range is covered.
fn blocked_ipv6(kind: usize, a: u16, b: u16, c: u16) -> Ipv6Addr {
    match kind {
        0 => Ipv6Addr::LOCALHOST,                                       // ::1
        1 => Ipv6Addr::UNSPECIFIED,                                     // ::
        2 => Ipv6Addr::new(0xfc00 | (a & 0x01ff), b, c, 0, 0, 0, 0, 0), // fc00::/7
        3 => Ipv6Addr::new(0xfe80 | (a & 0x003f), b, c, 0, 0, 0, 0, 0), // fe80::/10
        4 => Ipv6Addr::new(0xff00 | (a & 0x00ff), b, c, 0, 0, 0, 0, 0), // ff00::/8
        5 => Ipv6Addr::new(0x2001, 0x0db8, a, b, c, 0, 0, 0),           // 2001:db8::/32
        other => panic!("unknown blocked IPv6 kind index: {other}"),
    }
}

/// Generates one address in each blocked IPv4 range across the case space.
fn blocked_ipv4_strategy() -> impl Strategy<Value = Ipv4Addr> {
    (
        0..BLOCKED_V4_RANGE_COUNT,
        any::<u8>(),
        any::<u8>(),
        any::<u8>(),
        any::<u8>(),
    )
        .prop_map(|(range, a, b, c, d)| blocked_ipv4(range, [a, b, c, d]))
}

/// Generates one address in each blocked IPv6 range across the case space.
fn blocked_ipv6_strategy() -> impl Strategy<Value = Ipv6Addr> {
    (
        0..BLOCKED_V6_KIND_COUNT,
        any::<u16>(),
        any::<u16>(),
        any::<u16>(),
    )
        .prop_map(|(kind, a, b, c)| blocked_ipv6(kind, a, b, c))
}

/// Every alternate host spelling of `ip` accepted by the URL specification.
///
/// Browsers normalize all of these forms to the same IPv4 literal, so a
/// client may hand any of them to the pipeline and the guard must still see
/// the blocked address the spelling encodes.
fn blocked_ipv4_encodings(ip: Ipv4Addr) -> Vec<String> {
    let [a, b, c, d] = ip.octets();
    let numeric = u32::from(ip);
    vec![
        format!("{ip}"),                            // dotted decimal
        numeric.to_string(),                        // single decimal u32
        format!("0x{numeric:x}"),                   // single 0x hex u32
        format!("0{a:o}.0{b:o}.0{c:o}.0{d:o}"),     // dotted octal, leading 0 per octet
        format!("0x{a:x}.0x{b:x}.0x{c:x}.0x{d:x}"), // dotted 0x hex
    ]
}

/// Arbitrary strings: fully random values, plus any code point outside the
/// Unicode `C` category (the `\PC` regex class) up to 200 characters.
fn arbitrary_strings() -> BoxedStrategy<String> {
    let any_codepoint = string_regex("\\PC{0,200}").expect("proptest supports the \\PC class");
    prop_oneof![
        2 => any::<String>(),
        1 => any_codepoint,
    ]
    .boxed()
}

/// Urls handed to `yt-dlp`: arbitrary strings plus explicitly option-shaped
/// ones (starting with `-` or `--`) that must end up after the `--`
/// terminator, never parsed as a `yt-dlp` option.
fn ytdlp_urls() -> BoxedStrategy<String> {
    let any_codepoint = string_regex("\\PC{0,80}").expect("proptest supports the \\PC class");
    prop_oneof![
        4 => any::<String>(),
        2 => any_codepoint,
        1 => Just("https://youtu.be/dQw4w9WgXcQ".to_string()),
        1 => Just("-oC:\\evil\\path.mp4".to_string()),
        1 => Just("--print".to_string()),
        1 => Just("--".to_string()),
    ]
    .boxed()
}

proptest! {
    /// Any address inside a blocked IPv4 range must be rejected.
    #[test]
    fn blocked_ipv4_ranges_are_always_rejected(ip in blocked_ipv4_strategy()) {
        prop_assert!(
            ip_block_reason(IpAddr::V4(ip)).is_some(),
            "blocked IPv4 {ip} was accepted"
        );
    }

    /// Any address inside a blocked IPv6 range must be rejected.
    #[test]
    fn blocked_ipv6_ranges_are_always_rejected(ip in blocked_ipv6_strategy()) {
        prop_assert!(
            ip_block_reason(IpAddr::V6(ip)).is_some(),
            "blocked IPv6 {ip} was accepted"
        );
    }

    /// An IPv4-mapped IPv6 address always carries the verdict of its IPv4.
    #[test]
    fn ipv4_mapped_ipv6_has_the_ipv4_verdict(raw in any::<u32>()) {
        let ipv4 = Ipv4Addr::from(raw);
        let direct = ip_block_reason(IpAddr::V4(ipv4)).is_some();
        let mapped = ip_block_reason(IpAddr::V6(ipv4.to_ipv6_mapped())).is_some();
        prop_assert_eq!(
            direct,
            mapped,
            "IPv4-mapped {} disagrees with direct {}",
            ipv4.to_ipv6_mapped(),
            ipv4
        );
    }

    /// Every alternate IPv4 host spelling parses to the blocked literal it
    /// encodes, and that literal is rejected.
    #[test]
    fn encoded_blocked_ipv4_hosts_parse_to_the_blocked_ip(ip in blocked_ipv4_strategy()) {
        for encoding in blocked_ipv4_encodings(ip) {
            let raw = format!("http://{encoding}/x");
            match parse_media_url(&raw) {
                Ok(url) => match url.host() {
                    Some(Host::Ipv4(parsed)) => {
                        prop_assert_eq!(parsed, ip, "encoding {} parsed to {}", raw, parsed);
                        prop_assert!(
                            ip_block_reason(IpAddr::V4(parsed)).is_some(),
                            "parsed host {parsed} of {raw} is not blocked"
                        );
                    }
                    other => {
                        return Err(TestCaseError::fail(format!(
                            "host of {raw} parsed to {other:?}, expected Ipv4"
                        )));
                    }
                },
                Err(error) => {
                    return Err(TestCaseError::fail(format!(
                        "blocked encoding {raw} rejected: {error}"
                    )));
                }
            }
        }
    }

    /// `parse_media_url` never panics, and whatever it accepts is a bare
    /// `http`/`https` URL with a host and no embedded credentials.
    #[test]
    fn parse_media_url_never_panics_and_only_accepts_http(raw in arbitrary_strings()) {
        if let Ok(url) = parse_media_url(&raw) {
            prop_assert!(
                matches!(url.scheme(), "http" | "https"),
                "accepted a non-HTTP(S) URL: {raw}"
            );
            prop_assert!(url.host().is_some(), "accepted a hostless URL: {raw}");
            prop_assert!(url.username().is_empty(), "accepted a username in: {raw}");
            prop_assert!(url.password().is_none(), "accepted a password in: {raw}");
        }
    }

    /// A resolved redirect never escapes `http`/`https`.
    #[test]
    fn redirects_stay_http_or_https(location in arbitrary_strings()) {
        let current = Url::parse("https://example.com/a/b").expect("valid base URL");
        if let Ok(next) = resolve_redirect(&current, &location) {
            prop_assert!(
                matches!(next.scheme(), "http" | "https"),
                "redirect location {location:?} produced scheme {}",
                next.scheme()
            );
        }
    }

    /// The url handed to `yt-dlp` is always the last argument, immediately
    /// after a `--` terminator, so it can never be read as an option — even
    /// when it starts with `-`.
    #[test]
    fn ytdlp_url_comes_last_after_double_dash(url in ytdlp_urls()) {
        let config = MediaConfig::default();
        let temp_dir = Path::new("C:\\temp\\lc-media");
        let args = build_ytdlp_args(&config, &url, temp_dir, &YtdlpOptions::default());
        prop_assert_eq!(
            args.last(),
            Some(&url),
            "url {:?} is not the last yt-dlp argument: {:?}",
            url,
            args
        );
        let before_url = args.len().checked_sub(2).and_then(|index| args.get(index));
        prop_assert_eq!(
            before_url,
            Some(&"--".to_string()),
            "no `--` terminator right before the url: {:?}",
            args
        );
    }
}

// ---------------------------------------------------------------------------
// Acceptance properties: a generated PUBLIC address must be accepted
// ---------------------------------------------------------------------------

/// First octets that no blocked IPv4 family can ever start with.
///
/// The SSRF policy blocks, by first octet: `0.0.0.0/8` ("this network",
/// which also covers the unspecified address), `10.0.0.0/8` (RFC1918
/// private), `100.64.0.0/10` (CGNAT), `127.0.0.0/8` (loopback),
/// `169.254.0.0/16` (link-local / cloud metadata), `172.16.0.0/12` (RFC1918
/// private), `192.0.2.0/24`, `198.51.100.0/24` and `203.0.113.0/24`
/// (documentation), `192.168.0.0/16` (RFC1918 private), `198.18.0.0/15`
/// (benchmarking), `224.0.0.0/4` (multicast) and `240.0.0.0/4` (reserved,
/// broadcast included). Every range below starts inside `1..=223` while
/// skipping each blocked first octet — `10`, `100`, `127`, `169`, `172`,
/// `192`, `198`, `203` — and everything from `224` on, so an address built
/// from one of them lies outside every blocked family by construction and
/// its three filler octets can vary over the whole `0..=255` space.
fn public_ipv4_first_octet() -> BoxedStrategy<u8> {
    prop_oneof![
        1 => 1..=9u8,
        1 => 11..=99u8,
        1 => 101..=126u8,
        1 => 128..=168u8,
        1 => 170..=171u8,
        1 => 173..=191u8,
        1 => 193..=197u8,
        1 => 199..=202u8,
        1 => 204..=223u8,
    ]
    .boxed()
}

/// Public IPv4 addresses: a first octet outside every blocked family and
/// three fully arbitrary octets.
fn public_ipv4_strategy() -> impl Strategy<Value = Ipv4Addr> {
    (
        public_ipv4_first_octet(),
        any::<u8>(),
        any::<u8>(),
        any::<u8>(),
    )
        .prop_map(|(a, b, c, d)| Ipv4Addr::new(a, b, c, d))
}

proptest! {
    /// An address built from a first octet outside every blocked family is
    /// public: the guard must accept it.
    #[test]
    fn public_ipv4_addresses_are_accepted(ip in public_ipv4_strategy()) {
        prop_assert!(
            ip_block_reason(IpAddr::V4(ip)).is_none(),
            "public IPv4 {ip} was rejected"
        );
    }

    /// An address whose first byte falls in `0x21..=0xFB` is public: that
    /// range excludes every blocked IPv6 kind. Bytes `0x00..=0x20` exclude
    /// `::` (unspecified), `::1` (loopback), every IPv4-mapped address
    /// (their first two bytes are zero) and the documentation range
    /// `2001:db8::/32` (first byte `0x20`); byte `0xFC`/`0xFD` excludes
    /// `fc00::/7` (ULA); byte `0xFE` excludes `fe80::/10` (link-local);
    /// byte `0xFF` excludes `ff00::/8` (multicast). The fifteen remaining
    /// bytes vary freely.
    #[test]
    fn public_ipv6_addresses_are_accepted(
        first in 0x21u8..=0xFB,
        rest in proptest::collection::vec(any::<u8>(), 15),
    ) {
        let mut octets = [0_u8; 16];
        octets[0] = first;
        octets[1..].copy_from_slice(&rest);
        let ip = Ipv6Addr::from(octets);
        prop_assert!(
            ip_block_reason(IpAddr::V6(ip)).is_none(),
            "public IPv6 {ip} was rejected"
        );
    }

    /// `parse_media_url` accepts a public IPv4 host on both bare schemes.
    #[test]
    fn parse_media_url_accepts_public_hosts(ip in public_ipv4_strategy()) {
        for raw in [format!("https://{ip}/x"), format!("http://{ip}/x")] {
            let outcome = parse_media_url(&raw);
            prop_assert!(
                outcome.is_ok(),
                "public host URL {raw} was rejected: {:?}",
                outcome.err()
            );
        }
    }

    /// Embedded credentials make a source unreadable whatever the host: a
    /// non-empty username OR a present password is refused by the policy
    /// step of `parse_media_url` (`MediaErrorCode::UnsupportedSource`).
    #[test]
    fn urls_with_embedded_credentials_are_rejected(ip in public_ipv4_strategy()) {
        for raw in [
            format!("https://user@{ip}/"),
            format!("https://:pw@{ip}/"),
            format!("https://user:pw@{ip}/"),
        ] {
            match parse_media_url(&raw) {
                Ok(_) => {
                    return Err(TestCaseError::fail(format!(
                        "URL with embedded credentials was accepted: {raw}"
                    )));
                }
                Err(error) => {
                    prop_assert_eq!(
                        error.code(),
                        MediaErrorCode::UnsupportedSource,
                        "URL {} was rejected for the wrong reason: {}",
                        raw,
                        error
                    );
                }
            }
        }
    }

    /// UNC paths and scheme-relative URLs keep their own refusal message:
    /// losing the leading `\\` / `//` check would still end in an error
    /// from `Url::parse`, but with a different reason. The message is part
    /// of the guard's contract with the user, so it is pinned.
    #[test]
    fn unc_and_scheme_relative_urls_keep_their_refusal_reason(
        tail in "[a-zA-Z0-9./_@-]{0,40}",
    ) {
        for prefix in ["//", "\\\\"] {
            match parse_media_url(&format!("{prefix}{tail}")) {
                Ok(_) => {
                    return Err(TestCaseError::fail(format!(
                        "UNC or scheme-relative URL was accepted: {prefix}{tail}"
                    )));
                }
                Err(error) => {
                    prop_assert_eq!(
                        error.code(),
                        MediaErrorCode::UnsupportedSource,
                        "{}{} was rejected with the wrong code: {}",
                        prefix,
                        tail,
                        error
                    );
                    prop_assert_eq!(
                        error.message(),
                        "les chemins UNC et les URL relatives sont refusés par la politique média",
                        "{}{} was rejected for the wrong reason: {}",
                        prefix,
                        tail,
                        error
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Missed-mutant kills: policy pins and documentation-range neighbors
// ---------------------------------------------------------------------------

/// The response-size limits are guard policy, not incidental constants:
/// raising them changes what a redirect body may do to memory, so the
/// documented values (4 MiB of text, an 8 KiB error excerpt) are pinned.
#[test]
fn text_response_limits_pin_their_documented_values() {
    assert_eq!(MAX_TEXT_RESPONSE_BYTES, 4_194_304);
    assert_eq!(MAX_ERROR_BODY_BYTES, 8_192);
}

/// `url_str` is the text handed to the downloader and the logs: it must
/// be the canonical form of the validated URL, never a placeholder.
#[test]
fn url_str_returns_the_canonical_url_text() {
    let url = parse_media_url("https://example.com/x").unwrap();
    let target = ValidatedTarget {
        url,
        host: "example.com".to_string(),
        port: 443,
        addrs: Vec::new(),
    };
    assert_eq!(target.url_str(), "https://example.com/x");
}

/// Public addresses inside the /8s that also host blocked ranges: only
/// the documented sub-ranges of 192/8, 198/8 and 203/8 are refused
/// (`192.0.2.0/24`, `192.168.0.0/16`, `198.51.100.0/24`, `198.18.0.0/15`,
/// `203.0.113.0/24`), the rest of each /8 is public.
fn documentation_range_neighbor() -> impl Strategy<Value = Ipv4Addr> {
    prop_oneof![
        1 => (Just(192u8), any::<u8>(), any::<u8>(), any::<u8>())
            .prop_filter("public 192/8 address", |&(_, second, third, _)| {
                !(second == 0 && third == 2) && second != 168
            }),
        1 => (Just(198u8), any::<u8>(), any::<u8>(), any::<u8>())
            .prop_filter("public 198/8 address", |&(_, second, third, _)| {
                !(second == 51 && third == 100) && !(second == 18 || second == 19)
            }),
        1 => (Just(203u8), any::<u8>(), any::<u8>(), any::<u8>())
            .prop_filter("public 203/8 address", |&(_, second, third, _)| {
                !(second == 0 && third == 113)
            }),
    ]
    .prop_map(|(first, second, third, fourth)| Ipv4Addr::new(first, second, third, fourth))
}

proptest! {
    /// `192.100.x.x` stays public even though `192.0.2.0/24` and
    /// `192.168.0.0/16` are blocked, and the same holds for the neighbors
    /// of `198.51.100.0/24`, `198.18.0.0/15` and `203.0.113.0/24`. A block
    /// keyed on the first octet alone — a weakened `&&` turned into `||` —
    /// over-blocks a whole /8 and fails here.
    #[test]
    fn documentation_range_neighbors_are_public(ip in documentation_range_neighbor()) {
        prop_assert!(
            ip_block_reason(IpAddr::V4(ip)).is_none(),
            "public IPv4 {ip} neighboring a blocked range was rejected"
        );
    }
}

/// The random neighbor property above only kills the over-block mutants
/// probabilistically: its 256 cases may or may not draw an address with a
/// 51, 100 or 2 octet, and a nightly runner can miss the draw (this
/// actually happened: guard.rs:153:45 `&&` -> `||` survived a full CI run).
/// These literal neighbors pin the exact boundaries such a mutant
/// over-blocks, deterministically and per arm.
#[test]
fn documentation_range_neighbors_pin_the_boundary_literals() {
    let neighbors = [
        "192.0.3.1",    // a block keyed on 192.x.x.x alone rejects it
        "192.0.5.1",    // a block keyed on 192.0.x.x alone rejects it
        "192.169.2.1",  // a block keyed on any x.x.2 octet alone rejects it
        "198.51.101.1", // a block keyed on 198.51.x.x alone rejects it
        "198.52.100.1", // a block keyed on 198.x.x.100 alone rejects it
        "203.0.114.1",  // a block keyed on 203.x.x.x alone rejects it
        "203.5.113.1",  // a block keyed on 203.x.x.113 alone rejects it
    ];
    for ip in neighbors {
        let parsed: Ipv4Addr = ip.parse().unwrap();
        assert_eq!(
            ip_block_reason(IpAddr::V4(parsed)),
            None,
            "public IPv4 {ip} neighboring a blocked range was rejected"
        );
    }
}

/// The IPv6 reason labels are user-facing policy text, and they keep a
/// plain loopback distinct from an IPv4-mapped one: deleting a mapped
/// arm of `ipv6_block_reason`, or weakening the mapped detection itself
/// (which re-routes `::1` through the IPv4 rules), changes the label and
/// fails this pin.
#[test]
fn blocked_ipv6_reasons_pin_their_documented_labels() {
    let loopback: Ipv6Addr = "::1".parse().unwrap();
    assert_eq!(ip_block_reason(IpAddr::V6(loopback)), Some("boucle locale"));

    let mapped_loopback: Ipv6Addr = "::ffff:127.0.0.1".parse().unwrap();
    assert_eq!(
        ip_block_reason(IpAddr::V6(mapped_loopback)),
        Some("boucle locale (IPv4 mappée)")
    );

    let mapped_private: Ipv6Addr = "::ffff:10.0.0.1".parse().unwrap();
    assert_eq!(
        ip_block_reason(IpAddr::V6(mapped_private)),
        Some("réseau privé IPv4 mappé (RFC1918)")
    );
}

/// The source-cookie importer is the only path between the admin paste and the
/// Netscape cookie file `yt-dlp` reads: whatever the format, the accepted text
/// must stay on one line, carry no control character, and re-import to itself.
/// These properties hold over generated headers and DevTools tables, including
/// hostile values (`;`, tab, LF, NUL) that must be dropped instead of pasted.
mod cookie_import {
    use lc_media::cookie::{import_source_cookie, MAX_COOKIE_HEADER_CHARS, YOUTUBE_COOKIE_DOMAINS};
    use lc_media::download::parse_cookie_pairs;
    use proptest::prelude::*;
    use proptest::string::string_regex;

    /// A value shaped like the real ones, with hostile characters mixed in.
    fn cookie_value() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                Just('a'),
                Just('Z'),
                Just('9'),
                Just('='),
                Just('&'),
                Just('%'),
                Just('+'),
                Just('/'),
                Just('-'),
                Just(' '),
                Just(';'),
                Just('\t'),
                Just('\n'),
                Just('\u{0}'),
                Just('"'),
                Just(','),
                Just('\u{e9}'),
            ],
            0..30,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    /// A cell of a pasted table: a tab or a newline would change the row shape,
    /// so those characters are excluded here (the header property covers them).
    fn table_cell() -> impl Strategy<Value = String> {
        string_regex("[A-Za-z0-9%._~+/=+-]{0,20}").unwrap()
    }

    proptest! {
        #[test]
        fn imported_headers_stay_on_one_line_and_reparse_identically(
            names in prop::collection::vec(string_regex("[A-Za-z_][A-Za-z0-9_.-]{0,12}").unwrap(), 1..6),
            values in prop::collection::vec(cookie_value(), 1..6),
        ) {
            let header_text = names
                .iter()
                .zip(&values)
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; ");
            let Some(header) = import_source_cookie(&header_text, YOUTUBE_COOKIE_DOMAINS) else {
                return Ok(());
            };
            prop_assert!(
                !header.chars().any(char::is_control),
                "control character survived: {header:?}"
            );
            prop_assert!(header.chars().count() <= MAX_COOKIE_HEADER_CHARS);
            prop_assert!(!parse_cookie_pairs(&header).is_empty());
            let reimported = import_source_cookie(&header, YOUTUBE_COOKIE_DOMAINS);
            prop_assert_eq!(
                reimported.as_deref(),
                Some(header.as_str()),
                "canonical header is not idempotent"
            );
        }

        #[test]
        fn tables_never_import_a_foreign_domain(
            rows in prop::collection::vec(
                (
                    string_regex("[A-Za-z_][A-Za-z0-9_.-]{0,8}").unwrap(),
                    table_cell(),
                    prop::sample::select(vec![".youtube.com", ".tiktok.com", "evil.example"]),
                ),
                0..8,
            ),
            include_header in any::<bool>(),
        ) {
            let mut table = String::new();
            if include_header {
                table.push_str("Name\tValue\tDomain");
            }
            for (name, value, domain) in &rows {
                if !table.is_empty() {
                    table.push('\n');
                }
                table.push_str(&format!("{name}\t{value}\t{domain}"));
            }
            let Some(header) = import_source_cookie(&table, YOUTUBE_COOKIE_DOMAINS) else {
                return Ok(());
            };
            prop_assert!(
                !header.chars().any(char::is_control),
                "control character survived: {header:?}"
            );
            let allowed: std::collections::HashSet<&str> = rows
                .iter()
                .filter(|row| row.2 == ".youtube.com")
                .map(|row| row.0.as_str())
                .collect();
            for part in header.split("; ") {
                let Some((name, _)) = part.split_once('=') else {
                    continue;
                };
                prop_assert!(
                    allowed.contains(name),
                    "cookie {name} imported from a foreign domain: {header:?}"
                );
            }
        }
    }
}

mod loudness_live {
    use std::time::Duration;

    use lc_media::config::LoudnormTargets;
    use lc_media::loudness_live::{
        decide_gain, parse_frame_line, GainDecision, GainPolicy, LoudnessProgress,
    };
    use lc_media::transcode::AudioLevel;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn parse_frame_line_never_panics(line in any::<String>()) {
            let _ = parse_frame_line(&line);
        }

        #[test]
        fn decided_estimated_gain_never_exceeds_cap(
            lufs in -100.0f64..20.0,
            measured in 20.0f64..10_000.0,
        ) {
            let progress = LoudnessProgress {
                measured_sec: measured,
                integrated_lufs: Some(lufs),
                sample_peak_dbfs: None,
                complete: false,
                failed: false,
            };
            let decision = decide_gain(
                &progress,
                Duration::from_secs(10),
                None,
                false,
                &GainPolicy::DEFAULT,
                &LoudnormTargets::default(),
            );
            if let GainDecision::Estimated(AudioLevel::Gain { gain_db, .. }) = decision {
                prop_assert!(gain_db <= 6.0, "estimated boost {gain_db} above the cap");
            }
        }
    }
}

/// The header of a media still being downloaded is untrusted.
mod declared_duration {
    use std::io::Cursor;

    use lc_media::declared_duration::declares_duration;
    use proptest::prelude::*;

    const MP4: Option<&str> = Some("mov,mp4,m4a,3gp,3g2,mj2");

    fn boxed(kind: [u8; 4], content: &[u8]) -> Vec<u8> {
        let size = u32::try_from(content.len() + 8).expect("small box");
        [&size.to_be_bytes()[..], &kind, content].concat()
    }

    proptest! {
        #[test]
        fn any_header_is_read_without_a_panic(
            bytes in proptest::collection::vec(any::<u8>(), 0..4096),
            id3 in any::<bool>(),
        ) {
            let prefix: &[u8] = if id3 { b"ID3" } else { b"" };
            let file = [prefix, &bytes].concat();
            let received = file.len() as u64;
            for format in [MP4, Some("mp3"), Some("ogg"), None] {
                let _ = declares_duration(format, &mut Cursor::new(&file), received);
            }
        }

        /// Nothing after the first fragment, and no cut, makes a fragmented MP4
        /// without an index look like a whole one.
        #[test]
        fn a_fragmented_mp4_never_states_its_duration(
            before in proptest::collection::vec(any::<u8>(), 0..64),
            after in proptest::collection::vec(any::<u8>(), 0..256),
            cut in 0_usize..512,
        ) {
            let moov = [boxed(*b"mvhd", &before), boxed(*b"mvex", b"")].concat();
            let mut file = [
                boxed(*b"ftyp", &before),
                boxed(*b"moov", &moov),
                boxed(*b"moof", b""),
                after,
            ]
            .concat();
            file.truncate(cut);
            prop_assert!(!declares_duration(MP4, &mut Cursor::new(&file), u64::MAX));
        }
    }
}

/// A fragmented MP4 still being written is searched at any moment, and the
/// entry found is the last keyframe at or before the position.
mod fragment_cut {
    use std::io::Cursor;

    use lc_media::fragment_cut::{CutSearch, CutState, FragmentCut};
    use proptest::prelude::*;

    const TIMESCALE: u32 = 1_000;
    const SOUND_TIMESCALE: u32 = 48_000;

    fn boxed(kind: [u8; 4], content: &[u8]) -> Vec<u8> {
        let size = u32::try_from(content.len() + 8).expect("small box");
        [&size.to_be_bytes()[..], &kind, content].concat()
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_be_bytes())
            .collect()
    }

    /// The edit list of a track.
    #[derive(Clone, Copy, Debug, Default)]
    struct Edits {
        /// An empty edit first, milliseconds.
        empty_ms: Option<u32>,
        /// Where the media starts, milliseconds: below zero, it is not a start.
        media_ms: i32,
        /// Whether it is written on 64 bits.
        wide: bool,
    }

    impl Edits {
        /// Milliseconds that ffmpeg takes off the dates of the track.
        fn shift_ms(self) -> i64 {
            i64::from(self.media_ms.max(0)) - i64::from(self.empty_ms.unwrap_or(0))
        }

        /// Its `edts` box, in a track of `timescale` and a file of `file_clock`.
        fn boxed(self, timescale: u32, file_clock: u32) -> Vec<u8> {
            let mut edits = Vec::new();
            if let Some(empty) = self.empty_ms {
                edits.push((u64::from(empty * file_clock / 1_000), -1));
            }
            let media = i64::from(self.media_ms) * i64::from(timescale / 1_000);
            edits.push((9_000, media));
            let version = if self.wide { 0x0100_0000 } else { 0 };
            let count = u32::try_from(edits.len()).expect("two edits");
            let mut list = words(&[version, count]);
            for (duration, time) in edits {
                if self.wide {
                    list.extend(duration.to_be_bytes());
                    list.extend(time.to_be_bytes());
                } else {
                    let duration = u32::try_from(duration).expect("small");
                    let time = i32::try_from(time).expect("small").cast_unsigned();
                    list.extend(words(&[duration, time]));
                }
                list.extend(words(&[0x0001_0000]));
            }
            boxed(*b"edts", &boxed(*b"elst", &list))
        }
    }

    fn edits() -> impl Strategy<Value = Edits> {
        let edits = (
            proptest::option::of(0_u32..200),
            -300_i32..500,
            any::<bool>(),
        );
        edits.prop_map(|(empty, media, wide)| Edits {
            // Exact in a clock of 600 or 1 000 ticks per second.
            empty_ms: empty.map(|steps| steps * 5),
            // -1 first is an empty edit.
            media_ms: if media == -1 { -2 } else { media },
            wide,
        })
    }

    fn track(id: u32, handler: [u8; 4], timescale: u32, edits: &[u8]) -> Vec<u8> {
        let media = [
            boxed(*b"mdhd", &words(&[0, 0, 0, timescale, 0, 0])),
            boxed(*b"hdlr", &[&words(&[0, 0])[..], &handler].concat()),
        ]
        .concat();
        let track = [
            boxed(*b"tkhd", &words(&[0, 0, 0, id, 0])),
            edits.to_vec(),
            boxed(*b"mdia", &media),
        ]
        .concat();
        boxed(*b"trak", &track)
    }

    fn header(sound: bool) -> Vec<u8> {
        edited_header(sound, [Edits::default(); 2], TIMESCALE)
    }

    /// A header with the edit lists of its picture and its sound, in a file of
    /// `file_clock` ticks per second.
    fn edited_header(sound: bool, [picture, audio]: [Edits; 2], file_clock: u32) -> Vec<u8> {
        let mvhd = boxed(*b"mvhd", &words(&[0, 0, 0, file_clock, 0]));
        let picture = picture.boxed(TIMESCALE, file_clock);
        let audio = audio.boxed(SOUND_TIMESCALE, file_clock);
        raw_header(sound, &mvhd, &picture, &audio)
    }

    /// A header made of these `mvhd` and `edts` boxes.
    fn raw_header(sound: bool, mvhd: &[u8], picture: &[u8], audio: &[u8]) -> Vec<u8> {
        let defaults = |id| boxed(*b"trex", &words(&[0, id, 1, 0, 0, 0]));
        let mut tracks = mvhd.to_vec();
        tracks.extend(track(1, *b"vide", TIMESCALE, picture));
        let mut extends = defaults(1);
        if sound {
            tracks.extend(track(2, *b"soun", SOUND_TIMESCALE, audio));
            extends.extend(defaults(2));
        }
        tracks.extend(boxed(*b"mvex", &extends));
        [boxed(*b"ftyp", b"isom"), boxed(*b"moov", &tracks)].concat()
    }

    /// A fragment of a file.
    #[derive(Clone, Copy, Debug)]
    struct Fragment {
        /// Delay after the previous one, milliseconds.
        delay: u32,
        keyframe: bool,
        /// Whether its sound, if any, comes with it.
        sound: bool,
        /// Whether its date is written on 64 bits.
        wide: bool,
        /// How long after its decoding its first picture is shown.
        shown_after: i32,
    }

    fn fragments() -> impl Strategy<Value = Vec<Fragment>> {
        let fragment = (0_u32..3_000, any::<[bool; 3]>(), -200_i32..200);
        let fragment =
            fragment.prop_map(|(delay, [keyframe, sound, wide], shown_after)| Fragment {
                delay,
                keyframe,
                sound,
                wide,
                shown_after,
            });
        proptest::collection::vec(fragment, 0..40)
    }

    fn traf(id: u32, time: u32, wide: bool, run: &[u32]) -> Vec<u8> {
        let date: &[u32] = if wide {
            &[0x0100_0000, 0, time]
        } else {
            &[0, time]
        };
        let traf = [
            boxed(*b"tfhd", &words(&[0x0002_0000, id])),
            boxed(*b"tfdt", &words(date)),
            boxed(*b"trun", &words(run)),
        ];
        boxed(*b"traf", &traf.concat())
    }

    /// A file made of `fragments`, with the offset and the date of each.
    fn file(fragments: &[Fragment], sound: bool) -> (Vec<u8>, Vec<(u64, u32, Fragment)>) {
        edited_file(fragments, sound, [Edits::default(); 2], TIMESCALE)
    }

    /// [`file`] with these edit lists, in a file of `file_clock` ticks per
    /// second.
    fn edited_file(
        fragments: &[Fragment],
        sound: bool,
        edits: [Edits; 2],
        file_clock: u32,
    ) -> (Vec<u8>, Vec<(u64, u32, Fragment)>) {
        with_fragments(edited_header(sound, edits, file_clock), fragments, sound)
    }

    /// `head` followed by `fragments`, with the offset and the date of each.
    fn with_fragments(
        mut bytes: Vec<u8>,
        fragments: &[Fragment],
        sound: bool,
    ) -> (Vec<u8>, Vec<(u64, u32, Fragment)>) {
        let mut time = 1_000;
        let mut index = Vec::new();
        for fragment in fragments {
            time += fragment.delay;
            index.push((bytes.len() as u64, time, *fragment));
            let flags = if fragment.keyframe { 0 } else { 0x0001_0000 };
            let shown_after = fragment.shown_after.cast_unsigned();
            let decoded = time.wrapping_sub(shown_after);
            let run = [0x0100_0804, 1, flags, shown_after];
            let mut trafs = traf(1, decoded, fragment.wide, &run);
            if sound && fragment.sound {
                // Its sound starts at the whole second.
                let sound_time = time / TIMESCALE * SOUND_TIMESCALE;
                trafs.extend(traf(2, sound_time, fragment.wide, &[0, 1]));
            }
            bytes.extend(boxed(*b"moof", &trafs));
            bytes.extend(boxed(*b"mdat", &[1; 5]));
        }
        (bytes, index)
    }

    /// Searches while the file grows by `step` bytes, up to its end.
    fn grown(bytes: &[u8], target_cs: u64, step: usize) -> CutState {
        let mut search = CutSearch::new(target_cs, 0);
        let mut received = 0;
        while received < bytes.len() {
            received = bytes.len().min(received + step);
            let part = &bytes[..received];
            let state = search.advance(&mut Cursor::new(part), received as u64, false);
            if state != CutState::Waiting {
                return state;
            }
        }
        CutState::Waiting
    }

    /// A damaged size ends the header a few bytes into the header of its next
    /// box: what lies past the end of the header is not read, however much of
    /// it has arrived. The tail of 1 byte is the shrunk case of the seed
    /// `cc 667989b7…` of `a_growing_file_gives_the_same_answer` (byte 15 set
    /// to 37, a target of 0 and a step of 1).
    #[test]
    fn a_header_that_ends_inside_the_header_of_a_box_gives_the_same_answer() {
        let fragment = |wide| Fragment {
            delay: 0,
            keyframe: false,
            sound: false,
            wide,
            shown_after: 0,
        };
        let wide = [
            false, true, false, true, true, false, false, false, false, false, false, false, false,
            false, true, false, false, false, true, false, true,
        ];
        let (file, _) = file(&wide.map(fragment), false);
        // `moov` follows `ftyp`; it holds `mvhd`, then the header of `trak`.
        let (moov, mvhd) = (12, 28);
        for tail in 0..=8_u32 {
            let mut bytes = file.clone();
            bytes[moov..moov + 4].copy_from_slice(&(8 + mvhd + tail).to_be_bytes());
            let whole =
                CutSearch::new(0, 0).advance(&mut Cursor::new(&bytes), bytes.len() as u64, false);
            // Without `mvex`, ffmpeg finds the samples by itself.
            assert_eq!(whole, CutState::Indexed, "tail of {tail} bytes");
            assert_eq!(grown(&bytes, 0, 1), whole, "tail of {tail} bytes");
        }
    }

    proptest! {
        #[test]
        fn the_entry_is_the_last_keyframe_before_the_position(
            fragments in fragments(),
            sound in any::<bool>(),
            target_cs in 0_u64..6_000,
            late_ms in 0_u32..1_000,
            edits in [edits(), edits()],
            file_clock in prop::sample::select(vec![600_u32, 1_000]),
        ) {
            let (bytes, index) = edited_file(&fragments, sound, edits, file_clock);
            // Dates as ffmpeg reads them, moved by the edit list of each track.
            let [picture, audio] = edits;
            let shown = |time: u32| i64::from(time) - picture.shift_ms();
            let heard = |time: u32| i64::from(time / 1_000 * 1_000) - audio.shift_ms();
            // The file starts `late_ms` before its first picture.
            let start = index.first().map_or(0, |(_, time, _)| shown(*time) - i64::from(late_ms));
            let target = start + i64::try_from(target_cs * 10).expect("small");
            let reached = |(_, time, fragment): &&(u64, u32, Fragment)| {
                shown(*time) <= target && !(sound && fragment.sound && heard(*time) > target)
            };
            let before: Vec<_> = index.iter().take_while(reached).collect();
            let entry = before.iter().rev().find(|(_, _, fragment)| {
                fragment.keyframe && (fragment.sound || !sound)
            });
            let expected = entry.map_or(CutState::Unusable, |(offset, _, _)| {
                CutState::Found(FragmentCut {
                    header_len: edited_header(sound, edits, file_clock).len() as u64,
                    offset: *offset,
                    start_us: start * 1_000,
                })
            });
            let search = |finished| {
                CutSearch::new(target_cs, start * 1_000).advance(
                    &mut Cursor::new(&bytes),
                    bytes.len() as u64,
                    finished,
                )
            };
            prop_assert_eq!(search(true), expected);
            let passed = before.len() < index.len();
            prop_assert_eq!(search(false), if passed { expected } else { CutState::Waiting });
        }

        /// Edit lists of any length and any value, in a file of any clock: a list
        /// with an edit that lasts less than zero is refused by ffmpeg.
        #[test]
        fn any_edit_list_is_searched_without_a_panic(
            wide in any::<bool>(),
            edits in proptest::collection::vec(
                (any::<u64>(), prop_oneof![Just(-1_i64), any::<i64>()]),
                0..4,
            ),
            file_clock in any::<u32>(),
            fragments in fragments(),
            target_cs in any::<u64>(),
            finished in any::<bool>(),
        ) {
            let version = if wide { 0x0100_0000 } else { 0 };
            let count = u32::try_from(edits.len()).expect("few edits");
            let mut list = words(&[version, count]);
            for (duration, time) in &edits {
                let (duration, time) = (duration.to_be_bytes(), time.to_be_bytes());
                // The last 32 bits of each, in a list of version 0.
                let from = if wide { 0 } else { 4 };
                list.extend([&duration[from..], &time[from..], &words(&[0x0001_0000])].concat());
            }
            let picture = boxed(*b"edts", &boxed(*b"elst", &list));
            let mvhd = boxed(*b"mvhd", &words(&[0, 0, 0, file_clock, 0]));
            let (bytes, _) = with_fragments(raw_header(false, &mvhd, &picture, &[]), &fragments, false);
            let state = CutSearch::new(target_cs, 0).advance(
                &mut Cursor::new(&bytes),
                bytes.len() as u64,
                finished,
            );
            if let CutState::Found(cut) = state {
                prop_assert!(cut.header_len <= cut.offset && cut.offset < bytes.len() as u64);
            }
            if wide && edits.iter().any(|(duration, _)| duration.leading_zeros() == 0) {
                prop_assert_eq!(state, CutState::Unusable);
            }
        }

        /// The answer does not depend on how the file arrived, even a damaged one.
        #[test]
        fn a_growing_file_gives_the_same_answer(
            fragments in fragments(),
            sound in any::<bool>(),
            damage in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..4),
            target_cs in 0_u64..6_000,
            step in 1_usize..200,
        ) {
            let (mut bytes, _) = file(&fragments, sound);
            for (place, value) in damage {
                let place = place.index(bytes.len());
                bytes[place] = value;
            }
            let whole = CutSearch::new(target_cs, 0).advance(
                &mut Cursor::new(&bytes),
                bytes.len() as u64,
                false,
            );
            prop_assert_eq!(grown(&bytes, target_cs, step), whole);
        }

        #[test]
        fn any_bytes_are_searched_without_a_panic(
            bytes in proptest::collection::vec(any::<u8>(), 0..64),
            place in 0_usize..10,
            target_cs in any::<u64>(),
            received in any::<u64>(),
            finished in any::<bool>(),
        ) {
            // Anywhere in an MP4, down to the boxes that are read.
            let track = |kind| boxed(*b"traf", &boxed(kind, &bytes));
            let start = boxed(*b"ftyp", b"isom");
            let file = match place {
                0 => bytes.clone(),
                1 => [start, bytes.clone()].concat(),
                2 => [start, boxed(*b"moov", &boxed(*b"mvex", &bytes))].concat(),
                3 => [start, boxed(*b"moov", &[boxed(*b"mvex", &[]), bytes.clone()].concat())].concat(),
                4 => [header(true), boxed(*b"moof", &bytes)].concat(),
                5 => [header(true), boxed(*b"moof", &track(*b"tfhd"))].concat(),
                6 => {
                    let traf = [boxed(*b"tfhd", &words(&[0x0002_0000, 1])), boxed(*b"tfdt", &bytes)];
                    [header(true), boxed(*b"moof", &boxed(*b"traf", &traf.concat()))].concat()
                }
                // In an edit list, or in the clock of the file.
                8 | 9 => {
                    let edits = Edits { empty_ms: Some(500), media_ms: 40, wide: true };
                    let (mvhd, picture) = if place == 8 {
                        let list = boxed(*b"edts", &boxed(*b"elst", &bytes));
                        (boxed(*b"mvhd", &words(&[0, 0, 0, 600, 0])), list)
                    } else {
                        (boxed(*b"mvhd", &bytes), edits.boxed(TIMESCALE, 600))
                    };
                    let head = raw_header(true, &mvhd, &picture, &edits.boxed(SOUND_TIMESCALE, 600));
                    let fragment = [
                        traf(1, 5_000, true, &[0x0100_0804, 1, 0, 40]),
                        traf(2, 240_000, false, &[0, 1]),
                    ];
                    [head, boxed(*b"moof", &fragment.concat())].concat()
                }
                _ => {
                    let traf = [
                        boxed(*b"tfhd", &words(&[0x0002_0000, 1])),
                        boxed(*b"tfdt", &words(&[0, 0])),
                        boxed(*b"trun", &bytes),
                    ];
                    [header(true), boxed(*b"moof", &boxed(*b"traf", &traf.concat()))].concat()
                }
            };
            let length = file.len() as u64;
            let received = if received % 2 == 0 { length } else { received };
            let state = CutSearch::new(target_cs, 0).advance(&mut Cursor::new(&file), received, finished);
            if let CutState::Found(cut) = state {
                prop_assert!(cut.header_len <= cut.offset && cut.offset < received);
            }
        }
    }
}

// Black borders (`lc_media::crop`): whatever the frames say, a hidden band
// leaves alone at least 80 % of the frames with a picture (all of them up to
// four frames), two bands of an axis are hidden only when they are about as
// thick, and the crop leaves a real picture or hides nothing.

/// A frame box anywhere around a `width` × `height` picture, inverted or out
/// of the frame included (an all-black frame, a frame of another size).
fn crop_box(width: i64, height: i64) -> impl Strategy<Value = lc_media::crop::FrameBox> {
    (-2..width + 2, -2..width + 2, -2..height + 2, -2..height + 2)
        .prop_map(|(x1, x2, y1, y2)| lc_media::crop::FrameBox { x1, x2, y1, y2 })
}

fn crop_case() -> impl Strategy<Value = (u32, u32, Vec<lc_media::crop::FrameBox>)> {
    (2u32..2_000, 2u32..2_000).prop_flat_map(|(width, height)| {
        (
            Just(width),
            Just(height),
            prop::collection::vec(crop_box(i64::from(width), i64::from(height)), 0..12),
        )
    })
}

proptest! {
    #[test]
    fn a_crop_hides_only_what_a_fifth_of_the_frames_show((width, height, boxes) in crop_case()) {
        use lc_media::crop::{decide_crop, CropVerdict, BAND_SLACK, MIN_BORDER, MIN_KEPT};
        let verdict = decide_crop(width, height, &boxes);
        let (w, h) = (i64::from(width), i64::from(height));
        let pictured: Vec<_> = boxes
            .iter()
            .filter(|b| 0 <= b.x1 && b.x1 <= b.x2 && b.x2 < w && 0 <= b.y1 && b.y1 <= b.y2 && b.y2 < h)
            .collect();
        if pictured.len() < lc_media::crop::MIN_FRAMES {
            prop_assert_eq!(verdict, CropVerdict::Undecided);
            return Ok(());
        }
        let CropVerdict::Cropped(crop) = verdict else {
            prop_assert_eq!(verdict, CropVerdict::Uncropped);
            return Ok(());
        };
        prop_assert!(crop.top > 0 || crop.left > 0);
        for (first, second) in [(crop.top, crop.bottom), (crop.left, crop.right)] {
            prop_assert!(first.abs_diff(second) <= BAND_SLACK, "{crop:?}");
            prop_assert_eq!(first == 0, second == 0, "{:?}", crop);
            if first > 0 {
                prop_assert!(first.min(second) >= MIN_BORDER, "{crop:?}");
                prop_assert!(
                    10_000 - i64::from(first) - i64::from(second) >= i64::from(MIN_KEPT),
                    "{crop:?}"
                );
            }
        }
        // Frames a hidden band may touch: a fifth of them, rounded down.
        let spared = pictured.len() - (pictured.len() * 4).div_ceil(5);
        // Hidden rows and columns, exactly (fractions of the side).
        let hidden = |part: u16, side: i64| i64::from(part) * side;
        let touched = |enters: &dyn Fn(&lc_media::crop::FrameBox) -> bool| {
            pictured.iter().filter(|b| enters(b)).count()
        };
        let top = touched(&|b| hidden(crop.top, h) > b.y1 * 10_000);
        let bottom = touched(&|b| hidden(crop.bottom, h) > (h - 1 - b.y2) * 10_000);
        let left = touched(&|b| hidden(crop.left, w) > b.x1 * 10_000);
        let right = touched(&|b| hidden(crop.right, w) > (w - 1 - b.x2) * 10_000);
        for (side, count) in [("top", top), ("bottom", bottom), ("left", left), ("right", right)] {
            prop_assert!(count <= spared, "{crop:?}: the {side} band touches {count} of {} frames", pictured.len());
        }
    }

    #[test]
    fn a_cropdetect_log_never_panics(
        log in prop_oneof![
            r"\PC{0,400}",
            r"(Video: wrapped_avframe, [0-9x]{0,12}\n|cropdetect (x1|x2|y1|y2):-?[0-9]{0,20} ){0,30}",
        ]
    ) {
        let _ = lc_media::crop::verdict_from_log(&log);
        for line in log.lines() {
            let _ = lc_media::crop::parse_frame_box(line);
        }
    }
}

/// A tweet id, from the shortest ones to today's 19-digit snowflakes.
fn tweet_id_strategy() -> impl Strategy<Value = String> {
    string_regex("[1-9][0-9]{0,18}").expect("tweet id regex")
}

proptest! {
    /// The token X derives client-side is a non-empty base-36 string that
    /// carries neither `0` nor the decimal point, whatever the tweet id.
    ///
    /// Those two characters are what the embed strips: keeping one would send
    /// a token X refuses.
    #[test]
    fn a_syndication_token_is_base36_without_zero(id in tweet_id_strategy()) {
        let token = syndication_token(&id);
        prop_assert!(!token.is_empty(), "id {id} produced an empty token");
        for symbol in token.chars() {
            prop_assert!(
                symbol.is_ascii_digit() || symbol.is_ascii_lowercase(),
                "id {id}: token {token} holds {symbol:?}"
            );
            prop_assert_ne!(symbol, '0', "id {}: token {} kept a zero", id, token);
        }
        // The derivation reads the id alone, so it must be reproducible.
        prop_assert_eq!(syndication_token(&id), token);
    }

    /// The token lands in the query string unescaped: percent-encoding it
    /// would change the value X checks.
    #[test]
    fn a_syndication_token_needs_no_escaping(id in tweet_id_strategy()) {
        let url = lc_media::resolve::twitter::build_syndication_url(&id, "fr");
        let token = syndication_token(&id);
        prop_assert!(
            url.ends_with(&format!("&token={token}")),
            "id {id}: {url} does not end with the raw token {token}"
        );
    }

    /// A date read from an id is a well-formed civil date, and a later id
    /// never resolves to an earlier day.
    #[test]
    fn a_tweet_date_is_well_formed_and_ordered(
        left in tweet_id_strategy(),
        right in tweet_id_strategy(),
    ) {
        for id in [&left, &right] {
            let Some(date) = tweet_created_at_from_id(id) else {
                continue;
            };
            let parts: Vec<&str> = date.split('-').collect();
            prop_assert_eq!(parts.len(), 3, "id {}: {} is not a civil date", id, date);
            prop_assert_eq!(parts[0].len(), 4, "id {}: {} has no 4-digit year", id, date);
            let month: u32 = parts[1].parse().map_err(|_| {
                TestCaseError::fail(format!("id {id}: {date} has no numeric month"))
            })?;
            let day: u32 = parts[2].parse().map_err(|_| {
                TestCaseError::fail(format!("id {id}: {date} has no numeric day"))
            })?;
            prop_assert!((1..=12).contains(&month), "id {}: month {} of {}", id, month, date);
            prop_assert!((1..=31).contains(&day), "id {}: day {} of {}", id, day, date);
            // Snowflake ids started in November 2010 and the clock only moves
            // forward: no tweet id can predate that month.
            prop_assert!(date.as_str() >= "2010-11-04", "id {}: {} predates snowflake", id, date);
        }
        let (low, high) = if left.len() == right.len() {
            if left <= right { (&left, &right) } else { (&right, &left) }
        } else if left.len() < right.len() {
            (&left, &right)
        } else {
            (&right, &left)
        };
        if let (Some(earlier), Some(later)) = (
            tweet_created_at_from_id(low),
            tweet_created_at_from_id(high),
        ) {
            prop_assert!(
                earlier <= later,
                "id {low} ({earlier}) is newer than the larger id {high} ({later})"
            );
        }
    }
}

proptest! {
    /// An oEmbed quote is remote HTML: reading it never panics, and whatever
    /// comes back carries no tag and no unresolved entity.
    #[test]
    fn an_oembed_quote_never_panics(
        quote in prop_oneof![
            r"\PC{0,400}",
            r"(<[a-z/]{0,8}( lang=.[a-z]{0,4}.)?>|&[a-z]{0,6};|[a-z ]){0,60}",
            r"<p lang=.[A-Za-z]{0,8}. dir=.ltr.>(<br>|&amp;|&#[0-9]{0,6};|\PC){0,60}</p>",
        ]
    ) {
        let Some((text, language)) = oembed_tweet_text(&quote) else {
            return Ok(());
        };
        prop_assert!(!text.trim().is_empty(), "{quote:?} produced blank text");
        prop_assert_eq!(text.trim(), text.as_str(), "{:?} left padding", quote);
        if let Some(language) = language {
            prop_assert_eq!(
                language.to_ascii_lowercase(),
                language.clone(),
                "language {} is not normalised",
                language
            );
        }
    }
}
