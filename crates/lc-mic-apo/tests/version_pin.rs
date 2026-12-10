//! Installed PCs get a new APO DLL only when `APO_VERSION` changes: the
//! overlay compares it with the installed one before asking for a UAC
//! prompt. This test pins a hash of the code the DLL is built from to each
//! version, so a change of that code without a version bump fails here
//! instead of silently never reaching installed PCs.
//!
//! The hash covers the APO's sources, its manifest, and the parts of
//! `lc-mic-ring` the DLL uses, with comment-only lines, blank lines and line
//! endings ignored (a doc fix needs no new DLL).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use lc_mic_ring::install::APO_VERSION;
use sha2::{Digest, Sha256};

/// `(APO_VERSION, hash)`: add a line when bumping the version; never edit
/// the hash of a released version.
const PINS: &[(u32, &str)] = &[
    (
        1,
        "e0291fa7640f713c6b32224920c85942fe651fa0e4ed7a62a4bbb77261f11405",
    ),
    (
        2,
        "e051f4564521f1595789349b9ff132438e223616ce40c29a8a79eea279a9e192",
    ),
];

/// Files of `lc-mic-ring` the DLL is built from (the producer and the stats
/// are overlay-side only).
const RING_FILES: &[&str] = &[
    "install.rs",
    "layout.rs",
    "lib.rs",
    "reader.rs",
    "security.rs",
    "sync.rs",
];

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The code of a file without what cannot change the DLL.
fn normalized(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap();
    text.lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty() && !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn dll_source_hash() -> String {
    let apo = crate_dir();
    let ring = apo.parent().unwrap().join("lc-mic-ring");
    let mut files = vec![apo.join("Cargo.toml")];
    rust_files(&apo.join("src"), &mut files);
    files.extend(RING_FILES.iter().map(|f| ring.join("src").join(f)));
    files.push(ring.join("Cargo.toml"));
    let mut hasher = Sha256::new();
    for path in &files {
        let relative = path.strip_prefix(apo.parent().unwrap()).unwrap();
        hasher.update(relative.to_string_lossy().replace('\\', "/").as_bytes());
        hasher.update([0]);
        hasher.update(normalized(path).as_bytes());
        hasher.update([0]);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn the_apo_version_matches_the_code_it_was_pinned_with() {
    let hash = dll_source_hash();
    let pinned = PINS.iter().find(|(version, _)| *version == APO_VERSION);
    match pinned {
        Some((_, pinned)) => assert_eq!(
            *pinned,
            hash,
            "the APO's code changed since APO_VERSION {APO_VERSION} was pinned: bump APO_VERSION \
             in crates/lc-mic-ring/src/install.rs and add ({}, \"{hash}\") to PINS",
            APO_VERSION + 1
        ),
        None => panic!(
            "APO_VERSION {APO_VERSION} is not pinned: add ({APO_VERSION}, \"{hash}\") to PINS"
        ),
    }
}

#[test]
fn versions_only_go_up() {
    assert!(PINS.windows(2).all(|w| w[0].0 < w[1].0));
    assert_eq!(PINS.last().map(|(v, _)| *v), Some(APO_VERSION));
}

#[test]
fn comments_and_line_endings_do_not_change_the_hash() {
    let dir = std::env::temp_dir().join(format!("lc-mic-apo-pin-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.rs");
    let b = dir.join("b.rs");
    let c = dir.join("c.rs");
    std::fs::write(&a, "fn f() {\n    1\n}\n").unwrap();
    std::fs::write(
        &b,
        "//! doc\r\nfn f() {\r\n\r\n    // note\r\n    1   \r\n}\r\n",
    )
    .unwrap();
    std::fs::write(&c, "fn f() {\n    2\n}\n").unwrap();
    assert_eq!(normalized(&a), normalized(&b));
    assert_ne!(normalized(&a), normalized(&c));
    std::fs::remove_dir_all(&dir).unwrap();
}
