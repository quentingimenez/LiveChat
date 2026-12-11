//! The command line and exit codes shared with the overlay: what the overlay
//! builds must parse back to the same command, malformed endpoint IDs and
//! SIDs never reach the registry, and every exit code maps to one outcome.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_mic_setup::cli::{parse_args, parse_endpoint, Command, Exit, MAX_ENDPOINTS};
use proptest::prelude::*;

const ENDPOINT: &str = "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}";
const SID: &str = "S-1-5-21-1004336348-1177238915-682003330-1001";

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn a_capture_endpoint_id_gives_its_lower_case_guid() {
    let id = parse_endpoint(ENDPOINT).unwrap();
    assert_eq!(id.id, ENDPOINT);
    assert_eq!(id.guid, "{6e0a2d4c-1b7f-4a39-9c2e-5d8b7f1a0c33}");
}

#[test]
fn other_ids_are_refused() {
    for bad in [
        "",
        "{0.0.0.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}",
        "{0.0.1.00000000}.6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33",
        "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C3}",
        "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C333}",
        "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E5D8B7F1A0C33}",
        "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C3G}",
        "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}x",
        "{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}\\..\\x",
        "{0.0.1.00000000}.",
        "{0.0.1",
        "é{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}",
    ] {
        assert_eq!(parse_endpoint(bad), None, "{bad}");
    }
}

#[test]
fn install_needs_a_capture_endpoint_and_a_sid() {
    let ok = parse_args(&args(&["install", "--endpoint", ENDPOINT, "--sid", SID])).unwrap();
    assert_eq!(
        ok,
        Command::Install {
            endpoints: vec![parse_endpoint(ENDPOINT).unwrap()],
            sid: SID.to_owned()
        }
    );
    // Either order.
    assert_eq!(
        parse_args(&args(&["install", "--sid", SID, "--endpoint", ENDPOINT])).unwrap(),
        ok
    );
    for bad in [
        args(&["install"]),
        args(&["install", "--endpoint", ENDPOINT]),
        args(&["install", "--sid", SID]),
        args(&["install", "--endpoint", ENDPOINT, "--sid"]),
        args(&["install", "--endpoint", "nope", "--sid", SID]),
        args(&[
            "install",
            "--endpoint",
            ENDPOINT,
            "--sid",
            "S-1-5-21-1)(A;;GA;;;WD",
        ]),
        args(&[
            "install",
            "--endpoint",
            ENDPOINT,
            "--sid",
            SID,
            "--sid",
            SID,
        ]),
        args(&[
            "install",
            "--endpoint",
            ENDPOINT,
            "--sid",
            SID,
            "--force",
            "1",
        ]),
    ] {
        assert!(parse_args(&bad).is_err(), "{bad:?}");
    }
}

/// The APO goes on exactly the microphones listed, in their order: the
/// helper leaves every other one.
#[test]
fn install_takes_several_microphones_once_each() {
    let second = "{0.0.1.00000000}.{aaaaaaaa-1111-2222-3333-444444444444}";
    let command = parse_args(&args(&[
        "install",
        "--endpoint",
        second,
        "--sid",
        SID,
        "--endpoint",
        ENDPOINT,
    ]))
    .unwrap();
    assert_eq!(
        command,
        Command::Install {
            endpoints: vec![
                parse_endpoint(second).unwrap(),
                parse_endpoint(ENDPOINT).unwrap()
            ],
            sid: SID.to_owned()
        }
    );
    assert_eq!(parse_args(&command.to_args()).unwrap(), command);
    // The registry key is the GUID in lower case: the same microphone in
    // another case is the same microphone.
    let error = parse_args(&args(&[
        "install",
        "--endpoint",
        ENDPOINT,
        "--endpoint",
        &ENDPOINT.to_ascii_lowercase(),
        "--sid",
        SID,
    ]))
    .unwrap_err();
    assert!(error.contains("twice"), "{error}");
}

