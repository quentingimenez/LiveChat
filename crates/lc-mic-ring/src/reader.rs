//! Reader side, run by the APO for every audio block.
//!
//! Runs inside audiodg on the real-time thread: no allocation, no panic, no
//! lock. Every value read from the section is hostile (see `layout`).

use crate::layout::{
    ReaderSlot, View, LEASE_CLAIMING, MAX_CHANNELS, MAX_GAIN, MAX_RATE, MAX_SAMPLE, MIN_RATE,
    PLAYING_CLAIM, PRODUCER_TIMEOUT_MS, RAMP_MS, READER_STALL_MS, READER_TIMEOUT_MS, STATE_PLAYING,
};
use crate::sync::Ordering;

/// What a block did with the microphone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    /// No slot could be held: the microphone passed (sanitised only).
    NoSlot,
    /// No producer has ever beaten: the microphone passed.
    Pass,
    /// The producer stopped beating: the microphone passed.
    Stale,
    /// Mixed with the ring; `injected` frames carried producer samples.
    Mixed { injected: u32 },
}

/// One APO instance's hold on a slot, plus its private ramp state. Lives in
/// the APO instance, never in the section.
#[derive(Debug)]
pub struct Reader {
    slot: usize,
    lease: u32,
    rate: u32,
    channels: u32,
    /// Length of a ramp in frames (at least 1).
    ramp: u32,
    /// Voice gain = `voice / ramp`, an integer so the ramp ends exactly on
    /// 0 and 1 and the unmuted voice stays bit-exact.
    voice: u32,
    /// Current injection gain, ramping towards the header's.
    gain: f32,
}

/// Sample rates and channel counts a reader may claim with.
fn supported(rate: u32, channels: u32) -> bool {
    (MIN_RATE..=MAX_RATE).contains(&rate) && (1..=MAX_CHANNELS).contains(&channels)
}

/// Gain from the section: finite, within `0..=MAX_GAIN`, else 0.
pub(crate) fn sanitize_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(0.0, MAX_GAIN)
    } else {
        0.0
    }
}

/// Sample from the section or the microphone: finite, within ±`MAX_SAMPLE`.
pub(crate) fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-MAX_SAMPLE, MAX_SAMPLE)
    } else {
        0.0
    }
}

/// Microphone sample left as is when finite (bit-exact pass-through),
/// silenced when not.
fn finite_or_zero(sample: f32) -> f32 {
    if sample.is_finite() {
        sample
    } else {
        0.0
    }
}

impl Reader {
    /// Claims a free (or stale) slot for a stream of `rate` Hz and
    /// `channels` channels, lowest index first. `None` when the format is
    /// unsupported or every slot is held by a live reader. The reader starts
    /// two rings ahead of the slot's write position, with the producer idle
    /// there: it never hears what was written for a former reader, even by
    /// a producer still writing for it, nor replays the ring when that
    /// reader, stalled past its timeout, stores its read position late (more
    /// than a ring behind, it is skipped).
    pub fn claim(view: &View<'_>, now_ms: u64, rate: u32, channels: u32) -> Option<Reader> {
        if !supported(rate, channels) {
            return None;
        }
        let h = view.header;
        let mut lease =
            h.next_lease.fetch_add(1, Ordering::Relaxed).wrapping_add(1) & !LEASE_CLAIMING;
        if lease == 0 {
            lease = 1;
        }
        for (index, slot) in h.readers.iter().enumerate() {
            let current = slot.lease.load(Ordering::Acquire);
            // A claim in progress is given `READER_STALL_MS`: its claimer,
            // stalled since it beat, would finish it over a taker's.
            let timeout = if current & LEASE_CLAIMING == 0 {
                READER_TIMEOUT_MS
            } else {
                READER_STALL_MS
            };
            if current != 0 && slot.beat_within(now_ms, timeout) {
                continue;
            }
            // Beat before taking the lease: a racer that sees the new lease
            // (it loads the lease, then the heartbeat) also sees a live slot
            // and cannot take it over in turn. Beating a slot someone else
            // wins is harmless: the winner beats it too. Never back in time
            // (see `ReaderSlot::beat`).
            slot.beat(now_ms);
            if slot
                .lease
                .compare_exchange(
                    current,
                    lease | LEASE_CLAIMING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                slot.rate.store(rate, Ordering::Relaxed);
                slot.channels.store(channels, Ordering::Relaxed);
                for counter in [
                    &slot.process_calls,
                    &slot.frames,
                    &slot.played_frames,
                    &slot.underrun_frames,
                    &slot.stale_frames,
                ] {
                    counter.store(0, Ordering::Relaxed);
                }
                slot.peak_in_bits.store(0, Ordering::Relaxed);
                slot.peak_out_bits.store(0, Ordering::Relaxed);
                // A producer still writing for the former reader publishes
                // nothing from here on: the claim count and the write
                // position both move under it (see `produce`).
                slot.playing.fetch_add(PLAYING_CLAIM, Ordering::AcqRel);
                slot.playing.fetch_and(!STATE_PLAYING, Ordering::AcqRel);
                let ahead = (view.ring(index).len() as u64).wrapping_mul(2);
                let start = slot
                    .write_pos
                    .fetch_add(ahead, Ordering::AcqRel)
                    .wrapping_add(ahead);
                slot.read_pos.store(start, Ordering::Release);
                // The format and the fresh start first, then the lease: a
                // producer that finds the lease (`beat`) finds them too.
                slot.lease.store(lease, Ordering::Release);
                let ramp = (u64::from(rate).saturating_mul(u64::from(RAMP_MS)) / 1000).max(1);
                let ramp = u32::try_from(ramp).unwrap_or(u32::MAX);
                return Some(Reader {
                    slot: index,
                    lease,
                    rate,
                    channels,
                    ramp,
                    voice: ramp,
                    gain: sanitize_gain(f32::from_bits(h.gain_bits.load(Ordering::Relaxed))),
                });
            }
        }
        None
    }

