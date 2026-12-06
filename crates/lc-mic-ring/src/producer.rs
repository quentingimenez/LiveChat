//! Producer side, run by the overlay: one producer per section.

use crate::layout::{View, MAX_RATE, MIN_RATE, STATE_IDLE, STATE_PLAYING};
use crate::reader::{sanitize_gain, sanitize_sample};
use crate::sync::Ordering;

/// Result of one `produce` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Produced {
    /// Samples written this call.
    pub written: u64,
    /// Sample rate the ring runs at (the lowest live slot's), if any reader.
    pub rate: Option<u32>,
    /// Live readers.
    pub readers: u32,
}

/// Result of one `read_tap` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TapRead {
    /// Position to pass to the next call.
    pub next: u64,
    /// Samples overwritten before they could be read.
    pub lost: u64,
    /// Sample rate of the tap (its owner's).
    pub rate: u32,
}

/// Beats, picks the ring's sample rate, and while `playing` tops the ring up
/// to `target` samples ahead of the lead reader with `next()` (at most half
/// the ring, so the lead reader's unread samples are never overwritten).
///
/// The ring follows the lowest live slot's sample rate: the caller resamples
/// to `Produced::rate`. Readers at another rate pass their microphone. With
/// no live reader nothing is written. `playing == false` lets the samples
/// already queued play out, and missing samples then are not underruns.
pub fn produce(
    view: &View<'_>,
    now_ms: u64,
    target: u64,
    playing: bool,
    mut next: impl FnMut() -> f32,
) -> Produced {
    let h = view.header;
    // 0 means "never beaten": a producer always beats with at least 1.
    h.producer_heartbeat_ms
        .store(now_ms.max(1), Ordering::Release);
    let live = || h.readers.iter().filter(|slot| slot.is_live(now_ms));
    let readers = u32::try_from(live().count()).unwrap_or(u32::MAX);
    let rate = live()
        .map(|slot| slot.rate.load(Ordering::Relaxed))
        .find(|rate| (MIN_RATE..=MAX_RATE).contains(rate));
    let Some(rate) = rate else {
        h.producer_state.store(STATE_IDLE, Ordering::Release);
        return Produced {
            written: 0,
            rate: None,
            readers,
        };
    };
    h.ring_rate.store(rate, Ordering::Release);
    if !playing {
        h.producer_state.store(STATE_IDLE, Ordering::Release);
        return Produced {
            written: 0,
            rate: Some(rate),
            readers,
        };
    }
    let lead = live()
        .filter(|slot| slot.rate.load(Ordering::Relaxed) == rate)
        .map(|slot| slot.read_pos.load(Ordering::Acquire))
        .max()
        .unwrap_or(0);
    let write = h.write_pos.load(Ordering::Relaxed);
    let len = view.ring.len() as u64;
    let queued = write.saturating_sub(lead);
    let room = target.min(len / 2).saturating_sub(queued);
    let mut pos = write;
    for _ in 0..room {
        if let Some(cell) = pos.checked_rem(len).and_then(|i| view.ring.get(i as usize)) {
            cell.store(sanitize_sample(next()).to_bits(), Ordering::Relaxed);
        }
        pos = pos.wrapping_add(1);
    }
    // Samples first, then the position, then the state (see `plan`).
    h.write_pos.store(pos, Ordering::Release);
    h.producer_state.store(STATE_PLAYING, Ordering::Release);
    Produced {
        written: room,
        rate: Some(rate),
        readers,
    }
}

/// Mutes or unmutes the voice ("mute my voice during a sound"). Honoured
/// only while the producer beats: a dead producer never keeps it muted.
pub fn set_voice_muted(view: &View<'_>, muted: bool) {
    view.header
        .voice_muted
        .store(u32::from(muted), Ordering::Relaxed);
}

/// Gain applied to the ring samples (sanitised to `0..=MAX_GAIN`).
pub fn set_gain(view: &View<'_>, gain: f32) {
    view.header
        .gain_bits
        .store(sanitize_gain(gain).to_bits(), Ordering::Relaxed);
}

/// Appends the clean-microphone samples written since `from` to `out` (at
/// most one tap ring) and returns the position to continue from. A position
/// from the future (hostile, or a reset section) restarts at the current one.
pub fn read_tap(view: &View<'_>, from: u64, out: &mut Vec<f32>) -> TapRead {
    let h = view.header;
    let write = h.tap_write_pos.load(Ordering::Acquire);
    let rate = h.tap_rate.load(Ordering::Relaxed);
    let len = view.tap.len() as u64;
    // A position from the future has nothing pending: it moves to `write`.
    let pending = write.saturating_sub(from);
    let lost = pending.saturating_sub(len);
    let start = from.saturating_add(lost);
    out.reserve(usize::try_from(pending.min(len)).unwrap_or(0));
    for pos in start..write {
        if let Some(cell) = pos.checked_rem(len).and_then(|i| view.tap.get(i as usize)) {
            out.push(sanitize_sample(f32::from_bits(
                cell.load(Ordering::Relaxed),
            )));
        }
    }
    TapRead {
        next: write,
        lost,
        rate,
    }
}
