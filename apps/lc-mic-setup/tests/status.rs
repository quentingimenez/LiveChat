//! The `status` output the overlay reads back: it round-trips, a value can
//! never smuggle a key onto another line, and `present` / `needs_repair`
//! drive the uninstaller's prompt and the overlay's « Réparer » button.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_mic_setup::status::{Installed, Status};
use proptest::prelude::*;

const ENDPOINT: &str = "{0.0.1.00000000}.{6e0a2d4c-1b7f-4a39-9c2e-5d8b7f1a0c33}";

fn installed(version: Option<u32>) -> Installed {
    Installed {
        version,
        endpoint: Some(ENDPOINT.to_owned()),
        dll: Some(r"C:\Program Files\LiveChat\MicApo\lc_mic_apo-v1-0123456789ab.dll".to_owned()),
        disabled: false,
        backup: true,
    }
}

fn status(registered: bool, installed: Option<Installed>) -> Status {
    Status {
        bundled_version: 3,
        registered,
        installed,
    }
}

#[test]
fn an_installation_reads_back_whole() {
    let full = status(true, Some(installed(Some(3))));
    assert_eq!(Status::parse(&full.to_text()), Some(full));
    let empty = status(false, None);
    assert_eq!(Status::parse(&empty.to_text()), Some(empty));
    let nothing = Status {
        bundled_version: 0,
        registered: false,
        installed: None,
    };
    assert_eq!(Status::parse(&nothing.to_text()), Some(nothing));
}

#[test]
fn a_line_break_in_a_value_drops_the_value_instead_of_adding_a_key() {
    let mut record = installed(Some(3));
    record.endpoint = Some(format!("{ENDPOINT}\nregistered=false"));
    record.dll = Some("x\rbundled_version=99".to_owned());
    let parsed = Status::parse(&status(true, Some(record)).to_text()).unwrap();
    assert!(parsed.registered);
    assert_eq!(parsed.bundled_version, 3);
    let read = parsed.installed.unwrap();
    assert_eq!(read.endpoint, None);
    assert_eq!(read.dll, None);
}

#[test]
fn malformed_texts_are_refused() {
    for bad in [
        "",
        "registered=true\ninstalled=false\n",
        "bundled_version=1\ninstalled=false\n",
        "bundled_version=1\nregistered=true\n",
        "bundled_version=x\nregistered=true\ninstalled=false\n",
        "bundled_version=1\nregistered=yes\ninstalled=false\n",
        "bundled_version=1\nregistered=true\ninstalled=false\nnot a line\n",
        "bundled_version=1\nregistered=true\ninstalled=true\nversion=-1\n",
        "bundled_version=1\nregistered=true\ninstalled=true\ndisabled=1\n",
    ] {
        assert_eq!(Status::parse(bad), None, "{bad:?}");
    }
}

#[test]
fn crlf_blank_lines_and_unknown_keys_are_accepted() {
    let text =
        "bundled_version=2\r\n\r\nregistered=true\r\ninstalled=true\r\nversion=2\r\nfuture=1\r\n";
    let parsed = Status::parse(text).unwrap();
    assert_eq!(parsed.bundled_version, 2);
    assert_eq!(parsed.installed.unwrap().version, Some(2));
}

#[test]
fn installation_fields_without_installed_true_are_ignored() {
    let text = "bundled_version=2\nregistered=false\ninstalled=false\nendpoint=x\n";
    assert_eq!(Status::parse(text).unwrap().installed, None);
}

#[test]
fn present_means_a_record_or_a_registered_class() {
    assert!(!status(false, None).present());
    assert!(
        status(true, None).present(),
        "an orphan registration still needs uninstall"
    );
    assert!(status(false, Some(installed(Some(3)))).present());
}

#[test]
fn repair_is_needed_for_a_missing_class_or_an_older_dll() {
    assert!(
        !status(false, None).needs_repair(),
        "nothing installed: install, not repair"
    );
    assert!(!status(true, Some(installed(Some(3)))).needs_repair());
    assert!(
        !status(true, Some(installed(Some(4)))).needs_repair(),
        "a newer DLL stays"
    );
    assert!(status(true, Some(installed(Some(2)))).needs_repair());
    assert!(status(true, Some(installed(None))).needs_repair());
    assert!(status(false, Some(installed(Some(3)))).needs_repair());
}

fn value() -> impl Strategy<Value = Option<String>> {
    proptest::option::of("[^\r\n]{0,40}".prop_map(|s| s.trim().to_owned()))
}

fn any_status() -> impl Strategy<Value = Status> {
    let record = (
        proptest::option::of(any::<u32>()),
        value(),
        value(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(version, endpoint, dll, disabled, backup)| Installed {
            version,
            endpoint,
            dll,
            disabled,
            backup,
        });
    (any::<u32>(), any::<bool>(), proptest::option::of(record)).prop_map(
        |(bundled_version, registered, installed)| Status {
            bundled_version,
            registered,
            installed,
        },
    )
}

proptest! {
    #[test]
    fn every_status_reads_back(status in any_status()) {
        prop_assert_eq!(Status::parse(&status.to_text()), Some(status));
    }

    #[test]
    fn any_text_parses_without_panicking(text in "(?s).{0,300}") {
        drop(Status::parse(&text));
    }
}
