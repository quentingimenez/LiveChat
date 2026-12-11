//! The `status` output the overlay reads back: it round-trips, a value can
//! never smuggle a key onto another line, and `present` / `needs_repair`
//! drive the uninstaller's prompt and the overlay's « Réparer » button.
//! The progress an elevated command leaves for the board reads back too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_mic_setup::status::{Installed, LastFailure, Phase, Progress, Status};
use proptest::prelude::*;

const ENDPOINT: &str = "{0.0.1.00000000}.{6e0a2d4c-1b7f-4a39-9c2e-5d8b7f1a0c33}";
const HEADSET: &str = "{0.0.1.00000000}.{aaaaaaaa-1111-2222-3333-444444444444}";
/// A microphone Windows applies no effect to.
const STEAM: &str = "{0.0.1.00000000}.{b561a736-4331-45af-b205-c494dbb59fb1}";
const WEBCAM: &str = "{0.0.1.00000000}.{cccccccc-5555-6666-7777-888888888888}";

fn installed(version: Option<u32>) -> Installed {
    Installed {
        version,
        dll: Some(r"C:\Program Files\LiveChat\MicApo\lc_mic_apo-v1-0123456789ab.dll".to_owned()),
        disabled: false,
    }
}

fn status(registered: bool, installed: Option<Installed>) -> Status {
    Status {
        bundled_version: 3,
        registered,
        installed,
        endpoints: Vec::new(),
        unchecked: Vec::new(),
        lost: Vec::new(),
        refused: Vec::new(),
        refused_retry: Vec::new(),
        silent: Vec::new(),
        silent_again: Vec::new(),
        last_failure: None,
    }
}

/// Installed on `endpoints`, registered, up to date.
fn on(endpoints: &[&str]) -> Status {
    Status {
        endpoints: endpoints.iter().map(|e| (*e).to_owned()).collect(),
        ..status(true, Some(installed(Some(3))))
    }
}

#[test]
fn an_installation_reads_back_whole() {
    let full = Status {
        unchecked: vec![ENDPOINT.to_owned()],
        lost: vec![HEADSET.to_owned()],
        refused: vec![STEAM.to_owned()],
        refused_retry: vec![WEBCAM.to_owned()],
        silent: vec![ENDPOINT.to_owned()],
        silent_again: vec![HEADSET.to_owned()],
        ..on(&[ENDPOINT, HEADSET])
    };
    let text = full.to_text();
    assert!(
        text.contains(&format!("endpoint={ENDPOINT}\nendpoint={HEADSET}\n")),
        "one line per microphone, in order: {text}"
    );
    assert_eq!(Status::parse(&text), Some(full));
    let empty = status(false, None);
    assert_eq!(Status::parse(&empty.to_text()), Some(empty));
    let nothing = Status {
        bundled_version: 0,
        ..status(false, None)
    };
    assert_eq!(Status::parse(&nothing.to_text()), Some(nothing));
}

/// The microphones come from the endpoints themselves: one that carries
/// the APO without any installation record (a leftover) is still listed.
#[test]
fn microphones_are_reported_without_an_installation_record() {
    let leftover = Status {
        endpoints: vec![ENDPOINT.to_owned()],
        ..status(false, None)
    };
    let parsed = Status::parse(&leftover.to_text()).unwrap();
    assert_eq!(parsed.endpoints, [ENDPOINT]);
    assert_eq!(parsed.installed, None);
}

/// A microphone Windows ran no effect on after the installation: put back,
/// and reported apart, so the board never shows it as carrying the APO.
#[test]
fn a_refused_microphone_is_reported_apart_from_the_equipped_ones() {
    let with = Status {
        refused: vec![STEAM.to_owned()],
        ..on(&[HEADSET])
    };
    let text = with.to_text();
    assert!(text.contains(&format!("refused={STEAM}\n")), "{text}");
    let parsed = Status::parse(&text).unwrap();
    assert_eq!(parsed.refused, [STEAM]);
    assert_eq!(parsed.endpoints, [HEADSET], "not equipped");
    assert!(parsed.lost.is_empty(), "not lost either");
    assert!(
        !parsed.needs_repair(),
        "a repair would only meet the same refusal"
    );
}

