//! The push-to-talk key, held for the user while a sound is audible.
//!
//! The key goes down when a sound starts and up [`PttMachine`]'s release
//! delay after the last sound ends (a sound started meanwhile keeps it
//! down, without a second press). A key the user already holds when a
//! sound starts is theirs: it is neither pressed nor released until that
//! sound ends. Turning the option off, or stopping the engine, releases a
//! key the machine pressed.

/// What to do with the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PttAction {
    Press,
    Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    /// The machine pressed the key.
    Held,
    /// The machine pressed the key and releases it at `at`.
    Releasing {
        at: u64,
    },
    /// The user held the key when the sound started.
    Borrowed,
}

/// State of the push-to-talk key.
#[derive(Debug, Clone)]
pub struct PttMachine {
    release_delay_ms: u64,
    state: State,
}

impl PttMachine {
    /// `release_delay_ms`: how long the key stays down after the last sound.
    pub fn new(release_delay_ms: u64) -> PttMachine {
        PttMachine {
            release_delay_ms,
            state: State::Idle,
        }
    }

    pub fn set_release_delay(&mut self, release_delay_ms: u64) {
        self.release_delay_ms = release_delay_ms;
    }

    /// One step: `audible` is the mixer's state, `enabled` the option,
    /// `user_holds_key` whether the key is down already (read only before a
    /// press: once pressed, the key reads down because of the machine).
    pub fn update(
        &mut self,
        now_ms: u64,
        audible: bool,
        enabled: bool,
        user_holds_key: bool,
    ) -> Option<PttAction> {
        if !enabled {
            return self.release_now();
        }
        match (self.state, audible) {
            (State::Idle, true) if user_holds_key => {
                self.state = State::Borrowed;
                None
            }
            (State::Idle, true) => {
                self.state = State::Held;
                Some(PttAction::Press)
            }
            (State::Held, false) => {
                self.state = State::Releasing {
                    at: now_ms.saturating_add(self.release_delay_ms),
                };
                None
            }
            (State::Releasing { .. }, true) => {
                self.state = State::Held;
                None
            }
            (State::Releasing { at }, false) if now_ms >= at => {
                self.state = State::Idle;
                Some(PttAction::Release)
            }
            (State::Borrowed, false) => {
                self.state = State::Idle;
                None
            }
            _ => None,
        }
    }

    /// Releases the key if the machine pressed it (engine stopping).
    pub fn release_now(&mut self) -> Option<PttAction> {
        let pressed = self.is_pressed();
        self.state = State::Idle;
        pressed.then_some(PttAction::Release)
    }

    /// The machine holds the key down.
    pub fn is_pressed(&self) -> bool {
        matches!(self.state, State::Held | State::Releasing { .. })
    }
}
