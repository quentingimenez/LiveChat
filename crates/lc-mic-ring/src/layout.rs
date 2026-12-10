//! `#[repr(C)]` layout of the shared section, version 2.
//!
//! The section is `HEADER_BYTES` of header, then one producer ring per
//! reader slot (`MAX_READERS` rings of `RING_SAMPLES` mono `f32`, slot 0
//! first) and the clean-microphone tap ring (`TAP_SAMPLES` mono `f32`),
//! each sample stored as the bits of an `AtomicU32`. A ring per slot lets
//! every reader run at its own sample rate: the producer resamples the
//! sound for each one, and the APO never filters anything. Only atomics live here, so both processes may touch the same
//! memory concurrently; the one `unsafe` step (turning the mapped view into
//! references) belongs to the Windows crates.
//!
//! Every value read from the section is hostile: another process may write
//! anything at any time. Readers of this layout bound every index, sanitise
//! every sample and gain, and never trust a position.

use std::fmt;

use crate::sync::{AtomicU32, AtomicU64, Ordering};

/// "LCMR", little endian.
pub const MAGIC: u32 = 0x524D_434C;
/// Bump on any change of the layout below (the APO DLL and the overlay ship
/// separately and must refuse a layout they do not know).
pub const LAYOUT_VERSION: u32 = 2;
/// Reader slots: one per APO instance locked for processing (one per
/// processing mode with an MFX, on each microphone that carries it).
pub const MAX_READERS: usize = 8;
/// Bytes reserved for the header; the rings start right after.
pub const HEADER_BYTES: usize = 1024;
/// Mono samples of one slot's producer ring (2.7 s at 48 kHz).
pub const RING_SAMPLES: usize = 1 << 17;
/// Mono samples of the producer rings of every slot together.
pub const RINGS_SAMPLES: usize = MAX_READERS * RING_SAMPLES;
/// Mono samples of the clean-microphone tap ring (5.4 s at 48 kHz).
pub const TAP_SAMPLES: usize = 1 << 18;
/// Byte offset of the producer rings (slot 0's) in the section.
pub const RING_OFFSET: usize = HEADER_BYTES;
/// Byte offset of the tap ring in the section.
pub const TAP_OFFSET: usize = RING_OFFSET + RINGS_SAMPLES * 4;
/// Size of the whole section.
pub const SECTION_BYTES: usize = TAP_OFFSET + TAP_SAMPLES * 4;

/// The producer counts as dead after this long without a heartbeat: the
/// voice then passes untouched (plus one ramp), within 300 ms of a crash.
pub const PRODUCER_TIMEOUT_MS: u64 = 250;
/// A reader slot (or the tap) is free to take over after this long without
/// a heartbeat from its owner.
pub const READER_TIMEOUT_MS: u64 = 1000;
/// How far ahead of a clock a heartbeat (a reader's or the producer's) may
/// be and still be a beat.
///
/// The readers read the clock after the beat they judge, so a beat is
/// never ahead of their clock, however long they stalled. The producer and
/// the diagnostics read it once per tick and only list what they find: a
/// beat written since is ahead of their clock by as long as the tick took.
/// A beat further ahead than this is a value a corrupt or hostile section
/// holds: it is stale (its slot is free to take over, with the tap if the
/// slot owns it; a producer beat of the kind mutes no voice), and whoever
/// beats the slot next dates it back to their own clock. Such a value holds
/// a slot ten seconds at most.
pub const BEAT_AHEAD_MS: u64 = 10_000;
/// Length of the voice and gain ramps.
pub const RAMP_MS: u32 = 10;
/// Formats a reader may claim a slot with.
pub const MIN_RATE: u32 = 8_000;
pub const MAX_RATE: u32 = 384_000;
pub const MAX_CHANNELS: u32 = 32;
/// Bounds of the injection gain and of every sample written by the ring.
pub const MAX_GAIN: f32 = 4.0;
pub const MAX_SAMPLE: f32 = 4.0;

