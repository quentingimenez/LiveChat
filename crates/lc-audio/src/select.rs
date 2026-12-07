//! Which sound plays next: random without repetition, next and previous.
//!
//! [`Selector::random`] draws from a shuffled bag per scope (the whole
//! soundboard, or one category): every sound of the scope plays once
//! before any plays again, and a new bag never starts with the sound that
//! ended the previous one. A bag whose sounds changed (a sound added or
//! removed) is refilled. [`next`] and [`previous`] walk the soundboard's
//! order from the last sound played, and wrap around.

use std::collections::{BTreeSet, HashMap};

/// A scope's bag: the sounds it was filled from, those left, the last one
/// drawn.
#[derive(Debug, Clone, Default)]
struct Bag {
    members: BTreeSet<String>,
    left: Vec<String>,
    last: Option<String>,
}

/// Random sounds without repetition, one bag per scope.
#[derive(Debug, Clone)]
pub struct Selector {
    state: u64,
    bags: HashMap<Option<String>, Bag>,
}

impl Selector {
    /// `seed` makes the draws reproducible (the overlay seeds it from the
    /// clock).
    pub fn new(seed: u64) -> Selector {
        Selector {
            state: seed,
            bags: HashMap::new(),
        }
    }

    /// SplitMix64.
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `0..bound` (`bound > 0`).
    fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }

    /// A sound of `candidates` for `scope` (`None`: the whole soundboard).
    /// `None` when there is none.
    pub fn random(&mut self, scope: Option<&str>, candidates: &[String]) -> Option<String> {
        let members: BTreeSet<String> = candidates.iter().cloned().collect();
        if members.is_empty() {
            return None;
        }
        let key = scope.map(str::to_owned);
        let mut bag = self.bags.remove(&key).unwrap_or_default();
        if bag.members != members {
            bag.members = members;
            bag.left.clear();
        }
        if bag.left.is_empty() {
            // Fisher–Yates over the sounds in a stable order; drawn from the
            // end, so the sound that would come first is the last element.
            let mut fresh: Vec<String> = bag.members.iter().cloned().collect();
            for i in (1..fresh.len()).rev() {
                let j = self.below(i + 1);
                fresh.swap(i, j);
            }
            if fresh.len() > 1 && fresh.last() == bag.last.as_ref() {
                let j = self.below(fresh.len() - 1);
                let end = fresh.len() - 1;
                fresh.swap(j, end);
            }
            bag.left = fresh;
        }
        let drawn = bag.left.pop();
        bag.last.clone_from(&drawn);
        self.bags.insert(key, bag);
        drawn
    }
}

/// The sound after `current` in `order`, wrapping around; the first one
/// when `current` is unknown or `None`.
pub fn next(order: &[String], current: Option<&str>) -> Option<String> {
    let at = current.and_then(|current| order.iter().position(|id| id == current));
    let index = match at {
        Some(at) => (at + 1) % order.len(),
        None => 0,
    };
    order.get(index).cloned()
}

/// The sound before `current` in `order`, wrapping around; the last one
/// when `current` is unknown or `None`.
pub fn previous(order: &[String], current: Option<&str>) -> Option<String> {
    let at = current.and_then(|current| order.iter().position(|id| id == current));
    let index = match at {
        Some(0) | None => order.len().checked_sub(1)?,
        Some(at) => at - 1,
    };
    order.get(index).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_generator_is_splitmix64() {
        // The reference outputs of SplitMix64 seeded with 0.
        let mut selector = Selector::new(0);
        let drawn = [
            selector.next_u64(),
            selector.next_u64(),
            selector.next_u64(),
        ];
        assert_eq!(
            drawn,
            [
                0xE220_A839_7B1D_CDAF,
                0x6E78_9E6A_A1B9_65F4,
                0x06C4_5D18_8009_454F
            ]
        );
    }
}
