//! The check after an installation: a microphone is refused only when it was
//! open for the whole wait with no stream of the APO on it while the APO is
//! proven to run in the engine; without that proof it is unseen, never
//! refused. One that could not be opened, or watched, that had no slot to
//! show in, or whose reader may be one naming no microphone is left
//! unchecked. A reader counts, for its microphone as for the proof, only
//! once the readers of the engine before the restart are gone. The run
//! around it opens the microphones on threads of their own, with the
//! witnesses (microphones known to run the APO, opened to show it loads,
//! never judged), and never waits for one past its bounds.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use lc_mic_ring::{endpoint_key, MAX_READERS, READER_TIMEOUT_MS};
use lc_mic_setup::check::{
    join_by, run, Check, Held, Opener, Section, Timing, Watch, TIMING, WAIT_MS, WHY_CROWDED,
    WHY_STUCK, WHY_UNNAMED,
};
use proptest::prelude::*;

const CABLE: &str = "{0.0.1.00000000}.{c1e6646d-4095-4c31-a489-3e94c98176fc}";
const STEAM: &str = "{0.0.1.00000000}.{b561a736-4331-45af-b205-c494dbb59fb1}";
const HEADSET: &str = "{0.0.1.00000000}.{aaaaaaaa-1111-2222-3333-444444444444}";

fn watch(ids: &[&str]) -> Watch {
    Watch::new(ids.iter().map(|id| endpoint_key(id)).collect())
}

fn unchecked(why: &str) -> Check {
    Check::Unchecked(why.to_owned())
}

/// The first look a reader of the engine restarted for the check can be
/// told from one of the engine before, the first look being at 0.
const FRESH: u64 = READER_TIMEOUT_MS + 1;

/// A watch of `ids` whose first look at the section was at 0, empty.
fn looked(ids: &[&str]) -> Watch {
    let mut watch = watch(ids);
    watch.readers(0, []);
    watch
}

/// Runs `f`, which must end within `limit`: a test of a bound fails
/// instead of hanging when the bound is gone.
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _sent = done.send(f());
    });
    ended
        .recv_timeout(limit)
        .unwrap_or_else(|_| panic!("did not end within {limit:?}"))
}

#[test]
fn a_microphone_read_by_the_apo_runs_and_one_left_unread_for_the_wait_is_refused() {
    let mut watch = looked(&[CABLE, STEAM]);
    watch.opened(0, 1_000);
    watch.opened(1, 1_000);
    watch.readers(1_050, [endpoint_key(CABLE)]);
    assert!(!watch.done(), "Steam still has time");
    watch.readers(1_000 + WAIT_MS, []);
    assert!(!watch.done(), "a whole wait, not a moment less");
    watch.readers(1_001 + WAIT_MS, []);
    assert!(watch.done());
    assert_eq!(watch.finish(), [Check::Runs, Check::Refused]);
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
    assert_eq!(watch.finish(), [Check::Refused, Check::Runs]);
}

#[test]
fn a_reader_seen_once_is_enough() {
    let mut watch = looked(&[STEAM]);
    watch.opened(0, 0);
    watch.readers(FRESH, [endpoint_key(STEAM)]);
    watch.readers(FRESH + 2 * WAIT_MS, []);
    assert_eq!(watch.finish(), [Check::Runs]);
}

#[test]
fn a_reader_seen_before_the_microphone_is_open_counts() {
    // Another application already holds the microphone: its stream runs
    // the APO before ours starts.
    let mut watch = looked(&[STEAM]);
    watch.readers(FRESH, [endpoint_key(STEAM)]);
    assert!(watch.done());
    assert_eq!(watch.finish(), [Check::Runs]);
}

