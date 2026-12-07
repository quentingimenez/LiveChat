//! The eight lanes of a replay and who owns them.
//!
//! A1 is the clean microphone and A2 the soundboard, always. A3 to A8 go to
//! applications, one per executable: an application keeps its lane while it
//! runs, stops and starts again. When a seventh application makes sound,
//! the one whose last sound is the oldest gives its lane up, but only once
//! that sound is older than the allocator's `min_idle`: a lane is cleared
//! when it changes hands, and what it held must have left every replay.
//! Until then the newcomer gets no lane, so seven applications sounding at
//! once never wipe each other's lanes in turn.

/// Lanes left for applications (A3 to A8).
pub const APP_LANES: usize = crate::MAX_LANES - 2;

/// One lane of a replay; `Lane::MIC` is A1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lane(u8);

impl Lane {
    /// A1: the clean microphone.
    pub const MIC: Lane = Lane(0);
    /// A2: the soundboard mix.
    pub const SOUNDBOARD: Lane = Lane(1);

    /// The lane at `index` (0 is A1), if there is one.
    pub fn from_index(index: usize) -> Option<Lane> {
        u8::try_from(index)
            .ok()
            .filter(|_| index < crate::MAX_LANES)
            .map(Lane)
    }

    /// 0 for A1, 7 for A8.
    pub fn index(self) -> usize {
        usize::from(self.0)
    }

    /// "A1" to "A8", as the editor names its audio lanes.
    pub fn name(self) -> String {
        format!("A{}", self.index() + 1)
    }

    /// The `slot`-th application lane (0 is A3).
    fn app(slot: usize) -> Lane {
        Lane::from_index(slot.saturating_add(2)).unwrap_or(Lane::SOUNDBOARD)
    }
}

/// What [`LaneAllocator::assign`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Assigned {
    /// The application already had this lane.
    Kept(Lane),
    /// A free lane, now the application's.
    Taken(Lane),
    /// The lane of `previous`, the least recently active application,
    /// now the application's: its samples must be cleared.
    Evicted { lane: Lane, previous: String },
    /// Every lane belongs to an application heard within `min_idle`: none
    /// for this one yet.
    Full,
}

impl Assigned {
    /// The application's lane, if it got one.
    pub fn lane(&self) -> Option<Lane> {
        match self {
            Assigned::Kept(lane) | Assigned::Taken(lane) => Some(*lane),
            Assigned::Evicted { lane, .. } => Some(*lane),
            Assigned::Full => None,
        }
    }
}

#[derive(Debug, Clone)]
struct Owner {
    key: String,
    last_active: u64,
}

/// Owners of the application lanes. Keys are executables (their full path,
/// compared without case).
#[derive(Debug, Clone)]
pub struct LaneAllocator {
    apps: [Option<Owner>; APP_LANES],
    /// How long an application must have been quiet before its lane goes
    /// to another, in the unit of `now`.
    min_idle: u64,
}

impl LaneAllocator {
    /// An allocator whose lanes change hands only after `min_idle` of
    /// quiet, in the unit of the times given to [`LaneAllocator::assign`].
    pub fn new(min_idle: u64) -> LaneAllocator {
        LaneAllocator {
            apps: Default::default(),
            min_idle,
        }
    }

    /// The lane of the application `key`, which made sound at `now` (any
    /// monotonic clock): its own, else a free one, else the lane of the
    /// application whose last sound is the oldest if that is at least
    /// `min_idle` old, else none.
    pub fn assign(&mut self, key: &str, now: u64) -> Assigned {
        if let Some(slot) = self.slot_of(key) {
            self.touch(key, now);
            return Assigned::Kept(Lane::app(slot));
        }
        let owner = Owner {
            key: key.to_owned(),
            last_active: now,
        };
        if let Some(slot) = self.apps.iter().position(Option::is_none) {
            if let Some(free) = self.apps.get_mut(slot) {
                *free = Some(owner);
            }
            return Assigned::Taken(Lane::app(slot));
        }
        // Every lane is taken: the oldest activity loses (the lowest lane on
        // a tie, `min_by_key` keeping the first), if it is old enough.
        let (slot, last_active) = self
            .apps
            .iter()
            .enumerate()
            .map(|(slot, owner)| (slot, owner.as_ref().map_or(0, |owner| owner.last_active)))
            .min_by_key(|(_, last_active)| *last_active)
            .unwrap_or((0, 0));
        if now.saturating_sub(last_active) < self.min_idle {
            return Assigned::Full;
        }
        let previous = self
            .apps
            .get_mut(slot)
            .and_then(|taken| taken.replace(owner))
            .map(|owner| owner.key)
            .unwrap_or_default();
        Assigned::Evicted {
            lane: Lane::app(slot),
            previous,
        }
    }

    /// Notes that the application `key` made sound at `now`; nothing if it
    /// has no lane.
    pub fn touch(&mut self, key: &str, now: u64) {
        if let Some(owner) = self
            .slot_of(key)
            .and_then(|slot| self.apps.get_mut(slot))
            .and_then(Option::as_mut)
        {
            owner.last_active = now;
        }
    }