/// Bit 0 of a slot's `playing` word: the producer plays into the slot
/// (missing samples are underruns). The other bits count the slot's
/// claims, so a producer still writing for a former reader cannot set the
/// bit for the new one (see `produce`).
pub(crate) const STATE_PLAYING: u32 = 1;
/// Step of the claim count in the `playing` word.
pub(crate) const PLAYING_CLAIM: u32 = 2;

/// Set in a slot's lease while a new reader fills the slot in: the producer
/// lists the slot only once the lease is the reader's own, and then sees
/// its rate and its fresh start. Nobody takes a claim in progress over: its
/// claimer, however long it stalled, still writes the slot. Only a claim
/// whose claimer is proven dead is freed (`free_dead_claims`).
///
/// A lease is `[pid:32][LEASE_CLAIMING:1][count:31]`: the claimer's process
/// and a count from `next_lease` (never 0), so a claim is freed only as it
/// was seen, and only for its own process's death.
pub(crate) const LEASE_CLAIMING: u64 = 1 << 31;
/// The count bits of a lease.
pub(crate) const LEASE_COUNT: u32 = (1 << 31) - 1;

/// The process that made `lease`.
pub(crate) fn claimer(lease: u64) -> u32 {
    (lease >> 32) as u32
}

/// The ring's clock, in milliseconds: the system's unbiased interrupt time
/// (sleep and hibernation left out), the same in the APO and the overlay.
/// A function reads it anew at each call; a `u64` is a clock stopped at
/// that time.
pub trait Clock {
    fn now_ms(&self) -> u64;
}

impl Clock for u64 {
    fn now_ms(&self) -> u64 {
        *self
    }
}

impl<F: Fn() -> u64> Clock for F {
    fn now_ms(&self) -> u64 {
        self()
    }
}

/// True when `beat` is within `timeout` behind `now_ms` and within
/// `BEAT_AHEAD_MS` ahead of it.
pub(crate) fn fresh(beat: u64, now_ms: u64, timeout: u64) -> bool {
    now_ms.saturating_sub(beat) <= timeout && beat <= now_ms.saturating_add(BEAT_AHEAD_MS)
}

/// The heartbeat a beat at `now_ms` leaves after `beat`: never back in
/// time (a fresher thread beat it), except from beyond `BEAT_AHEAD_MS`.
pub(crate) fn beaten(beat: u64, now_ms: u64) -> u64 {
    if beat > now_ms.saturating_add(BEAT_AHEAD_MS) {
        now_ms
    } else {
        beat.max(now_ms)
    }
}

/// One APO instance's slot. The reader owns every field but `write_pos`
/// and `playing`, which the producer writes for it: how far it wrote the
/// slot's ring, and whether it is playing (`STATE_PLAYING`).
#[repr(C)]
pub struct ReaderSlot {
    pub(crate) lease: AtomicU64,
    pub(crate) rate: AtomicU32,
    pub(crate) channels: AtomicU32,
    pub(crate) peak_in_bits: AtomicU32,
    pub(crate) pad: AtomicU32,
    pub(crate) read_pos: AtomicU64,
    pub(crate) heartbeat_ms: AtomicU64,
    pub(crate) process_calls: AtomicU64,
    pub(crate) frames: AtomicU64,
    pub(crate) played_frames: AtomicU64,
    pub(crate) underrun_frames: AtomicU64,
    pub(crate) stale_frames: AtomicU64,
    pub(crate) write_pos: AtomicU64,
    pub(crate) peak_out_bits: AtomicU32,
    pub(crate) playing: AtomicU32,
}

/// Header of the section.
#[repr(C)]
pub struct Header {
    pub(crate) magic: AtomicU32,
    pub(crate) version: AtomicU32,
    pub(crate) voice_muted: AtomicU32,
    pub(crate) gain_bits: AtomicU32,
    pub(crate) tap_owner: AtomicU32,
    pub(crate) tap_rate: AtomicU32,
    pub(crate) next_lease: AtomicU32,
    pub(crate) pad: AtomicU32,
    pub(crate) producer_heartbeat_ms: AtomicU64,
    pub(crate) tap_write_pos: AtomicU64,
    pub(crate) readers: [ReaderSlot; MAX_READERS],
}