/// P3.3 of the review of 2026-12-11: a microphone refused while Windows
/// gave no driver to tie the refusal to is reported apart from the lasting
/// refusals: the board keeps its box active, and ticking it tries it again.
#[test]
fn a_refusal_without_a_driver_is_reported_to_be_tried_again() {
    let with = Status {
        refused_retry: vec![STEAM.to_owned()],
        ..on(&[HEADSET])
    };
    let text = with.to_text();
    assert!(text.contains(&format!("refused_retry={STEAM}\n")), "{text}");
    let parsed = Status::parse(&text).unwrap();
    assert_eq!(parsed.refused_retry, [STEAM]);
    assert!(parsed.refused.is_empty(), "not a lasting refusal");
    assert_eq!(parsed.endpoints, [HEADSET], "not equipped");
    assert!(!parsed.needs_repair());
}

/// P2-1 of the second review of 2026-12-11: equipped, opened, and no
/// reader of the APO anywhere: reported apart from the unchecked ones, the
/// first time (a repair may help) and again (it did not); still equipped.
#[test]
fn a_silent_microphone_is_reported_apart_from_the_unchecked_ones() {
    let with = Status {
        silent: vec![HEADSET.to_owned()],
        silent_again: vec![ENDPOINT.to_owned()],
        ..on(&[ENDPOINT, HEADSET])
    };
    let text = with.to_text();
    assert!(text.contains(&format!("silent={HEADSET}\n")), "{text}");
    assert!(
        text.contains(&format!("silent_again={ENDPOINT}\n")),
        "{text}"
    );
    let parsed = Status::parse(&text).unwrap();
    assert_eq!(parsed.silent, [HEADSET]);
    assert_eq!(parsed.silent_again, [ENDPOINT]);
    assert!(parsed.unchecked.is_empty());
    assert_eq!(parsed.endpoints, [ENDPOINT, HEADSET]);
    assert!(!parsed.needs_repair());
}

/// Q2 of 2026-12-11: equipped, but never seen running: reported apart,
/// still equipped, and no repair called for.
#[test]
fn an_unchecked_microphone_is_still_equipped() {
    let with = Status {
        unchecked: vec![HEADSET.to_owned()],
        ..on(&[ENDPOINT, HEADSET])
    };
    let text = with.to_text();
    assert!(text.contains(&format!("unchecked={HEADSET}\n")), "{text}");
    let parsed = Status::parse(&text).unwrap();
    assert_eq!(parsed.unchecked, [HEADSET]);
    assert_eq!(parsed.endpoints, [ENDPOINT, HEADSET]);
    assert!(!parsed.needs_repair());
}

#[test]
fn a_line_break_in_a_value_drops_the_value_instead_of_adding_a_key() {
    let mut record = installed(Some(3));
    record.dll = Some("x\rbundled_version=99".to_owned());
    let mut with = status(true, Some(record));
    with.endpoints = vec![format!("{ENDPOINT}\nregistered=false"), HEADSET.to_owned()];
    with.lost = vec!["y\ninstalled=false".to_owned()];
    with.refused = vec!["z\rregistered=false".to_owned()];
    with.refused_retry = vec!["v\rinstalled=false".to_owned()];
    with.silent = vec!["s\ninstalled=false".to_owned()];
    with.silent_again = vec!["t\rinstalled=false".to_owned()];
    with.unchecked = vec!["w\ninstalled=false".to_owned()];
    let parsed = Status::parse(&with.to_text()).unwrap();
    assert!(parsed.registered);
    assert_eq!(parsed.bundled_version, 3);
    assert!(parsed.lost.is_empty());
    assert!(parsed.refused.is_empty());
    assert!(parsed.refused_retry.is_empty());
    assert!(parsed.silent.is_empty() && parsed.silent_again.is_empty());
    assert!(parsed.unchecked.is_empty());
    assert_eq!(parsed.endpoints, [HEADSET], "only the broken one goes");
    assert_eq!(parsed.installed.unwrap().dll, None);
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
    let text = "bundled_version=2\r\n\r\nregistered=true\r\ninstalled=true\r\nversion=2\r\nfuture=1\r\nendpoint=x\r\n";
    let parsed = Status::parse(text).unwrap();
    assert_eq!(parsed.bundled_version, 2);
    assert_eq!(parsed.endpoints, ["x"]);
    assert_eq!(parsed.installed.unwrap().version, Some(2));
}