/// P3.5 of the second review of 2026-12-11: a slot of the engine before
/// the restart still looks live for a reader timeout; one naming the
/// microphone proves nothing of the engine restarted for the check.
#[test]
fn its_own_reader_counts_only_once_the_old_engine_is_gone() {
    for (late, expected) in [(0, Check::Unseen), (1, Check::Runs)] {
        let mut watch = watch(&[STEAM]);
        watch.opened(0, 100);
        watch.readers(100, [endpoint_key(STEAM)]);
        assert!(!watch.done(), "a stale slot decided it");
        watch.readers(100 + READER_TIMEOUT_MS + late, [endpoint_key(STEAM)]);
        watch.readers(101 + WAIT_MS, []);
        assert_eq!(watch.finish(), [expected], "{late} ms past the timeout");
    }
}

/// The defect P1 of the review of 2026-12-11: with no reader anywhere, a
/// silence proves nothing (the APO's DLL may not load), and it must never
/// become a refusal that lasts.
#[test]
fn a_silence_with_no_reader_anywhere_is_unseen_never_refused() {
    let mut watch = watch(&[STEAM]);
    watch.opened(0, 0);
    watch.readers(1, []);
    watch.readers(1 + WAIT_MS, []);
    assert!(watch.done());
    assert_eq!(watch.finish(), [Check::Unseen]);
}

#[test]
fn without_a_section_a_silent_microphone_is_unseen_after_a_whole_wait() {
    let mut watch = watch(&[STEAM]);
    watch.opened(0, 0);
    watch.no_section(WAIT_MS);
    assert!(!watch.done(), "a whole wait, not a moment less");
    watch.no_section(1 + WAIT_MS);
    assert!(watch.done());
    assert_eq!(watch.finish(), [Check::Unseen]);
}

/// A reader of another microphone proves the APO runs, but only once the
/// readers of the engine before the restart are no longer live: one that
/// beat then is not live a whole reader timeout after the first look.
#[test]
fn a_reader_of_another_microphone_proves_the_apo_once_the_old_engine_is_gone() {
    for (late, expected) in [(0, Check::Unseen), (1, Check::Refused)] {
        let mut watch = watch(&[STEAM]);
        watch.opened(0, 100);
        watch.readers(100, [endpoint_key(CABLE)]);
        watch.readers(100 + READER_TIMEOUT_MS + late, [endpoint_key(CABLE)]);
        watch.readers(101 + WAIT_MS, []);
        assert_eq!(watch.finish(), [expected], "{late} ms past the timeout");
    }
}

#[test]
fn readers_of_other_microphones_are_not_its_own() {
    let mut watch = watch(&[STEAM]);
    watch.opened(0, 0);
    watch.readers(1, [endpoint_key(CABLE)]);
    assert!(!watch.done());
    watch.readers(1 + WAIT_MS, [endpoint_key(CABLE)]);
    assert_eq!(watch.finish(), [Check::Refused]);
}

/// P3.8 of the review: with every slot of the section taken, the APO of
/// the silent microphone had none to show in.
#[test]
fn every_slot_taken_leaves_a_silent_microphone_unchecked() {
    for (others, expected) in [
        (MAX_READERS - 2, Check::Refused),
        (MAX_READERS - 1, unchecked(WHY_CROWDED)),
    ] {
        let mut watch = looked(&[CABLE, STEAM]);
        watch.opened(0, 0);
        watch.opened(1, 0);
        // CABLE's reader and `others` more: a slot is free or none is.
        let live =
            std::iter::once(endpoint_key(CABLE)).chain((0..others).map(|i| 1_000 + i as u64));
        watch.readers(FRESH, live);
        watch.readers(1 + WAIT_MS, []);
        assert_eq!(watch.finish(), [Check::Runs, expected], "{others} others");
    }
}

/// A reader naming no microphone (an APO the engine gave no device) may be
/// the silent microphone's.
#[test]
fn a_reader_naming_no_microphone_leaves_a_silent_one_unchecked() {
    let mut watch = looked(&[CABLE, STEAM]);
    watch.opened(0, 0);
    watch.opened(1, 0);
    watch.readers(FRESH, [endpoint_key(CABLE), 0]);
    watch.readers(1 + WAIT_MS, []);
    assert_eq!(watch.finish(), [Check::Runs, unchecked(WHY_UNNAMED)]);
}