#[cfg(not(loom))]
const _: () = assert!(std::mem::size_of::<Header>() <= HEADER_BYTES);

impl ReaderSlot {
    fn new() -> Self {
        Self {
            lease: AtomicU64::new(0),
            rate: AtomicU32::new(0),
            channels: AtomicU32::new(0),
            peak_in_bits: AtomicU32::new(0),
            pad: AtomicU32::new(0),
            read_pos: AtomicU64::new(0),
            heartbeat_ms: AtomicU64::new(0),
            process_calls: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            played_frames: AtomicU64::new(0),
            underrun_frames: AtomicU64::new(0),
            stale_frames: AtomicU64::new(0),
            write_pos: AtomicU64::new(0),
            peak_out_bits: AtomicU32::new(0),
            playing: AtomicU32::new(0),
        }
    }

    /// Every field in layout order, for `View::fields`.
    fn fields(&self) -> [Field<'_>; 14] {
        [
            Field::U64(&self.lease),
            Field::U32(&self.rate),
            Field::U32(&self.channels),
            Field::U32(&self.peak_in_bits),
            Field::U64(&self.read_pos),
            Field::U64(&self.heartbeat_ms),
            Field::U64(&self.process_calls),
            Field::U64(&self.frames),
            Field::U64(&self.played_frames),
            Field::U64(&self.underrun_frames),
            Field::U64(&self.stale_frames),
            Field::U64(&self.write_pos),
            Field::U32(&self.peak_out_bits),
            Field::U32(&self.playing),
        ]
    }

    /// True when a lease holder beat within `READER_TIMEOUT_MS` of the
    /// clock, read after the heartbeat.
    pub(crate) fn is_live(&self, clock: &impl Clock) -> bool {
        // The lease, then the heartbeat, as `Reader::claim` reads them.
        if self.lease.load(Ordering::Acquire) == 0 {
            return false;
        }
        let beat = self.heartbeat_ms.load(Ordering::Acquire);
        fresh(beat, clock.now_ms(), READER_TIMEOUT_MS)
    }

    /// Beats the slot at the clock, read after the heartbeat, never back in
    /// time (see `beaten`): a fresher thread may have beaten it meanwhile.
    pub(crate) fn beat(&self, clock: &impl Clock) {
        let mut beat = self.heartbeat_ms.load(Ordering::Acquire);
        loop {
            let to = beaten(beat, clock.now_ms());
            if to == beat {
                return;
            }
            match self
                .heartbeat_ms
                .compare_exchange(beat, to, Ordering::Release, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(seen) => beat = seen,
            }
        }
    }
}

impl Header {
    /// An all-zero header, as a fresh section is (magic not set).
    pub fn new() -> Self {
        Self {
            magic: AtomicU32::new(0),
            version: AtomicU32::new(0),
            voice_muted: AtomicU32::new(0),
            gain_bits: AtomicU32::new(0),
            tap_owner: AtomicU32::new(0),
            tap_rate: AtomicU32::new(0),
            next_lease: AtomicU32::new(0),
            pad: AtomicU32::new(0),
            producer_heartbeat_ms: AtomicU64::new(0),
            tap_write_pos: AtomicU64::new(0),
            readers: std::array::from_fn(|_| ReaderSlot::new()),
        }
    }
}

impl Default for Header {
    fn default() -> Self {
        Self::new()
    }
}