#[test]
fn record_fields_without_installed_true_are_ignored() {
    let text = "bundled_version=2\nregistered=false\ninstalled=false\nversion=2\ndll=x\n";
    assert_eq!(Status::parse(text).unwrap().installed, None);
}

#[test]
fn present_means_anything_of_ours_on_the_pc() {
    assert!(!status(false, None).present());
    assert!(
        status(true, None).present(),
        "an orphan registration still needs uninstall"
    );
    assert!(status(false, Some(installed(Some(3)))).present());
    let leftover = Status {
        endpoints: vec![ENDPOINT.to_owned()],
        ..status(false, None)
    };
    assert!(
        leftover.present(),
        "a microphone still carrying the APO needs uninstall"
    );
    let backup_only = Status {
        lost: vec![ENDPOINT.to_owned()],
        ..status(false, None)
    };
    assert!(
        backup_only.present(),
        "a backup left in our key needs uninstall"
    );
}

#[test]
fn repair_is_needed_for_a_missing_class_an_older_dll_or_a_lost_microphone() {
    assert!(
        !status(false, None).needs_repair(),
        "nothing installed: install, not repair"
    );
    assert!(!on(&[ENDPOINT]).needs_repair());
    let newer = Status {
        installed: Some(installed(Some(4))),
        ..on(&[ENDPOINT])
    };
    assert!(!newer.needs_repair(), "a newer DLL stays");
    for version in [Some(2), None] {
        let older = Status {
            installed: Some(installed(version)),
            ..on(&[ENDPOINT])
        };
        assert!(older.needs_repair(), "{version:?}");
    }
    let unregistered = Status {
        registered: false,
        ..on(&[ENDPOINT])
    };
    assert!(unregistered.needs_repair());
    // Windows dropped the APO from a microphone it was installed on.
    let lost = Status {
        lost: vec![HEADSET.to_owned()],
        ..on(&[ENDPOINT])
    };
    assert!(lost.needs_repair());
    let leftover = Status {
        endpoints: vec![ENDPOINT.to_owned()],
        lost: vec![HEADSET.to_owned()],
        ..status(true, None)
    };
    assert!(
        !leftover.needs_repair(),
        "without a record there is no user to repair for"
    );
}

const ICACLS: &str = "Files: icacls C:\\ProgramData\\LiveChat /setowner *S-1-5-32-544 /T /Q: \
    2 fichiers correctement traités ; échec du traitement de 1 fichiers";

#[test]
fn the_last_failure_reads_back_with_its_time_and_whole_message() {
    let failure = LastFailure::new(1_765_000_000, ICACLS);
    assert_eq!(
        failure.to_value(),
        format!("1765000000 {ICACLS}"),
        "the registry value"
    );
    assert_eq!(
        LastFailure::from_value(&failure.to_value()),
        Some(failure.clone())
    );
    let mut with = status(false, None);
    with.last_failure = Some(failure);
    let text = with.to_text();
    assert!(
        text.contains(&format!("last_failure=1765000000 {ICACLS}\n")),
        "{text}"
    );
    assert_eq!(Status::parse(&text), Some(with));
}