#[test]
fn a_microphone_not_opened_is_unchecked_not_refused() {
    let mut watch = watch(&[CABLE, STEAM]);
    watch.skip(0, "unplugged");
    watch.open_failed(1, "E_ACCESSDENIED");
    assert!(watch.done());
    assert_eq!(
        watch.finish(),
        [
            unchecked("unplugged"),
            unchecked("not opened: E_ACCESSDENIED")
        ]
    );
}

#[test]
fn a_section_closed_to_the_helper_leaves_the_silent_microphones_unchecked() {
    let mut watch = looked(&[CABLE, STEAM]);
    watch.opened(0, 0);
    watch.opened(1, 0);
    watch.readers(FRESH, [endpoint_key(CABLE)]);
    watch.section_failed("access denied");
    watch.readers(1 + WAIT_MS, []);
    assert_eq!(
        watch.finish(),
        [Check::Runs, unchecked("section: access denied")],
        "what was seen stays seen"
    );
}

/// P2-b of the review: a microphone whose thread did not end is
/// unchecked, whatever was seen of it.
#[test]
fn a_stuck_microphone_is_unchecked_whatever_was_seen() {
    let mut watch = looked(&[CABLE, STEAM]);
    watch.opened(0, 0);
    watch.readers(FRESH, [endpoint_key(CABLE), endpoint_key(STEAM)]);
    watch.stuck(0);
    watch.stuck(7);
    assert_eq!(watch.finish(), [unchecked(WHY_STUCK), Check::Runs]);
}

#[test]
fn finishing_early_leaves_the_undecided_unchecked() {
    let mut watch = watch(&[CABLE, STEAM]);
    watch.opened(0, 0);
    assert!(!watch.done());
    assert_eq!(
        watch.finish(),
        [
            unchecked("no answer in time"),
            unchecked("no answer in time")
        ]
    );
}