/// Names and byte offsets of every header field, slots included (prefixed by
/// nothing: slot fields repeat once per slot). Pinned by a test so that a
/// moved field forces a `LAYOUT_VERSION` bump.
#[cfg(not(loom))]
pub fn header_layout() -> Vec<(&'static str, usize)> {
    use std::mem::{offset_of, size_of};
    let mut out = vec![
        ("magic", offset_of!(Header, magic)),
        ("version", offset_of!(Header, version)),
        ("voice_muted", offset_of!(Header, voice_muted)),
        ("gain_bits", offset_of!(Header, gain_bits)),
        ("tap_owner", offset_of!(Header, tap_owner)),
        ("tap_rate", offset_of!(Header, tap_rate)),
        ("next_lease", offset_of!(Header, next_lease)),
        (
            "producer_heartbeat_ms",
            offset_of!(Header, producer_heartbeat_ms),
        ),
        ("tap_write_pos", offset_of!(Header, tap_write_pos)),
    ];
    let slot = [
        ("lease", offset_of!(ReaderSlot, lease)),
        ("rate", offset_of!(ReaderSlot, rate)),
        ("channels", offset_of!(ReaderSlot, channels)),
        ("peak_in_bits", offset_of!(ReaderSlot, peak_in_bits)),
        ("read_pos", offset_of!(ReaderSlot, read_pos)),
        ("heartbeat_ms", offset_of!(ReaderSlot, heartbeat_ms)),
        ("process_calls", offset_of!(ReaderSlot, process_calls)),
        ("frames", offset_of!(ReaderSlot, frames)),
        ("played_frames", offset_of!(ReaderSlot, played_frames)),
        ("underrun_frames", offset_of!(ReaderSlot, underrun_frames)),
        ("stale_frames", offset_of!(ReaderSlot, stale_frames)),
        ("write_pos", offset_of!(ReaderSlot, write_pos)),
        ("peak_out_bits", offset_of!(ReaderSlot, peak_out_bits)),
        ("playing", offset_of!(ReaderSlot, playing)),
    ];
    let readers = offset_of!(Header, readers);
    for i in 0..MAX_READERS {
        let base = readers.saturating_add(i.saturating_mul(size_of::<ReaderSlot>()));
        out.extend(slot.map(|(name, offset)| (name, base.saturating_add(offset))));
    }
    out
}

/// Size in bytes of the `Header` struct (at most `HEADER_BYTES`).
#[cfg(not(loom))]
pub fn header_size() -> usize {
    std::mem::size_of::<Header>()
}

/// One atomic of the header, for tests and fuzzers that scramble the section
/// as another process could.
#[derive(Clone, Copy)]
pub enum Field<'a> {
    U32(&'a AtomicU32),
    U64(&'a AtomicU64),
}

impl Field<'_> {
    /// Stores `value` (truncated for a 32-bit field).
    pub fn store(&self, value: u64) {
        match self {
            Field::U32(a) => a.store(value as u32, Ordering::Relaxed),
            Field::U64(a) => a.store(value, Ordering::Relaxed),
        }
    }

    pub fn load(&self) -> u64 {
        match self {
            Field::U32(a) => u64::from(a.load(Ordering::Relaxed)),
            Field::U64(a) => a.load(Ordering::Relaxed),
        }
    }
}

/// Why a section cannot be used by this version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    /// Not initialised by an APO (or not this kind of section).
    BadMagic(u32),
    /// Initialised by an APO of another layout version.
    BadVersion(u32),
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutError::BadMagic(m) => write!(f, "mic ring not initialised (magic {m:#010x})"),
            LayoutError::BadVersion(v) => {
                write!(f, "mic ring layout {v}, this build knows {LAYOUT_VERSION}")
            }
        }
    }
}

impl std::error::Error for LayoutError {}

/// Safe view over a mapped section (or an `OwnedRing`).
#[derive(Clone, Copy)]
pub struct View<'a> {
    pub(crate) header: &'a Header,
    pub(crate) rings: &'a [AtomicU32],
    pub(crate) tap: &'a [AtomicU32],
}