#[test]
fn a_failure_message_stays_on_one_line() {
    let failure = LastFailure::new(7, "first\r\nregistered=true\nlast");
    assert_eq!(failure.message, "first  registered=true last");
    let mut with = status(false, None);
    with.last_failure = Some(failure.clone());
    let parsed = Status::parse(&with.to_text()).unwrap();
    assert!(!parsed.registered, "no key smuggled onto its own line");
    assert_eq!(parsed.last_failure, Some(failure));
}

#[test]
fn a_malformed_failure_is_refused() {
    for bad in ["", "x message", "-1 message", " message", "12x message"] {
        assert_eq!(LastFailure::from_value(bad), None, "{bad:?}");
    }
    // The status line is trimmed: `12 ` arrives as `12`.
    for empty in ["12", "12 "] {
        assert_eq!(
            LastFailure::from_value(empty),
            Some(LastFailure::new(12, "")),
            "an empty message is still a failure"
        );
    }
    let text = "bundled_version=1\nregistered=false\ninstalled=false\nlast_failure=x y\n";
    assert_eq!(Status::parse(text), None);
}

#[test]
fn a_recorded_failure_alone_is_present_for_the_uninstaller_to_clear_it() {
    let mut with = status(false, None);
    with.last_failure = Some(LastFailure::new(1, "Files: ACL"));
    assert!(with.present());
    assert!(!with.needs_repair());
}

#[test]
fn progress_reads_back_with_the_time_of_its_command() {
    for (phase, name) in [(Phase::Applying, "applying"), (Phase::Checking, "checking")] {
        let progress = Progress {
            at: 1_765_000_000,
            phase,
        };
        assert_eq!(progress.to_value(), format!("1765000000 {name}"));
        assert_eq!(phase.name(), name);
        assert_eq!(Progress::from_value(&progress.to_value()), Some(progress));
    }
}

#[test]
fn a_malformed_progress_is_refused() {
    for bad in [
        "",
        "12",
        "12 ",
        "x applying",
        "-1 applying",
        "12 done",
        "12 Applying",
        "12 applying now",
    ] {
        assert_eq!(Progress::from_value(bad), None, "{bad:?}");
    }
}

fn value() -> impl Strategy<Value = Option<String>> {
    proptest::option::of("[^\r\n]{0,40}".prop_map(|s| s.trim().to_owned()))
}

fn ids() -> impl Strategy<Value = Vec<String>> {
    proptest::collection::vec("[^\r\n]{1,40}".prop_map(|s| s.trim().to_owned()), 0..5)
        .prop_map(|ids| ids.into_iter().filter(|id| !id.is_empty()).collect())
}

fn any_status() -> impl Strategy<Value = Status> {
    let record = (proptest::option::of(any::<u32>()), value(), any::<bool>()).prop_map(
        |(version, dll, disabled)| Installed {
            version,
            dll,
            disabled,
        },
    );
    let failure = (any::<u64>(), "[^\r\n]{0,60}")
        .prop_map(|(at, message)| LastFailure::new(at, message.trim()));
    (
        any::<u32>(),
        any::<bool>(),
        proptest::option::of(record),
        ids(),
        ids(),
        ids(),
        ids(),
        ids(),
        ids(),
        ids(),
        proptest::option::of(failure),
    )
        .prop_map(
            |(
                bundled_version,
                registered,
                installed,
                endpoints,
                unchecked,
                lost,
                refused,
                refused_retry,
                silent,
                silent_again,
                last_failure,
            )| {
                Status {
                    bundled_version,
                    registered,
                    installed,
                    endpoints,
                    unchecked,
                    lost,
                    refused,
                    refused_retry,
                    silent,
                    silent_again,
                    last_failure,
                }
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
        let _ignored = Progress::from_value(&text);
    }

    #[test]
    fn every_progress_reads_back(at in any::<u64>(), checking in any::<bool>()) {
        let phase = if checking { Phase::Checking } else { Phase::Applying };
        let progress = Progress { at, phase };
        prop_assert_eq!(Progress::from_value(&progress.to_value()), Some(progress));
    }
}
