//! Sound selection: random without repetition, next and previous.
//!
//! Protects: no candidate gives no sound, one candidate always gives it;
//! scopes keep their own bags; the same seed draws the same sounds; every
//! sound opens a bag as often as the others; a new
//! bag never starts with the sound that ended the last one; next and
//! previous follow the order and wrap, and start at an end when the last
//! sound is unknown. (The cycle properties are in `properties.rs`.)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_audio::select::{next, previous, Selector};

fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn no_candidate_no_sound_one_candidate_always_it() {
    let mut selector = Selector::new(7);
    assert_eq!(selector.random(None, &[]), None);
    let one = ids(&["a"]);
    for _ in 0..5 {
        assert_eq!(selector.random(None, &one).as_deref(), Some("a"));
    }
}

#[test]
fn the_same_seed_draws_the_same_sounds() {
    let sounds = ids(&["a", "b", "c", "d", "e", "f"]);
    let draw = |seed| {
        let mut selector = Selector::new(seed);
        (0..18)
            .map(|_| selector.random(None, &sounds).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(draw(42), draw(42));
    assert_ne!(draw(42), draw(43), "another seed, another order");
}

#[test]
fn every_sound_comes_first_as_often() {
    // A fair shuffle: over many seeds, each of three sounds opens the first
    // bag about a third of the time (a shuffle that always moves every
    // sound would never open with some of them).
    let sounds = ids(&["a", "b", "c"]);
    let mut firsts = [0u32; 3];
    for seed in 0..600 {
        let first = Selector::new(seed).random(None, &sounds).unwrap();
        let index = sounds.iter().position(|sound| *sound == first).unwrap();
        firsts[index] += 1;
    }
    assert!(
        firsts.iter().all(|&count| (150..=250).contains(&count)),
        "{firsts:?}"
    );
}

#[test]
fn scopes_keep_their_own_bags() {
    let all = ids(&["a", "b", "c", "x", "y"]);
    let category = ids(&["x", "y"]);
    let mut selector = Selector::new(3);
    let first = selector.random(Some("cat"), &category).unwrap();
    for _ in 0..3 {
        selector.random(None, &all);
    }
    let second = selector.random(Some("cat"), &category).unwrap();
    assert_ne!(first, second, "the category's bag went on where it was");
    let mut seen = vec![first, second];
    seen.sort();
    assert_eq!(seen, category);
}

#[test]
fn a_new_bag_does_not_start_with_the_last_sound() {
    let sounds = ids(&["a", "b"]);
    for seed in 0..200 {
        let mut selector = Selector::new(seed);
        let mut last = selector.random(None, &sounds).unwrap();
        for _ in 0..9 {
            let drawn = selector.random(None, &sounds).unwrap();
            assert_ne!(drawn, last, "seed {seed}");
            last = drawn;
        }
    }
}

#[test]
fn next_and_previous_follow_the_order_and_wrap() {
    let order = ids(&["a", "b", "c"]);
    assert_eq!(next(&order, Some("a")).as_deref(), Some("b"));
    assert_eq!(next(&order, Some("c")).as_deref(), Some("a"));
    assert_eq!(previous(&order, Some("b")).as_deref(), Some("a"));
    assert_eq!(previous(&order, Some("a")).as_deref(), Some("c"));
    assert_eq!(next(&order, None).as_deref(), Some("a"));
    assert_eq!(previous(&order, None).as_deref(), Some("c"));
    assert_eq!(next(&order, Some("gone")).as_deref(), Some("a"));
    assert_eq!(previous(&order, Some("gone")).as_deref(), Some("c"));
    assert_eq!(next(&[], Some("a")), None);
    assert_eq!(previous(&[], None), None);
    let one = ids(&["a"]);
    assert_eq!(next(&one, Some("a")).as_deref(), Some("a"));
    assert_eq!(previous(&one, Some("a")).as_deref(), Some("a"));
}