impl<'a> View<'a> {
    /// `rings` holds the `MAX_READERS` producer rings one after the other,
    /// `RINGS_SAMPLES` long in a real section; `tap` is `TAP_SAMPLES` long.
    /// Any length works: each ring is `rings.len() / MAX_READERS` long (the
    /// rest is never touched), and an empty ring is never read.
    pub fn new(header: &'a Header, rings: &'a [AtomicU32], tap: &'a [AtomicU32]) -> Self {
        Self { header, rings, tap }
    }

    /// Initialises the section for a new APO process: every field back to
    /// zero, gain 1, voice unmuted, producer idle, then the version and the
    /// magic last. Only the creator of the section (the APO) calls it.
    pub fn reset(&self) {
        let h = self.header;
        h.magic.store(0, Ordering::Release);
        for field in self.fields() {
            field.store(0);
        }
        h.gain_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
        h.version.store(LAYOUT_VERSION, Ordering::Relaxed);
        h.magic.store(MAGIC, Ordering::Release);
    }

    /// Checks that an APO of this layout version initialised the section.
    pub fn check(&self) -> Result<(), LayoutError> {
        let magic = self.header.magic.load(Ordering::Acquire);
        if magic != MAGIC {
            return Err(LayoutError::BadMagic(magic));
        }
        match self.header.version.load(Ordering::Acquire) {
            LAYOUT_VERSION => Ok(()),
            other => Err(LayoutError::BadVersion(other)),
        }
    }

    /// Every atomic of the header in layout order (the order of
    /// `header_layout`), slots included.
    pub fn fields(&self) -> Vec<Field<'a>> {
        let h = self.header;
        let mut out = vec![
            Field::U32(&h.magic),
            Field::U32(&h.version),
            Field::U32(&h.voice_muted),
            Field::U32(&h.gain_bits),
            Field::U32(&h.tap_owner),
            Field::U32(&h.tap_rate),
            Field::U32(&h.next_lease),
            Field::U64(&h.producer_heartbeat_ms),
            Field::U64(&h.tap_write_pos),
        ];
        for slot in &h.readers {
            out.extend(slot.fields());
        }
        out
    }

    /// The producer rings of every slot (mono samples as `f32` bits).
    pub fn rings(&self) -> &'a [AtomicU32] {
        self.rings
    }

    /// Slot `slot`'s producer ring (empty for a slot that does not exist).
    pub fn ring(&self, slot: usize) -> &'a [AtomicU32] {
        if slot >= MAX_READERS {
            return &[];
        }
        let len = self.rings.len() / MAX_READERS;
        let start = slot.saturating_mul(len);
        self.rings
            .get(start..start.saturating_add(len))
            .unwrap_or(&[])
    }

    /// The tap ring (mono samples as `f32` bits).
    pub fn tap(&self) -> &'a [AtomicU32] {
        self.tap
    }

    pub(crate) fn slot(&self, index: usize) -> Option<&'a ReaderSlot> {
        self.header.readers.get(index)
    }
}

/// A section in ordinary memory: for tests, and for the overlay's own tests
/// of its producer on any OS.
pub struct OwnedRing {
    header: Box<Header>,
    rings: Box<[AtomicU32]>,
    tap: Box<[AtomicU32]>,
}

impl OwnedRing {
    /// A zeroed section of the real sizes (not reset: magic unset).
    pub fn new() -> Self {
        Self::with_sizes(RING_SAMPLES, TAP_SAMPLES)
    }

    /// A zeroed section whose slots have rings of `ring_samples` each and
    /// whose tap has `tap_samples` (not reset).
    pub fn with_sizes(ring_samples: usize, tap_samples: usize) -> Self {
        let rings = ring_samples.saturating_mul(MAX_READERS);
        Self {
            header: Box::new(Header::new()),
            rings: (0..rings).map(|_| AtomicU32::new(0)).collect(),
            tap: (0..tap_samples).map(|_| AtomicU32::new(0)).collect(),
        }
    }

    pub fn view(&self) -> View<'_> {
        View::new(&self.header, &self.rings, &self.tap)
    }
}

impl Default for OwnedRing {
    fn default() -> Self {
        Self::new()
    }
}
