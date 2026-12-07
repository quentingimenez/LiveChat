//! The push-to-talk machine.
//!
//! Protects: one press per burst of sound; the release comes exactly the
//! delay after the last sound; a sound during that delay keeps the key
//! down without a second press; a key the user holds is never pressed nor
//! released; nothing happens while the option is off; turning it off, or
//! stopping, releases a key the machine pressed (and only then).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_audio::ptt::{PttAction, PttMachine};

const DELAY: u64 = 300;

/// Runs the machine every 5 ms from `from` to `to` with a fixed state and
/// returns the actions with their time.
fn run(
    machine: &mut PttMachine,
    from: u64,
    to: u64,
    audible: bool,
    enabled: bool,
    user: bool,
) -> Vec<(u64, PttAction)> {
    (from..to)
        .step_by(5)
        .filter_map(|now| {
            machine
                .update(now, audible, enabled, user)
                .map(|action| (now, action))
        })
        .collect()
}

#[test]
fn one_press_per_burst_and_a_release_after_the_delay() {
    let mut machine = PttMachine::new(DELAY);
    assert!(run(&mut machine, 0, 100, false, true, false).is_empty());
    assert_eq!(
        run(&mut machine, 100, 1000, true, true, false),
        vec![(100, PttAction::Press)]
    );
    assert!(machine.is_pressed());
    assert_eq!(
        run(&mut machine, 1000, 2000, false, true, false),
        vec![(1000 + DELAY, PttAction::Release)]
    );
    assert!(!machine.is_pressed());
}

#[test]
fn a_sound_during_the_delay_keeps_the_key_down() {
    let mut machine = PttMachine::new(DELAY);
    run(&mut machine, 0, 50, true, true, false);
    assert!(run(&mut machine, 50, 250, false, true, false).is_empty());
    assert!(
        run(&mut machine, 250, 400, true, true, false).is_empty(),
        "no second press"
    );
    assert_eq!(
        run(&mut machine, 400, 1000, false, true, false),
        vec![(400 + DELAY, PttAction::Release)]
    );
}

#[test]
fn the_users_own_key_is_left_alone() {
    let mut machine = PttMachine::new(DELAY);
    assert!(run(&mut machine, 0, 500, true, true, true).is_empty());
    assert!(!machine.is_pressed());
    // The user lets go during the sound: still theirs until it ends.
    assert!(run(&mut machine, 500, 800, true, true, false).is_empty());
    assert!(run(&mut machine, 800, 1500, false, true, false).is_empty());
    // The next sound, with the key up, is the machine's.
    assert_eq!(
        run(&mut machine, 1500, 1600, true, true, false),
        vec![(1500, PttAction::Press)]
    );
}

#[test]
fn the_key_reading_down_after_a_press_does_not_matter() {
    let mut machine = PttMachine::new(DELAY);
    assert_eq!(machine.update(0, true, true, false), Some(PttAction::Press));
    // Once pressed, the key reads down because of the machine.
    assert!(run(&mut machine, 5, 500, true, true, true).is_empty());
    assert_eq!(
        run(&mut machine, 500, 1000, false, true, true),
        vec![(500 + DELAY, PttAction::Release)]
    );
}

#[test]
fn nothing_happens_while_the_option_is_off() {
    let mut machine = PttMachine::new(DELAY);
    assert!(run(&mut machine, 0, 1000, true, false, false).is_empty());
    assert!(!machine.is_pressed());
}

#[test]
fn turning_the_option_off_releases_the_key_at_once() {
    let mut machine = PttMachine::new(DELAY);
    run(&mut machine, 0, 100, true, true, false);
    assert_eq!(
        machine.update(100, true, false, false),
        Some(PttAction::Release)
    );
    assert!(!machine.is_pressed());
    assert_eq!(machine.update(105, true, false, false), None);
}

#[test]
fn stopping_releases_only_a_key_the_machine_pressed() {
    let mut machine = PttMachine::new(DELAY);
    assert_eq!(machine.release_now(), None);
    run(&mut machine, 0, 100, true, true, false);
    assert_eq!(machine.release_now(), Some(PttAction::Release));
    assert_eq!(machine.release_now(), None);
    let mut borrowed = PttMachine::new(DELAY);
    run(&mut borrowed, 0, 100, true, true, true);
    assert_eq!(borrowed.release_now(), None);
}

#[test]
fn a_shorter_delay_applies_to_the_next_release() {
    let mut machine = PttMachine::new(DELAY);
    run(&mut machine, 0, 100, true, true, false);
    machine.set_release_delay(50);
    assert_eq!(
        run(&mut machine, 100, 1000, false, true, false),
        vec![(150, PttAction::Release)]
    );
}