    /// Gives the slot (and the tap, if held) back.
    pub fn release(&self, view: &View<'_>) {
        let Some(slot) = view.slot(self.slot) else {
            return;
        };
        if slot.lease.load(Ordering::Acquire) != self.lease {
            return;
        }
        let me = self.tap_id();
        let _ = view
            .header
            .tap_owner
            .compare_exchange(me, 0, Ordering::AcqRel, Ordering::Acquire);
        let _ = slot
            .lease
            .compare_exchange(self.lease, 0, Ordering::AcqRel, Ordering::Acquire);
    }

    /// True while this reader still holds its slot.
    pub fn owns(&self, view: &View<'_>) -> bool {
        view.slot(self.slot)
            .is_some_and(|slot| slot.lease.load(Ordering::Acquire) == self.lease)
    }

    pub fn slot(&self) -> usize {
        self.slot
    }

    /// Value of `tap_owner` for this reader (slot index + 1).
    fn tap_id(&self) -> u32 {
        u32::try_from(self.slot).map_or(0, |s| s.saturating_add(1))
    }

    /// Takes a slot again after losing it, keeping the ramp state.
    fn reclaim(&mut self, view: &View<'_>, now_ms: u64) -> bool {
        match Reader::claim(view, now_ms, self.rate, self.channels) {
            Some(fresh) => {
                self.slot = fresh.slot;
                self.lease = fresh.lease;
                true
            }
            None => false,
        }
    }

    /// Voice gain of the current ramp position.
    fn voice_gain(&self) -> f32 {
        self.voice as f32 / self.ramp as f32
    }

    /// One frame of the voice ramp towards `muted` (0) or not (1).
    fn step_voice(&mut self, muted: bool) {
        if muted {
            self.voice = self.voice.saturating_sub(1);
        } else if self.voice < self.ramp {
            self.voice = self.voice.saturating_add(1);
        }
    }

    /// One frame of the gain ramp towards `target`: a full-scale change
    /// takes one ramp per unit of gain.
    fn step_gain(&mut self, target: f32) {
        let step = 1.0 / self.ramp as f32;
        let delta = target - self.gain;
        self.gain = if delta.abs() <= step {
            target
        } else {
            self.gain + step.copysign(delta)
        };
    }
}

/// Writes the clean microphone (mono average, before any change) to the
/// tap if this reader owns it, taking it over from a free or stale owner.
fn write_tap(view: &View<'_>, reader: &Reader, now_ms: u64, buf: &[f32], channels: usize) {
    let h = view.header;
    let me = reader.tap_id();
    let owner = h.tap_owner.load(Ordering::Acquire);
    if owner != me {
        let holder = usize::try_from(owner)
            .ok()
            .and_then(|o| o.checked_sub(1))
            .and_then(|i| view.slot(i));
        let takeable = holder.is_none_or(|slot| !slot.is_live(now_ms));
        if !takeable
            || h.tap_owner
                .compare_exchange(owner, me, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }
    }
    h.tap_rate.store(reader.rate, Ordering::Relaxed);
    let len = view.tap.len() as u64;
    let mut pos = h.tap_write_pos.load(Ordering::Relaxed);
    for frame in buf.chunks_exact(channels) {
        let sum: f32 = frame.iter().copied().map(sanitize_sample).sum();
        let mono = sum / channels as f32;
        if let Some(cell) = pos.checked_rem(len).and_then(|i| view.tap.get(i as usize)) {
            cell.store(mono.to_bits(), Ordering::Relaxed);
        }
        pos = pos.wrapping_add(1);
    }
    h.tap_write_pos.store(pos, Ordering::Release);
}

/// Peak of the mono average of the clean microphone.
fn peak_in(buf: &[f32], channels: usize) -> f32 {
    buf.chunks_exact(channels)
        .map(|frame| {
            let sum: f32 = frame.iter().copied().map(sanitize_sample).sum();
            (sum / channels as f32).abs()
        })
        .fold(0.0, f32::max)
}

/// How this block treats the ring, decided once per block.
enum Plan {
    /// No producer samples; `voice_muted` is false.
    Pass(Block),
    /// Mix `available` frames from `read`.
    Mix {
        read: u64,
        available: u64,
        muted: bool,
        gain: f32,
        playing: bool,
    },
}