#[test]
fn install_refuses_more_microphones_than_a_pc_can_list() {
    let ids: Vec<String> = (0..=MAX_ENDPOINTS)
        .map(|i| format!("{{0.0.1.00000000}}.{{{i:08x}-0000-0000-0000-000000000000}}"))
        .collect();
    let mut line = args(&["install", "--sid", SID]);
    for id in &ids[..MAX_ENDPOINTS] {
        line.extend(args(&["--endpoint", id]));
    }
    match parse_args(&line).unwrap() {
        Command::Install { endpoints, .. } => assert_eq!(endpoints.len(), MAX_ENDPOINTS),
        other => panic!("{other:?}"),
    }
    line.extend(args(&["--endpoint", &ids[MAX_ENDPOINTS]]));
    let error = parse_args(&line).unwrap_err();
    assert!(error.contains("at most"), "{error}");
}

#[test]
fn every_microphone_taken_has_a_reader_slot_in_two_modes() {
    // An application in communications mode beside another in default
    // mode: two APO instances on the same microphone, a reader slot each.
    assert_eq!(MAX_ENDPOINTS, 4, "the settings offer four microphones");
    let slots = std::hint::black_box(lc_mic_ring::MAX_READERS);
    assert!(
        MAX_ENDPOINTS * 2 <= slots,
        "{MAX_ENDPOINTS} microphones, {slots} slots"
    );
}

#[test]
fn the_other_commands_take_no_argument() {
    for (verb, command) in [
        ("uninstall", Command::Uninstall),
        ("repair", Command::Repair),
        ("status", Command::Status),
        ("disable", Command::Disable),
        ("enable", Command::Enable),
    ] {
        assert_eq!(parse_args(&args(&[verb])).unwrap(), command);
        assert!(parse_args(&args(&[verb, "x"])).is_err());
    }
    assert!(parse_args(&[]).is_err());
    assert!(parse_args(&args(&["format-c"])).is_err());
}

#[test]
fn only_status_runs_without_administrator_rights() {
    assert!(!Command::Status.needs_admin());
    for command in [
        Command::Uninstall,
        Command::Repair,
        Command::Disable,
        Command::Enable,
    ] {
        assert!(command.needs_admin());
    }
}

#[test]
fn every_exit_code_is_distinct_and_reads_back() {
    let all = [
        Exit::Ok,
        Exit::Usage,
        Exit::NotElevated,
        Exit::NotInstalled,
        Exit::BadEndpoint,
        Exit::MissingDll,
        Exit::Registry,
        Exit::Files,
        Exit::Services,
        Exit::NotLoaded,
    ];
    let codes: Vec<i32> = all.iter().map(|e| e.code()).collect();
    let mut unique = codes;
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), all.len());
    for exit in all {
        assert_eq!(Exit::from_code(exit.code()), Some(exit));
    }
    assert_eq!(Exit::Ok.code(), 0);
    assert_eq!(Exit::Usage.code(), 2);
    // The overlay reads these numbers from the helper it ships with.
    assert_eq!(Exit::Services.code(), 9);
    assert_eq!(Exit::NotLoaded.code(), 10);
    assert_eq!(
        Exit::from_code(1),
        None,
        "a crash or a refused UAC prompt is not ours"
    );
    assert_eq!(Exit::from_code(-1), None);
}

proptest! {
    #[test]
    fn what_the_overlay_builds_parses_back(
        guids in proptest::collection::btree_set(any::<u128>(), 1..=MAX_ENDPOINTS),
        subs in proptest::collection::vec(any::<u32>(), 1..8),
    ) {
        let endpoints = guids
            .iter()
            .map(|guid| {
                let hex = format!("{guid:032X}");
                let id = format!(
                    "{{0.0.1.00000000}}.{{{}-{}-{}-{}-{}}}",
                    &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]
                );
                parse_endpoint(&id).unwrap()
            })
            .collect();
        let sid = format!("S-1-5-{}", subs.iter().map(u32::to_string).collect::<Vec<_>>().join("-"));
        let command = Command::Install { endpoints, sid };
        prop_assert_eq!(parse_args(&command.to_args()).unwrap(), command);
        for simple in [Command::Uninstall, Command::Repair, Command::Status, Command::Disable, Command::Enable] {
            prop_assert_eq!(parse_args(&simple.to_args()).unwrap(), simple);
        }
    }
}
