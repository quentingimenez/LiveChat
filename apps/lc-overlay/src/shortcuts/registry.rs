//! Brings the operating system's registrations to a [`plan`].
//!
//! The registry remembers what it registered, so each apply only unregisters
//! what left or lost and registers what is new: a key combination is never
//! registered twice, and one that stays is not touched.

use super::plan::{plan, Action, Conflict, Key, Plan, Reason, Source, Wanted};
use crate::config::MediaBindings;

/// The operating system's global shortcuts (a fake one in the tests).
pub trait Registrar {
    fn register(&mut self, accelerator: &str) -> Result<(), String>;
    fn unregister(&mut self, accelerator: &str);
}

/// What the shell registered, and what it could not.
#[derive(Debug, Default)]
pub struct Registry {
    /// Entries of the last apply, for a rollback.
    desired: Vec<Wanted>,
    /// Registered entries, one per key combination.
    active: Vec<Wanted>,
    conflicts: Vec<Conflict>,
}

impl Registry {
    /// Registers the winners of `desired`; every other entry ends up in
    /// [`Registry::conflicts`].
    pub fn apply(&mut self, os: &mut impl Registrar, desired: Vec<Wanted>) {
        let Plan {
            register,
            mut conflicts,
        } = plan(&desired);
        let winners: Vec<Key> = register
            .iter()
            .map(|entry| Key::of(&entry.accelerator))
            .collect();
        // Unregister first, so a combination can move between entries.
        let mut held = Vec::new();
        for old in std::mem::take(&mut self.active) {
            let key = Key::of(&old.accelerator);
            if winners.contains(&key) {
                held.push(key);
            } else {
                os.unregister(&old.accelerator);
            }
        }
        for entry in register {
            if held.contains(&Key::of(&entry.accelerator)) {
                self.active.push(entry);
                continue;
            }
            match os.register(&entry.accelerator) {
                Ok(()) => self.active.push(entry),
                Err(error) => {
                    tracing::warn!(
                        accelerator = %entry.accelerator,
                        %error,
                        "raccourci global refusé par le système"
                    );
                    conflicts.push(Conflict {
                        wanted: entry,
                        reason: Reason::OsRefused,
                        winner: None,
                    });
                }
            }
        }
        conflicts.sort_by_key(|conflict| conflict.wanted.source);
        self.conflicts = conflicts;
        self.desired = desired;
    }

    /// Like [`Registry::apply`], but if an entry `must` selects is not
    /// registered, the previous entries are applied again and the failures
    /// are returned.
    pub fn apply_strict(
        &mut self,
        os: &mut impl Registrar,
        desired: Vec<Wanted>,
        must: impl Fn(&Wanted) -> bool,
    ) -> Result<(), Vec<Conflict>> {
        let previous = self.desired.clone();
        self.apply(os, desired);
        let failures: Vec<Conflict> = self
            .conflicts
            .iter()
            .filter(|conflict| must(&conflict.wanted))
            .cloned()
            .collect();
        if failures.is_empty() {
            return Ok(());
        }
        self.apply(os, previous);
        Err(failures)
    }

    /// Unregisters everything.
    pub fn clear(&mut self, os: &mut impl Registrar) {
        for entry in std::mem::take(&mut self.active) {
            os.unregister(&entry.accelerator);
        }
        self.desired.clear();
        self.conflicts.clear();
    }

    /// The action of the registered entry with this key combination.
    pub fn action_for(&self, key: &Key) -> Option<Action> {
        self.active
            .iter()
            .find(|entry| Key::of(&entry.accelerator) == *key)
            .map(|entry| entry.action.clone())
    }

    pub fn active(&self) -> &[Wanted] {
        &self.active
    }

    pub fn desired(&self) -> &[Wanted] {
        &self.desired
    }

    pub fn conflicts(&self) -> &[Conflict] {
        &self.conflicts
    }

    /// The registered media bindings, accelerator to board item.
    pub fn media_bindings(&self) -> MediaBindings {
        self.active
            .iter()
            .filter(|entry| entry.source == Source::MediaBinding)
            .filter_map(|entry| {
                let item_id = entry.item_id.clone()?;
                Some((entry.accelerator.clone(), item_id))
            })
            .collect()
    }
}
