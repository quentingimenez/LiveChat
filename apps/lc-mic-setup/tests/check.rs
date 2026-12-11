//! The check after an installation: a microphone is refused only when it was
//! open for the whole wait and no stream of the APO showed up on it; one
//! that could not be opened, or watched, is left unchecked, never refused.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_mic_ring::endpoint_key;
use lc_mic_setup::check::{Check, Watch, WAIT_MS};
use proptest::prelude::*;

const CABLE: &str = "{0.0.1.00000000}.{c1e6646d-4095-4c31-a489-3e94c98176fc}";
const STEAM: &str = "{0.0.1.00000000}.{b561a736-4331-45af-b205-c494dbb59fb1}";

fn watch(ids: &[&str]) -> Watch {
    Watch::new(ids.iter().map(|id| endpoint_key(id)).collect())
}

fn refused() -> Check {
    Check::Refused
}

#[test]
fn a_microphone_read_by_the_apo_runs_and_one_left_unread_for_the_wait_is_refused() {
    let mut watch = watch(&[CABLE, STEAM]);
    watch.opened(0, 1_000);
    watch.opened(1, 1_000);
    watch.readers(1_050, [endpoint_key(CABLE)]);
    assert!(!watch.done(), "Steam still has time");
    watch.readers(1_000 + WAIT_MS, []);
    assert!(!watch.done(), "a whole wait, not a moment less");
    watch.readers(1_001 + WAIT_MS, []);
    assert!(watch.done());
    assert_eq!(watch.finish(), [Check::Runs, refused()]);
}

#[test]
fn each_microphone_has_a_whole_wait_from_its_own_opening() {
    let mut watch = watch(&[CABLE, STEAM]);
    watch.opened(0, 1_000);
    watch.opened(1, 2_500);
    watch.readers(1_001 + WAIT_MS, []);
    assert!(!watch.done());
    watch.readers(2_400 + WAIT_MS, [endpoint_key(STEAM)]);
    assert!(watch.done());
    assert_eq!(watch.finish(), [refused(), Check::Runs]);
}

#[test]
fn a_reader_seen_once_is_enough() {
    let mut watch = watch(&[STEAM]);
    watch.opened(0, 0);
    watch.readers(10, [endpoint_key(STEAM)]);
    watch.readers(10 + 2 * WAIT_MS, []);
    assert_eq!(watch.finish(), [Check::Runs]);
}

#[test]
fn a_reader_seen_before_the_microphone_is_open_counts() {
    // Another application already holds the microphone: its stream runs
    // the APO before ours starts.
    let mut watch = watch(&[STEAM]);
    watch.readers(5, [endpoint_key(STEAM)]);
    assert!(watch.done());
    assert_eq!(watch.finish(), [Check::Runs]);
}

#[test]
fn readers_of_other_microphones_and_unknown_ones_do_not_count() {
    let mut watch = watch(&[STEAM]);
    watch.opened(0, 0);
    watch.readers(1, [0, endpoint_key(CABLE)]);
    watch.readers(1 + WAIT_MS, []);
    assert_eq!(watch.finish(), [refused()]);
}

#[test]
fn a_microphone_not_opened_is_unchecked_not_refused() {
    let mut watch = watch(&[CABLE, STEAM]);
    watch.skip(0, "unplugged");
    watch.open_failed(1, "E_ACCESSDENIED");
    assert!(watch.done());
    let checks = watch.finish();
    assert!(
        matches!(&checks[0], Check::Unchecked(why) if why.contains("unplugged")),
        "{checks:?}"
    );
    assert!(
        matches!(&checks[1], Check::Unchecked(why) if why.contains("E_ACCESSDENIED")),
        "{checks:?}"
    );
}

#[test]
fn a_section_closed_to_the_helper_leaves_the_silent_microphones_unchecked() {
    let mut watch = watch(&[CABLE, STEAM]);
    watch.opened(0, 0);
    watch.opened(1, 0);
    watch.readers(1, [endpoint_key(CABLE)]);
    watch.section_failed("access denied");
    watch.readers(1 + WAIT_MS, []);
    let checks = watch.finish();
    assert_eq!(checks[0], Check::Runs, "what was seen stays seen");
    assert!(
        matches!(&checks[1], Check::Unchecked(why) if why.contains("access denied")),
        "{checks:?}"
    );
}

#[test]
fn finishing_early_leaves_the_undecided_unchecked() {
    let mut watch = watch(&[CABLE, STEAM]);
    watch.opened(0, 0);
    assert!(!watch.done());
    let checks = watch.finish();
    assert!(
        checks
            .iter()
            .all(|check| matches!(check, Check::Unchecked(_))),
        "{checks:?}"
    );
}

#[test]
fn a_decided_microphone_stays_decided() {
    let mut watch = watch(&[STEAM]);
    watch.opened(0, 0);
    watch.readers(1, [endpoint_key(STEAM)]);
    watch.open_failed(0, "late failure");
    watch.skip(0, "late skip");
    watch.section_failed("late");
    assert_eq!(watch.finish(), [Check::Runs]);
}

#[test]
fn indexes_out_of_range_are_ignored() {
    let mut watch = watch(&[STEAM]);
    watch.opened(3, 0);
    watch.open_failed(4, "x");
    watch.skip(5, "y");
    assert!(!watch.done());
    assert_eq!(watch.finish().len(), 1);
}

#[test]
fn nothing_to_watch_is_done_at_once() {
    let watch = Watch::new(Vec::new());
    assert!(watch.done());
    assert!(watch.finish().is_empty());
}

proptest! {
    /// Whatever happens, one answer per microphone; a microphone runs only
    /// once a reader of it was seen, and is refused only after a poll that
    /// came a whole wait after its opening with no reader of it seen yet.
    #[test]
    fn refusals_need_a_whole_silent_wait(
        steps in proptest::collection::vec((0u8..5, 0usize..3, 0u64..2_000), 0..40),
    ) {
        let ids = [CABLE, STEAM, "{0.0.1.00000000}.{aaaaaaaa-1111-2222-3333-444444444444}"];
        let keys: Vec<u64> = ids.iter().map(|id| endpoint_key(id)).collect();
        let mut watch = Watch::new(keys.clone());
        let mut opened_at: [Option<u64>; 3] = [None; 3];
        let mut seen = [false; 3];
        let mut could_refuse = [false; 3];
        let mut now = 0u64;
        for (kind, index, step) in steps {
            now += step;
            match kind {
                0 => {
                    opened_at[index].get_or_insert(now);
                    watch.opened(index, now);
                }
                1 | 2 => {
                    let live: Vec<u64> = if kind == 1 {
                        seen[index] = true;
                        vec![keys[index]]
                    } else {
                        Vec::new()
                    };
                    for mic in 0..3 {
                        if !seen[mic] && opened_at[mic].is_some_and(|at| now > at + WAIT_MS) {
                            could_refuse[mic] = true;
                        }
                    }
                    watch.readers(now, live);
                }
                3 => watch.open_failed(index, "failed"),
                _ => watch.skip(index, "skipped"),
            }
        }
        let checks = watch.finish();
        prop_assert_eq!(checks.len(), 3);
        for (index, check) in checks.iter().enumerate() {
            match check {
                Check::Refused => prop_assert!(could_refuse[index]),
                Check::Runs => prop_assert!(seen[index]),
                Check::Unchecked(_) => {}
            }
        }
    }
}