fn plan(view: &View<'_>, slot: &ReaderSlot, len: u64, now_ms: u64, frames: u64) -> Plan {
    let h = view.header;
    let beat = h.producer_heartbeat_ms.load(Ordering::Acquire);
    if beat == 0 {
        return Plan::Pass(Block::Pass);
    }
    if now_ms.saturating_sub(beat) > PRODUCER_TIMEOUT_MS {
        slot.stale_frames.fetch_add(frames, Ordering::Relaxed);
        return Plan::Pass(Block::Stale);
    }
    // State before position: a producer publishes its samples before it
    // says it is playing, so "playing" never meets an unpublished start.
    let playing = slot.playing.load(Ordering::Acquire) & STATE_PLAYING != 0;
    let write = slot.write_pos.load(Ordering::Acquire);
    let mut read = slot.read_pos.load(Ordering::Relaxed);
    // Ahead of the producer (garbage) or more than a whole ring behind (its
    // samples are overwritten): skip to live, never replay.
    if write.checked_sub(read).is_none_or(|behind| behind > len) {
        read = write;
    }
    Plan::Mix {
        read,
        available: write.saturating_sub(read),
        muted: h.voice_muted.load(Ordering::Relaxed) != 0,
        gain: sanitize_gain(f32::from_bits(h.gain_bits.load(Ordering::Relaxed))),
        playing,
    }
}

/// Processes one block in place. `buf` holds the microphone, interleaved
/// by the channel count the reader claimed with; afterwards it holds what
/// the applications receive.
///
/// The microphone is left bit-exact where nothing is injected and the voice
/// is not ramped; non-finite samples become silence. The voice is muted
/// only while the producer is alive and asks for it, with a `RAMP_MS` ramp
/// either way.
pub fn process_block(view: &View<'_>, reader: &mut Reader, now_ms: u64, buf: &mut [f32]) -> Block {
    let channels = reader.channels as usize;
    if !reader.owns(view) && !reader.reclaim(view, now_ms) {
        reader.voice = reader.ramp;
        for x in buf.iter_mut() {
            *x = finite_or_zero(*x);
        }
        return Block::NoSlot;
    }
    let Some(slot) = view.slot(reader.slot) else {
        return Block::NoSlot;
    };
    let frames = buf.len().checked_div(channels).unwrap_or(0);
    let frames_u64 = frames as u64;
    // Never back in time: a former reader stalled past its timeout would
    // make the slot of the reader that took it over look stale.
    slot.beat(now_ms);
    slot.process_calls.fetch_add(1, Ordering::Relaxed);
    slot.frames.fetch_add(frames_u64, Ordering::Relaxed);
    slot.peak_in_bits
        .store(peak_in(buf, channels).to_bits(), Ordering::Relaxed);
    write_tap(view, reader, now_ms, buf, channels);

    let ring = view.ring(reader.slot);
    let len = ring.len() as u64;
    let (read, available, muted, gain_target, playing, verdict) =
        match plan(view, slot, len, now_ms, frames_u64) {
            Plan::Pass(block) => (0, 0, false, reader.gain, false, block),
            Plan::Mix {
                read,
                available,
                muted,
                gain,
                playing,
            } => (
                read,
                available,
                muted,
                gain,
                playing,
                Block::Mixed { injected: 0 },
            ),
        };
    let injected = available.min(frames_u64);
    let mut peak_out = 0.0f32;
    let mut pos = read;
    for (index, frame) in buf.chunks_exact_mut(channels).enumerate() {
        reader.step_voice(muted);
        reader.step_gain(gain_target);
        let carries = (index as u64) < injected;
        let sample = if carries {
            pos.checked_rem(len)
                .and_then(|i| ring.get(i as usize))
                .map_or(0.0, |cell| {
                    sanitize_sample(f32::from_bits(cell.load(Ordering::Relaxed)))
                })
        } else {
            0.0
        };
        pos = pos.wrapping_add(1);
        let voice = reader.voice_gain();
        let untouched = !carries && reader.voice >= reader.ramp;
        let inject = sample * reader.gain;
        for x in frame.iter_mut() {
            *x = if untouched {
                finite_or_zero(*x)
            } else {
                sanitize_sample(finite_or_zero(*x) * voice + inject)
            };
            peak_out = peak_out.max(x.abs());
        }
    }
    // A partial trailing frame (malformed buffer) passes untouched.
    let tail = frames.saturating_mul(channels);
    for x in buf.iter_mut().skip(tail) {
        *x = finite_or_zero(*x);
    }
    slot.peak_out_bits
        .store(peak_out.to_bits(), Ordering::Relaxed);

    match verdict {
        Block::Mixed { .. } => {
            slot.read_pos
                .store(read.wrapping_add(injected), Ordering::Release);
            slot.played_frames.fetch_add(injected, Ordering::Relaxed);
            if playing {
                slot.underrun_frames
                    .fetch_add(frames_u64.saturating_sub(injected), Ordering::Relaxed);
            }
            Block::Mixed {
                injected: u32::try_from(injected).unwrap_or(u32::MAX),
            }
        }
        other => other,
    }
}
