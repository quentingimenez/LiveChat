//! Producer side, run by the overlay: one producer per section, which
//! feeds every live reader its own ring at the reader's sample rate.

use crate::layout::{View, LEASE_CLAIMING, MAX_RATE, MAX_READERS, MIN_RATE, STATE_PLAYING};
use crate::reader::{sanitize_gain, sanitize_sample};
use crate::sync::Ordering;

/// A live reader, as [`beat`] found it: the producer feeds slot `index`
/// at `rate` for as long as `lease` holds it. `endpoint` is the
/// [`crate::endpoint_key`] of its microphone (0: unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveSlot {
    pub index: usize,
    pub lease: u64,
    pub rate: u32,
    pub endpoint: u64,
}

/// The live readers of one beat, by slot.
pub type LiveSlots = [Option<LiveSlot>; MAX_READERS];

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

/// Beats (the readers mix the rings and mute the voice only while the
/// producer beats) and lists the readers [`live_readers`] lists.
pub fn beat(view: &View<'_>, now_ms: u64) -> LiveSlots {
    // 0 means "never beaten": a producer always beats with at least 1.
    view.header
        .producer_heartbeat_ms
        .store(now_ms.max(1), Ordering::Release);
    live_readers(view, now_ms)
}

/// The readers that beat within `READER_TIMEOUT_MS` of `now_ms` at a
/// supported rate, without beating: the overlay looks at which microphones
/// the APO runs on with it. A reader still claiming its slot is not listed
/// yet: a listed reader is listed with its own rate and microphone.
pub fn live_readers(view: &View<'_>, now_ms: u64) -> LiveSlots {
    let h = view.header;
    let mut live = [None; MAX_READERS];
    for ((index, slot), out) in h.readers.iter().enumerate().zip(live.iter_mut()) {
        if !slot.is_live(&now_ms) {
            continue;
        }
        let lease = slot.lease.load(Ordering::Acquire);
        let rate = slot.rate.load(Ordering::Relaxed);
        if lease != 0 && lease & LEASE_CLAIMING == 0 && (MIN_RATE..=MAX_RATE).contains(&rate) {
            let endpoint = slot.endpoint.load(Ordering::Relaxed);
            *out = Some(LiveSlot {
                index,
                lease,
                rate,
                endpoint,
            });
        }
    }
    live
}

/// While `playing`, tops `slot`'s ring up to `target` samples ahead of its
/// reader with `next()` (at most half the ring, so the reader's unread
/// samples are never overwritten) and returns how many it wrote.
/// `playing == false` lets the samples already queued play out, and missing
/// samples then are not underruns.
///
/// Nothing is written for a reader that no longer holds the slot, and nothing
/// is published once another reader claims it, even during this call: the
/// claim moves the write position and the playing word under it. Samples
/// made for the former reader never reach the new one, nor does its
/// "playing".
pub fn produce(
    view: &View<'_>,
    slot: LiveSlot,
    target: u64,
    playing: bool,
    mut next: impl FnMut() -> f32,
) -> u64 {
    let Some(shared) = view.slot(slot.index) else {
        return 0;
    };
    let held = || shared.lease.load(Ordering::Acquire) == slot.lease;
    if !held() {
        return 0;
    }
    if !playing {
        shared.playing.fetch_and(!STATE_PLAYING, Ordering::Release);
        return 0;
    }
    let word = shared.playing.load(Ordering::Acquire);
    let ring = view.ring(slot.index);
    let len = ring.len() as u64;
    let read = shared.read_pos.load(Ordering::Acquire);
    let write = shared.write_pos.load(Ordering::Relaxed);
    let queued = write.saturating_sub(read);
    let room = target.min(len / 2).saturating_sub(queued);
    let mut pos = write;
    for _ in 0..room {
        if let Some(cell) = pos.checked_rem(len).and_then(|i| ring.get(i as usize)) {
            cell.store(sanitize_sample(next()).to_bits(), Ordering::Relaxed);
        }
        pos = pos.wrapping_add(1);
    }
    // A claim since the positions were read: they are the former reader's.
    if !held() {
        return 0;
    }
    // Samples first, then the position, then the state (see `plan`), each
    // only if no reader claimed the slot since (`Reader::claim` moves both).
    if shared
        .write_pos
        .compare_exchange(write, pos, Ordering::Release, Ordering::Relaxed)
        .is_err()
    {
        return 0;
    }
    match shared.playing.compare_exchange(
        word,
        word | STATE_PLAYING,
        Ordering::Release,
        Ordering::Relaxed,
    ) {
        Ok(_) => room,
        Err(_) => 0,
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

/// Names the microphone the tap carries from the readers' next blocks on:
/// `endpoint` is its [`crate::endpoint_key`]; 0 names none (the first
/// reader keeps the tap then, whatever its microphone).
pub fn set_tap_endpoint(view: &View<'_>, endpoint: u64) {
    view.header.tap_endpoint.store(endpoint, Ordering::Relaxed);
}

/// The microphone the tap carries, as [`set_tap_endpoint`] named it: 0
/// names none (the first reader's then, whatever its microphone).
pub fn tap_endpoint(view: &View<'_>) -> u64 {
    view.header.tap_endpoint.load(Ordering::Relaxed)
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