#[test]
fn a_decided_microphone_stays_decided() {
    let mut watch = looked(&[STEAM]);
    watch.opened(0, 0);
    watch.readers(FRESH, [endpoint_key(STEAM)]);
    watch.open_failed(0, "late failure");
    watch.skip(0, "late skip");
    watch.section_failed("late");
    watch.no_section(2 * WAIT_MS);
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

/// Every microphone has its opening time and a whole wait, with a second
/// to spare, before the check gives up.
#[test]
fn the_check_gives_up_after_the_opening_a_wait_and_a_second() {
    assert_eq!(TIMING.give_up, Duration::from_secs(6));
    assert!(TIMING.give_up >= TIMING.open_wait + Duration::from_millis(WAIT_MS) + TIMING.poll);
}

proptest! {
    /// Whatever happens, one answer per microphone; a microphone runs only
    /// once a reader of it was seen a reader timeout past the first look,
    /// and is refused or unseen only after a poll that came a whole wait
    /// after its opening with no such reader of it seen yet: refused when
    /// such a reader of a microphone watched was seen, unseen when none
    /// was.
    #[test]
    fn refusals_need_a_whole_silent_wait_and_a_proof(
        steps in proptest::collection::vec((0u8..5, 0usize..3, 0u64..2_000), 0..40),
    ) {
        let ids = [CABLE, STEAM, HEADSET];
        let keys: Vec<u64> = ids.iter().map(|id| endpoint_key(id)).collect();
        let mut watch = Watch::new(keys.clone());
        let mut opened_at: [Option<u64>; 3] = [None; 3];
        let mut seen = [false; 3];
        let mut could_refuse = [false; 3];
        let mut began: Option<u64> = None;
        let mut now = 0u64;
        for (kind, index, step) in steps {
            now += step;
            match kind {
                0 => {
                    opened_at[index].get_or_insert(now);
                    watch.opened(index, now);
                }
                1 | 2 => {
                    let first = *began.get_or_insert(now);
                    let live: Vec<u64> = if kind == 1 {
                        if now > first + READER_TIMEOUT_MS {
                            seen[index] = true;
                        }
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
        let proof = seen.iter().any(|seen| *seen);
        let checks = watch.finish();
        prop_assert_eq!(checks.len(), 3);
        for (index, check) in checks.iter().enumerate() {
            match check {
                Check::Refused => prop_assert!(could_refuse[index] && proof),
                Check::Unseen => prop_assert!(could_refuse[index] && !proof),
                Check::Runs => prop_assert!(seen[index]),
                Check::Unchecked(_) => {}
            }
        }
    }
}

// ------------------------------------------------------------ the run

/// A gate a fake microphone waits at until the test opens it.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn wait(&self) {
        let (open, turn) = &*self.0;
        let mut open = open.lock().unwrap();
        while !*open {
            open = turn.wait(open).unwrap();
        }
    }

    fn open(&self) {
        let (open, turn) = &*self.0;
        *open.lock().unwrap() = true;
        turn.notify_all();
    }
}

/// How a fake microphone behaves.
#[derive(Clone, Default)]
struct Behaviour {
    /// Windows runs the APO on it while it is held.
    runs: bool,
    /// Opening fails this many times first.
    fails: usize,
    /// Opening always fails.
    never_opens: bool,
    /// Opening waits at this gate.
    open_gate: Option<Gate>,
    /// Throwing its packets away waits at this gate.
    drain_gate: Option<Gate>,
}

/// One fake microphone's counters.
#[derive(Default)]
struct Counts {
    opens: AtomicUsize,
    drains: AtomicUsize,
    held: AtomicBool,
}

/// The microphones of a fake PC, by ID.
#[derive(Clone, Default)]
struct Pc {
    mics: Arc<HashMap<String, (Behaviour, Arc<Counts>)>>,
}

impl Pc {
    fn new(mics: &[(&str, Behaviour)]) -> Pc {
        Pc {
            mics: Arc::new(
                mics.iter()
                    .map(|(id, behaviour)| ((*id).to_owned(), (behaviour.clone(), Arc::default())))
                    .collect(),
            ),
        }
    }

    fn counts(&self, id: &str) -> &Counts {
        &self.mics[id].1
    }

    fn opener(&self) -> Opener<Mic> {
        let pc = self.clone();
        Arc::new(move |id: &str| {
            let (behaviour, counts) = pc.mics.get(id).ok_or("no such microphone")?;
            let tries = counts.opens.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &behaviour.open_gate {
                gate.wait();
            }
            if behaviour.never_opens || tries < behaviour.fails {
                return Err("busy".to_owned());
            }
            counts.held.store(true, Ordering::SeqCst);
            Ok(Mic {
                counts: Arc::clone(counts),
                gate: behaviour.drain_gate.clone(),
            })
        })
    }

    /// The section: a live reader for each held microphone the APO runs on.
    fn readers(&self) -> Section {
        Section::Readers(
            self.mics
                .iter()
                .filter(|(_, (behaviour, counts))| {
                    behaviour.runs && counts.held.load(Ordering::SeqCst)
                })
                .map(|(id, _)| endpoint_key(id))
                .collect(),
        )
    }

    fn listed(&self) -> Result<Vec<(String, bool)>, String> {
        Ok(self.mics.keys().map(|id| (id.clone(), true)).collect())
    }
}

struct Mic {
    counts: Arc<Counts>,
    gate: Option<Gate>,
}

impl Held for Mic {
    fn drain(&mut self) {
        if let Some(gate) = &self.gate {
            gate.wait();
        }
        self.counts.drains.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        self.counts.held.store(false, Ordering::SeqCst);
    }
}

/// Short steps: the run takes milliseconds.
const FAST: Timing = Timing {
    open_wait: Duration::from_millis(300),
    open_retry: Duration::from_millis(5),
    poll: Duration::from_millis(2),
    drain: Duration::from_millis(1),
    give_up: Duration::from_secs(3),
    join_wait: Duration::from_millis(300),
};

/// The ring's clock, a hundred times faster than time: a whole wait in
/// 30 ms.
fn clock() -> impl Fn() -> u64 {
    let start = Instant::now();
    move || 10_000 + start.elapsed().as_millis() as u64 * 100
}

fn ids(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// How long a test of a bound waits for the run before failing.
const LIMIT: Duration = Duration::from_secs(10);

/// Runs the check of `checked` on `pc`, its section read from the held
/// microphones: the answers and how long it took.
fn check_on(pc: &Pc, checked: &[&str], timing: &Timing) -> (Vec<Check>, Duration) {
    check_with(pc, checked, &[], timing)
}

/// The same with the `witnesses` opened beside them.
fn check_with(
    pc: &Pc,
    checked: &[&str],
    witnesses: &[&str],
    timing: &Timing,
) -> (Vec<Check>, Duration) {
    let started = Instant::now();
    let pc_read = pc.clone();
    let checks = run(
        &ids(checked),
        &ids(witnesses),
        pc.listed(),
        &pc.opener(),
        &mut |_| pc_read.readers(),
        &clock(),
        timing,
    );
    (checks, started.elapsed())
}

#[test]
fn a_microphone_the_apo_runs_on_while_held_runs_and_is_closed_once_checked() {
    let pc = Pc::new(&[(
        CABLE,
        Behaviour {
            runs: true,
            ..Behaviour::default()
        },
    )]);
    let (checks, took) = check_on(&pc, &[CABLE], &FAST);
    assert_eq!(checks, [Check::Runs]);
    assert!(took < Duration::from_secs(1), "done once decided: {took:?}");
    assert!(!pc.counts(CABLE).held.load(Ordering::SeqCst), "closed");
}

#[test]
fn a_microphone_the_apo_never_runs_on_is_refused_beside_one_it_runs_on() {
    let pc = Pc::new(&[
        (
            CABLE,
            Behaviour {
                runs: true,
                ..Behaviour::default()
            },
        ),
        (STEAM, Behaviour::default()),
    ]);
    let (checks, _) = check_on(&pc, &[CABLE, STEAM], &FAST);
    assert_eq!(checks, [Check::Runs, Check::Refused]);
    assert!(
        pc.counts(STEAM).drains.load(Ordering::SeqCst) > 0,
        "held, its packets thrown away, for the whole wait"
    );
}

#[test]
fn without_a_section_the_silent_microphones_are_unseen() {
    let pc = Pc::new(&[(STEAM, Behaviour::default())]);
    let checks = run(
        &ids(&[STEAM]),
        &[],
        pc.listed(),
        &pc.opener(),
        &mut |_| Section::Missing,
        &clock(),
        &FAST,
    );
    assert_eq!(checks, [Check::Unseen]);
}

#[test]
fn an_unreadable_section_leaves_the_microphones_unchecked() {
    let pc = Pc::new(&[(STEAM, Behaviour::default())]);
    let checks = run(
        &ids(&[STEAM]),
        &[],
        pc.listed(),
        &pc.opener(),
        &mut |_| Section::Unreadable("Incompatible".to_owned()),
        &clock(),
        &FAST,
    );
    assert_eq!(checks, [unchecked("section: Incompatible")]);
}

#[test]
fn microphones_not_listed_or_not_active_are_not_opened() {
    let pc = Pc::new(&[(CABLE, Behaviour::default()), (STEAM, Behaviour::default())]);
    let checks = run(
        &ids(&[CABLE, STEAM]),
        &[],
        Ok(vec![(CABLE.to_uppercase(), false)]),
        &pc.opener(),
        &mut |_| pc.readers(),
        &clock(),
        &FAST,
    );
    assert_eq!(
        checks,
        [
            unchecked("not active in Windows"),
            unchecked("not listed by Windows")
        ]
    );
    let unlisted = run(
        &ids(&[CABLE]),
        &ids(&[STEAM]),
        Err("E_FAIL".to_owned()),
        &pc.opener(),
        &mut |_| pc.readers(),
        &clock(),
        &FAST,
    );
    assert_eq!(unlisted, [unchecked("microphones not listed: E_FAIL")]);
    assert_eq!(pc.counts(CABLE).opens.load(Ordering::SeqCst), 0);
    assert_eq!(pc.counts(STEAM).opens.load(Ordering::SeqCst), 0);
}

/// The engine has just restarted: a microphone may refuse to open for a
/// moment.
#[test]
fn a_microphone_that_opens_late_is_tried_again_until_it_opens() {
    let pc = Pc::new(&[(
        CABLE,
        Behaviour {
            runs: true,
            fails: 3,
            ..Behaviour::default()
        },
    )]);
    let (checks, _) = check_on(&pc, &[CABLE], &FAST);
    assert_eq!(checks, [Check::Runs]);
    assert_eq!(pc.counts(CABLE).opens.load(Ordering::SeqCst), 4);
}

#[test]
fn a_microphone_that_never_opens_is_unchecked_after_the_open_wait() {
    let pc = Pc::new(&[(
        CABLE,
        Behaviour {
            never_opens: true,
            ..Behaviour::default()
        },
    )]);
    let mine = pc.clone();
    let (checks, took) = within(LIMIT, move || check_on(&mine, &[CABLE], &FAST));
    assert_eq!(checks, [unchecked("not opened: busy")]);
    assert!(took >= FAST.open_wait, "{took:?}");
    assert!(pc.counts(CABLE).opens.load(Ordering::SeqCst) > 2);
}

/// Once the watch gives up, a microphone still trying to open stops at its
/// next failure: its thread ends, nothing is left behind.
#[test]
fn giving_up_stops_the_attempts_to_open() {
    let pc = Pc::new(&[(
        CABLE,
        Behaviour {
            never_opens: true,
            ..Behaviour::default()
        },
    )]);
    let timing = Timing {
        open_wait: Duration::from_secs(60),
        give_up: Duration::from_millis(100),
        ..FAST
    };
    let (checks, took) = within(LIMIT, move || check_on(&pc, &[CABLE], &timing));
    assert_eq!(checks, [unchecked("no answer in time")], "not left behind");
    assert!(took < Duration::from_secs(2), "{took:?}");
}

/// P2-b of the review: the check never waits for a microphone's thread
/// past its bound; that microphone is unchecked, the others keep their
/// answer.
#[test]
fn a_thread_stuck_in_its_stream_is_left_behind_its_microphone_unchecked() {
    let gate = Gate::default();
    let pc = Pc::new(&[
        (
            CABLE,
            Behaviour {
                runs: true,
                drain_gate: Some(gate.clone()),
                ..Behaviour::default()
            },
        ),
        (
            STEAM,
            Behaviour {
                runs: true,
                ..Behaviour::default()
            },
        ),
    ]);
    let (checks, took) = within(LIMIT, move || check_on(&pc, &[CABLE, STEAM], &FAST));
    gate.open();
    assert_eq!(checks, [unchecked(WHY_STUCK), Check::Runs]);
    assert!(took < FAST.join_wait + Duration::from_secs(1), "{took:?}");
}

#[test]
fn a_thread_stuck_opening_is_left_behind_once_the_watch_gives_up() {
    let gate = Gate::default();
    let pc = Pc::new(&[(
        CABLE,
        Behaviour {
            open_gate: Some(gate.clone()),
            ..Behaviour::default()
        },
    )]);
    let timing = Timing {
        give_up: Duration::from_millis(100),
        ..FAST
    };
    let (checks, took) = within(LIMIT, move || check_on(&pc, &[CABLE], &timing));
    gate.open();
    assert_eq!(checks, [unchecked(WHY_STUCK)]);
    assert!(
        took < timing.give_up + timing.join_wait + Duration::from_secs(1),
        "{took:?}"
    );
}

#[test]
fn join_by_joins_the_threads_that_end_and_leaves_the_others() {
    let gate = Gate::default();
    let blocked = gate.clone();
    let threads = vec![
        (3, std::thread::spawn(|| {})),
        (5, std::thread::spawn(move || blocked.wait())),
        (
            8,
            std::thread::spawn(|| std::thread::sleep(Duration::from_millis(20))),
        ),
    ];
    let started = Instant::now();
    let stuck = within(LIMIT, move || join_by(threads, Duration::from_millis(200)));
    let took = started.elapsed();
    gate.open();
    assert_eq!(stuck, [5]);
    assert!(took >= Duration::from_millis(200), "{took:?}");
    assert!(took < Duration::from_secs(2), "{took:?}");
}

/// P2-1 of the second review of 2026-12-11: with no application on an
/// equipped microphone, a lone silent one proves nothing. A witness (a
/// microphone the APO was seen running on, opened beside it, never
/// judged) shows the APO loads in the engine restarted for the check.
#[test]
fn a_witness_the_apo_runs_on_proves_it_loads_and_a_silent_microphone_is_refused() {
    let pc = Pc::new(&[
        (
            HEADSET,
            Behaviour {
                runs: true,
                ..Behaviour::default()
            },
        ),
        (STEAM, Behaviour::default()),
    ]);
    let (alone, _) = check_on(&pc, &[STEAM], &FAST);
    assert_eq!(alone, [Check::Unseen], "without a witness");
    assert_eq!(pc.counts(HEADSET).opens.load(Ordering::SeqCst), 0);
    let (witnessed, _) = check_with(&pc, &[STEAM], &[HEADSET], &FAST);
    assert_eq!(witnessed, [Check::Refused], "the witness has no answer");
    assert_eq!(pc.counts(HEADSET).opens.load(Ordering::SeqCst), 1);
    assert!(!pc.counts(HEADSET).held.load(Ordering::SeqCst), "closed");
}

/// A witness Windows does not list as active is not opened, and the run
/// never waits for a witness: it ends once the microphones checked are
/// decided.
#[test]
fn a_witness_is_opened_only_when_active_and_never_waited_for() {
    let pc = Pc::new(&[
        (
            HEADSET,
            Behaviour {
                runs: true,
                ..Behaviour::default()
            },
        ),
        (
            CABLE,
            Behaviour {
                never_opens: true,
                ..Behaviour::default()
            },
        ),
        (
            STEAM,
            Behaviour {
                runs: true,
                ..Behaviour::default()
            },
        ),
    ]);
    let timing = Timing {
        open_wait: Duration::from_secs(60),
        ..FAST
    };
    let mine = pc.clone();
    let (checks, took) = within(LIMIT, move || {
        let started = Instant::now();
        let checks = run(
            &ids(&[STEAM]),
            &ids(&[HEADSET, CABLE]),
            Ok(vec![
                (STEAM.to_owned(), true),
                (HEADSET.to_owned(), false),
                (CABLE.to_owned(), true),
            ]),
            &mine.opener(),
            &mut |_| mine.readers(),
            &clock(),
            &timing,
        );
        (checks, started.elapsed())
    });
    assert_eq!(checks, [Check::Runs]);
    assert_eq!(
        pc.counts(HEADSET).opens.load(Ordering::SeqCst),
        0,
        "inactive"
    );
    assert!(pc.counts(CABLE).opens.load(Ordering::SeqCst) > 0);
    assert!(
        took < Duration::from_secs(2),
        "waited for a witness: {took:?}"
    );
}