    /// The lane of the application `key`, if it has one.
    pub fn lane_of(&self, key: &str) -> Option<Lane> {
        self.slot_of(key).map(Lane::app)
    }

    /// The application owning `lane` (as first given to `assign`).
    pub fn owner(&self, lane: Lane) -> Option<&str> {
        let slot = lane.index().checked_sub(2)?;
        self.apps
            .get(slot)?
            .as_ref()
            .map(|owner| owner.key.as_str())
    }

    /// Frees every application lane.
    pub fn clear(&mut self) {
        self.apps = Default::default();
    }

    fn slot_of(&self, key: &str) -> Option<usize> {
        self.apps.iter().position(|owner| {
            owner
                .as_ref()
                .is_some_and(|owner| same_executable(&owner.key, key))
        })
    }
}

/// Windows paths compare without case.
fn same_executable(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use proptest::prelude::*;

    use super::*;

    fn lane(index: usize) -> Lane {
        Lane::from_index(index).unwrap()
    }

    #[test]
    fn lanes_are_named_like_the_editor_names_them() {
        assert_eq!(Lane::MIC.name(), "A1");
        assert_eq!(Lane::SOUNDBOARD.name(), "A2");
        assert_eq!(lane(7).name(), "A8");
        assert_eq!(Lane::from_index(8), None);
        assert_eq!(Lane::from_index(usize::MAX), None);
    }

    #[test]
    fn applications_take_a3_to_a8_in_order() {
        let mut lanes = LaneAllocator::new(0);
        for (slot, key) in ["a", "b", "c", "d", "e", "f"].iter().enumerate() {
            assert_eq!(
                lanes.assign(key, slot as u64),
                Assigned::Taken(lane(slot + 2))
            );
        }
        assert_eq!(lanes.owner(lane(2)), Some("a"));
        assert_eq!(lanes.owner(lane(7)), Some("f"));
        assert_eq!(lanes.owner(Lane::MIC), None);
        assert_eq!(lanes.owner(Lane::SOUNDBOARD), None);
    }

    #[test]
    fn an_application_keeps_its_lane() {
        let mut lanes = LaneAllocator::new(0);
        lanes.assign("discord.exe", 1);
        lanes.assign("game.exe", 2);
        assert_eq!(lanes.assign("discord.exe", 3), Assigned::Kept(lane(2)));
        assert_eq!(lanes.lane_of("game.exe"), Some(lane(3)));
        assert_eq!(lanes.lane_of("other.exe"), None);
    }

    #[test]
    fn executables_compare_without_case() {
        let mut lanes = LaneAllocator::new(0);
        lanes.assign(r"C:\Games\Game.EXE", 1);
        assert_eq!(
            lanes.assign(r"c:\games\game.exe", 2),
            Assigned::Kept(lane(2))
        );
        assert_eq!(lanes.lane_of(r"C:\GAMES\GAME.exe"), Some(lane(2)));
        assert_eq!(lanes.owner(lane(2)), Some(r"C:\Games\Game.EXE"));
    }

    #[test]
    fn the_least_recently_active_application_gives_its_lane_up() {
        let mut lanes = LaneAllocator::new(0);
        for (slot, key) in ["a", "b", "c", "d", "e", "f"].iter().enumerate() {
            lanes.assign(key, 10 + slot as u64);
        }
        // "a" made sound again: "b" is now the oldest.
        lanes.touch("a", 50);
        assert_eq!(
            lanes.assign("g", 60),
            Assigned::Evicted {
                lane: lane(3),
                previous: "b".to_owned()
            }
        );
        assert_eq!(lanes.lane_of("b"), None);
        assert_eq!(lanes.lane_of("g"), Some(lane(3)));
        // Then "c" (16 > 12 > ... after "b").
        assert_eq!(lanes.assign("h", 61).lane(), Some(lane(4)));
    }

    #[test]
    fn keeping_a_lane_counts_as_activity() {
        let mut lanes = LaneAllocator::new(0);
        for (slot, key) in ["a", "b", "c", "d", "e", "f"].iter().enumerate() {
            lanes.assign(key, slot as u64);
        }
        lanes.assign("a", 100);
        assert_eq!(lanes.assign("g", 101).lane(), Some(lane(3)));
    }

    #[test]
    fn a_tie_frees_the_lowest_lane() {
        let mut lanes = LaneAllocator::new(0);
        for key in ["a", "b", "c", "d", "e", "f"] {
            lanes.assign(key, 5);
        }
        assert_eq!(
            lanes.assign("g", 6),
            Assigned::Evicted {
                lane: lane(2),
                previous: "a".to_owned()
            }
        );
    }

    #[test]
    fn a_lane_changes_hands_only_once_its_owner_was_quiet_long_enough() {
        let mut lanes = LaneAllocator::new(1_000);
        for (slot, key) in ["a", "b", "c", "d", "e", "f"].iter().enumerate() {
            lanes.assign(key, 500 + slot as u64);
        }
        // "a", the quietest, was heard 999 before: it keeps its lane.
        assert_eq!(lanes.assign("g", 1_499), Assigned::Full);
        assert_eq!(lanes.lane_of("g"), None);
        assert_eq!(lanes.owner(lane(2)), Some("a"));
        // Refused, "g" did not touch anyone's activity: at exactly 1 000,
        // "a" gives its lane up.
        assert_eq!(
            lanes.assign("g", 1_500),
            Assigned::Evicted {
                lane: lane(2),
                previous: "a".to_owned()
            }
        );
        // "b" was heard 999 before "h": refused, every other lane kept.
        assert_eq!(lanes.assign("h", 1_500), Assigned::Full);
        assert_eq!(lanes.owner(lane(3)), Some("b"));
        assert_eq!(Assigned::Full.lane(), None);
    }

    #[test]
    fn seven_applications_sounding_together_never_take_turns_on_a_lane() {
        let mut lanes = LaneAllocator::new(1_000);
        let keys = ["a", "b", "c", "d", "e", "f", "g"];
        for now in 0..500u64 {
            for key in keys {
                lanes.assign(key, now);
            }
        }
        for (slot, key) in keys[..6].iter().enumerate() {
            assert_eq!(lanes.lane_of(key), Some(lane(slot + 2)), "{key}");
        }
        assert_eq!(lanes.lane_of("g"), None);
    }

    #[test]
    fn a_clock_going_back_never_frees_a_lane() {
        let mut lanes = LaneAllocator::new(1_000);
        for key in ["a", "b", "c", "d", "e", "f"] {
            lanes.assign(key, 5_000);
        }
        assert_eq!(lanes.assign("g", 10), Assigned::Full);
    }

    #[test]
    fn touching_an_application_without_a_lane_changes_nothing() {
        let mut lanes = LaneAllocator::new(0);
        lanes.touch("ghost.exe", 1);
        assert_eq!(lanes.lane_of("ghost.exe"), None);
        assert_eq!(lanes.assign("a", 2), Assigned::Taken(lane(2)));
    }

    #[test]
    fn clear_frees_every_lane() {
        let mut lanes = LaneAllocator::new(0);
        lanes.assign("a", 1);
        lanes.assign("b", 2);
        lanes.clear();
        assert_eq!(lanes.lane_of("a"), None);
        assert_eq!(lanes.assign("b", 3), Assigned::Taken(lane(2)));
    }

    #[derive(Debug, Clone)]
    enum Op {
        Assign(u8),
        Touch(u8),
    }

    fn ops() -> impl Strategy<Value = Vec<Op>> {
        prop::collection::vec(
            prop_oneof![
                (0u8..10).prop_map(Op::Assign),
                (0u8..10).prop_map(Op::Touch)
            ],
            1..200,
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// Against a model: at most six owners, never two lanes for one
        /// application, a lane only changes hands when every lane is taken,
        /// from the least recently active owner, and only once it was quiet
        /// for `min_idle`.
        #[test]
        fn the_allocator_matches_an_lru_model(ops in ops(), min_idle in 0u64..40) {
            let mut lanes = LaneAllocator::new(min_idle);
            // key -> (lane, last activity)
            let mut model: HashMap<String, (Lane, u64)> = HashMap::new();
            for (now, op) in ops.into_iter().enumerate() {
                let now = now as u64;
                match op {
                    Op::Touch(app) => {
                        let key = format!("app{app}.exe");
                        lanes.touch(&key, now);
                        if let Some(entry) = model.get_mut(&key) {
                            entry.1 = now;
                        }
                    }
                    Op::Assign(app) => {
                        let key = format!("app{app}.exe");
                        let assigned = lanes.assign(&key, now);
                        let taken = assigned.lane();
                        match model.get(&key).copied() {
                            Some((owned, _)) => prop_assert_eq!(assigned, Assigned::Kept(owned)),
                            None if model.len() < APP_LANES => {
                                let used: Vec<Lane> = model.values().map(|(lane, _)| *lane).collect();
                                let free = (2..8).map(lane).find(|lane| !used.contains(lane)).unwrap();
                                prop_assert_eq!(assigned, Assigned::Taken(free));
                            }
                            None => {
                                let (victim, (victim_lane, last)) = model
                                    .iter()
                                    .min_by_key(|(_, (lane, last))| (*last, *lane))
                                    .map(|(key, value)| (key.clone(), *value))
                                    .unwrap();
                                if now - last < min_idle {
                                    prop_assert_eq!(assigned, Assigned::Full);
                                } else {
                                    prop_assert_eq!(
                                        assigned,
                                        Assigned::Evicted { lane: victim_lane, previous: victim.clone() }
                                    );
                                    model.remove(&victim);
                                }
                            }
                        }
                        if let Some(taken) = taken {
                            model.insert(key, (taken, now));
                        }
                    }
                }
                prop_assert!(model.len() <= APP_LANES);
                let owners: BTreeMap<Lane, String> =
                    model.iter().map(|(key, (lane, _))| (*lane, key.clone())).collect();
                prop_assert_eq!(owners.len(), model.len(), "two applications on one lane");
                for index in 0..8 {
                    let lane = lane(index);
                    prop_assert_eq!(lanes.owner(lane), owners.get(&lane).map(String::as_str));
                }
            }
        }
    }
}
