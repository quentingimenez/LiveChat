//! `#[repr(C)]` layout of the shared section, version 2.
//!
//! The section is `HEADER_BYTES` of header, then one producer ring per
//! reader slot (`MAX_READERS` rings of `RING_SAMPLES` mono `f32`, slot 0
//! first) and the clean-microphone tap ring (`TAP_SAMPLES` mono `f32`),
//! each sample stored as the bits of an `AtomicU32`. A ring per slot lets
//! every reader run at its own sample rate: the producer resamples the
//! sound for each one, and the APO never filters anything. The tap carries
//! one microphone: the one the overlay names in the header (the voice's),
//! or, while it names none, the first reader's. Only atomics live here, so both processes may touch the same
//! memory concurrently; the one `unsafe` step (turning the mapped view into
//! references) belongs to the Windows crates.
//!
//! The first three words never move: the magic, the layout version and the
//! fingerprint of the layout ([`LAYOUT_HASH`]), so that any build tells a
//! section it cannot read from one it can.
//!
//! Every value read from the section is hostile: another process may write
//! anything at any time. Readers of this layout bound every index, sanitise
//! every sample and gain, and never trust a position.

use std::fmt;

use crate::sync::{AtomicU32, AtomicU64, Ordering};

/// "LCMR", little endian.
pub const MAGIC: u32 = 0x524D_434C;
/// Bump on any change of the layout below (the APO DLL and the overlay ship
/// separately and must refuse a layout they do not know). `LAYOUT_HASH`
/// also refuses a section of this version laid out otherwise.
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
/// Where the claimer's process starts in a lease.
pub(crate) const LEASE_PID_SHIFT: u32 = 32;

/// The process that made `lease`.
pub(crate) fn claimer(lease: u64) -> u32 {
    (lease >> LEASE_PID_SHIFT) as u32
}

/// The `tap_owner` word of slot 0's reader (slot `i`'s is this plus `i`);
/// 0 is no owner.
pub(crate) const TAP_OWNER_FIRST: u32 = 1;

/// The name of the microphone `id` (its endpoint ID, as
/// `IMMDevice::GetId` gives it) in a slot's `endpoint` and in the header's
/// `tap_endpoint`: FNV-1a over its bytes with the ASCII letters lowered
/// (Windows compares endpoint IDs regardless of case), never 0, which
/// names no microphone. The APO and the overlay compute it each on their
/// side.
pub const fn endpoint_key(id: &str) -> u64 {
    let mut hash = FNV_OFFSET;
    let mut bytes = id.as_bytes();
    while let [byte, rest @ ..] = bytes {
        hash = (hash ^ byte.to_ascii_lowercase() as u64).wrapping_mul(FNV_PRIME);
        bytes = rest;
    }
    if hash == 0 {
        1
    } else {
        hash
    }
}

/// A key the fingerprint holds, so that a change of [`endpoint_key`] is a
/// change of the protocol.
const ENDPOINT_KEY_SAMPLE: u64 = endpoint_key("{0.0.1.00000000}.{LiveChat}");

/// The `gain_bits` word of unity gain: the gain, like every sample of the
/// rings and the tap, is an `f32` stored as its bits.
pub(crate) const UNITY_GAIN_BITS: u32 = 1.0f32.to_bits();

/// Units of the system's unbiased interrupt time (100 ns) in a millisecond
/// of the ring's clock.
pub const CLOCK_UNITS_PER_MS: u64 = 10_000;

/// The ring's clock, in milliseconds: the system's unbiased interrupt time
/// (sleep and hibernation left out) over `CLOCK_UNITS_PER_MS`, the same in
/// the APO and the overlay. A function reads it anew at each call; a `u64`
/// is a clock stopped at that time.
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
/// slot's ring, and whether it is playing (`STATE_PLAYING`). `endpoint` is
/// the [`endpoint_key`] of the reader's microphone (0: unknown).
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
    pub(crate) endpoint: AtomicU64,
}

/// Header of the section. `tap_endpoint` is the [`endpoint_key`] of the
/// microphone the overlay wants in the tap (the voice's), 0 for none.
#[repr(C)]
pub struct Header {
    pub(crate) magic: AtomicU32,
    pub(crate) version: AtomicU32,
    pub(crate) layout_hash: AtomicU32,
    pub(crate) voice_muted: AtomicU32,
    pub(crate) gain_bits: AtomicU32,
    pub(crate) tap_owner: AtomicU32,
    pub(crate) tap_rate: AtomicU32,
    pub(crate) next_lease: AtomicU32,
    pub(crate) producer_heartbeat_ms: AtomicU64,
    pub(crate) tap_write_pos: AtomicU64,
    pub(crate) tap_endpoint: AtomicU64,
    pub(crate) readers: [ReaderSlot; MAX_READERS],
}

#[cfg(not(loom))]
const _: () = assert!(std::mem::size_of::<Header>() <= HEADER_BYTES);

/// Fingerprint of this layout, stored after the version: a hash, computed
/// at build time, of the name, offset and width of every field of the
/// header and of a slot, of the sizes that place the slots, the rings and
/// the tap, and of the constants of the protocol (`PROTOCOL`). A section of
/// this version with another fingerprint was laid out by another build (one
/// between two releases, or a change made without a bump) and is refused
/// like a section of another version.
pub const LAYOUT_HASH: u32 = fingerprint(&HEADER_FIELDS, &SLOT_FIELDS, &SECTION_SIZES, &PROTOCOL);

// A version 2 build with 88-byte slots kept the voice flag (0 or 1) there.
const _: () = assert!(LAYOUT_HASH > 1);

/// Name, byte offset and width of a field.
type Described = (&'static str, usize, usize);

/// Name, byte offset and width of field `$field` of `$owner`.
macro_rules! described {
    ($owner:ident . $field:ident) => {
        (
            stringify!($field),
            std::mem::offset_of!($owner, $field),
            width_of(|owner: &$owner| &owner.$field),
        )
    };
}

/// Size of the field `_field` reaches (never called).
const fn width_of<O, T>(_field: fn(&O) -> &T) -> usize {
    std::mem::size_of::<T>()
}

/// The header's own fields, in layout order.
const HEADER_FIELDS: [Described; 11] = [
    described!(Header.magic),
    described!(Header.version),
    described!(Header.layout_hash),
    described!(Header.voice_muted),
    described!(Header.gain_bits),
    described!(Header.tap_owner),
    described!(Header.tap_rate),
    described!(Header.next_lease),
    described!(Header.producer_heartbeat_ms),
    described!(Header.tap_write_pos),
    described!(Header.tap_endpoint),
];

/// A slot's fields, in layout order (offsets from the slot's start).
const SLOT_FIELDS: [Described; 16] = [
    described!(ReaderSlot.lease),
    described!(ReaderSlot.rate),
    described!(ReaderSlot.channels),
    described!(ReaderSlot.peak_in_bits),
    described!(ReaderSlot.pad),
    described!(ReaderSlot.read_pos),
    described!(ReaderSlot.heartbeat_ms),
    described!(ReaderSlot.process_calls),
    described!(ReaderSlot.frames),
    described!(ReaderSlot.played_frames),
    described!(ReaderSlot.underrun_frames),
    described!(ReaderSlot.stale_frames),
    described!(ReaderSlot.write_pos),
    described!(ReaderSlot.peak_out_bits),
    described!(ReaderSlot.playing),
    described!(ReaderSlot.endpoint),
];

/// The sizes that place the slots, the rings and the tap in the section.
const SECTION_SIZES: [usize; 10] = [
    std::mem::size_of::<Header>(),
    std::mem::offset_of!(Header, readers),
    std::mem::size_of::<ReaderSlot>(),
    MAX_READERS,
    HEADER_BYTES,
    RING_SAMPLES,
    RING_OFFSET,
    TAP_SAMPLES,
    TAP_OFFSET,
    SECTION_BYTES,
];

// Every byte of the header up to the slots, and of a slot, belongs to one
// listed field: no field, even a new one, escapes the fingerprint.
#[cfg(not(loom))]
const _: () = assert!(tiles(&HEADER_FIELDS, std::mem::offset_of!(Header, readers)));
#[cfg(not(loom))]
const _: () = assert!(tiles(&SLOT_FIELDS, std::mem::size_of::<ReaderSlot>()));

/// True when `fields`, in order, cover `0..end` one after the other, with
/// no gap and no overlap.
#[cfg(not(loom))]
const fn tiles(fields: &[Described], end: usize) -> bool {
    let mut next = 0usize;
    let mut fields = fields;
    while let [(_, offset, width), rest @ ..] = fields {
        if *offset != next {
            return false;
        }
        next = match next.checked_add(*width) {
            Some(next) => next,
            None => return false,
        };
        fields = rest;
    }
    next == end
}

/// Name and value of a constant of the protocol.
type Constant = (&'static str, u64);

/// What both sides must read the same way in fields whose width does not
/// change: the bits of a lease, of `playing` and of `tap_owner`, the `f32`
/// encoding of the gain and of the samples and their bounds, the clock's
/// unit, the timeouts that judge a heartbeat, the rates a slot may hold,
/// and how a microphone is named ([`endpoint_key`]). A change of such an
/// encoding goes through one of these constants, or adds one here.
const PROTOCOL: [Constant; 16] = [
    ("lease_pid_shift", LEASE_PID_SHIFT as u64),
    ("lease_claiming", LEASE_CLAIMING),
    ("lease_count", LEASE_COUNT as u64),
    ("state_playing", STATE_PLAYING as u64),
    ("playing_claim", PLAYING_CLAIM as u64),
    ("tap_owner_first", TAP_OWNER_FIRST as u64),
    ("unity_gain_bits", UNITY_GAIN_BITS as u64),
    ("max_gain_bits", MAX_GAIN.to_bits() as u64),
    ("max_sample_bits", MAX_SAMPLE.to_bits() as u64),
    ("clock_units_per_ms", CLOCK_UNITS_PER_MS),
    ("producer_timeout_ms", PRODUCER_TIMEOUT_MS),
    ("reader_timeout_ms", READER_TIMEOUT_MS),
    ("beat_ahead_ms", BEAT_AHEAD_MS),
    ("min_rate", MIN_RATE as u64),
    ("max_rate", MAX_RATE as u64),
    ("endpoint_key_sample", ENDPOINT_KEY_SAMPLE),
];

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a over the fields, the sizes and the protocol, folded to 32 bits.
/// Each list and each name starts with its length, so two layouts never
/// give the same bytes.
const fn fingerprint(
    header: &[Described],
    slot: &[Described],
    sizes: &[usize],
    protocol: &[Constant],
) -> u32 {
    let mut hash = mix_fields(FNV_OFFSET, header);
    hash = mix_fields(hash, slot);
    hash = mix_word(hash, sizes.len() as u64);
    let mut sizes = sizes;
    while let [size, rest @ ..] = sizes {
        hash = mix_word(hash, *size as u64);
        sizes = rest;
    }
    hash = mix_word(hash, protocol.len() as u64);
    let mut protocol = protocol;
    while let [(name, value), rest @ ..] = protocol {
        hash = mix_name(hash, name);
        hash = mix_word(hash, *value);
        protocol = rest;
    }
    (hash ^ (hash >> 32)) as u32
}

const fn mix_fields(hash: u64, fields: &[Described]) -> u64 {
    let mut hash = mix_word(hash, fields.len() as u64);
    let mut fields = fields;
    while let [(name, offset, width), rest @ ..] = fields {
        hash = mix_name(hash, name);
        hash = mix_word(hash, *offset as u64);
        hash = mix_word(hash, *width as u64);
        fields = rest;
    }
    hash
}

/// `name`'s length, then its bytes.
const fn mix_name(hash: u64, name: &str) -> u64 {
    mix_bytes(mix_word(hash, name.len() as u64), name.as_bytes())
}

/// `word`'s eight bytes, little endian.
const fn mix_word(hash: u64, word: u64) -> u64 {
    mix_bytes(hash, &word.to_le_bytes())
}

const fn mix_bytes(hash: u64, bytes: &[u8]) -> u64 {
    let mut hash = hash;
    let mut bytes = bytes;
    while let [byte, rest @ ..] = bytes {
        hash = (hash ^ *byte as u64).wrapping_mul(FNV_PRIME);
        bytes = rest;
    }
    hash
}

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
            endpoint: AtomicU64::new(0),
        }
    }

    /// Every field in layout order, for `View::fields`.
    fn fields(&self) -> [Field<'_>; 16] {
        [
            Field::U64(&self.lease),
            Field::U32(&self.rate),
            Field::U32(&self.channels),
            Field::U32(&self.peak_in_bits),
            Field::U32(&self.pad),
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
            Field::U64(&self.endpoint),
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
            layout_hash: AtomicU32::new(0),
            voice_muted: AtomicU32::new(0),
            gain_bits: AtomicU32::new(0),
            tap_owner: AtomicU32::new(0),
            tap_rate: AtomicU32::new(0),
            next_lease: AtomicU32::new(0),
            producer_heartbeat_ms: AtomicU64::new(0),
            tap_write_pos: AtomicU64::new(0),
            tap_endpoint: AtomicU64::new(0),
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
    let mut out: Vec<(&'static str, usize)> = HEADER_FIELDS
        .iter()
        .map(|&(name, offset, _)| (name, offset))
        .collect();
    let readers = offset_of!(Header, readers);
    for i in 0..MAX_READERS {
        let base = readers.saturating_add(i.saturating_mul(size_of::<ReaderSlot>()));
        out.extend(
            SLOT_FIELDS
                .iter()
                .map(|&(name, offset, _)| (name, base.saturating_add(offset))),
        );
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
    /// Initialised by an APO of this version with another layout: the
    /// fingerprint found is not `LAYOUT_HASH` (a build between two
    /// releases).
    Fingerprint(u32),
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutError::BadMagic(m) => write!(f, "mic ring not initialised (magic {m:#010x})"),
            LayoutError::BadVersion(v) => {
                write!(f, "mic ring layout {v}, this build knows {LAYOUT_VERSION}")
            }
            LayoutError::Fingerprint(h) => write!(
                f,
                "mic ring layout fingerprint {h:#010x}, this build has {LAYOUT_HASH:#010x}"
            ),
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
    /// zero, gain 1, voice unmuted, producer idle, then the version, the
    /// fingerprint and the magic last. Only the creator of the section (the
    /// APO) calls it.
    pub fn reset(&self) {
        let h = self.header;
        h.magic.store(0, Ordering::Release);
        for field in self.fields() {
            field.store(0);
        }
        h.gain_bits.store(UNITY_GAIN_BITS, Ordering::Relaxed);
        h.version.store(LAYOUT_VERSION, Ordering::Relaxed);
        h.layout_hash.store(LAYOUT_HASH, Ordering::Relaxed);
        h.magic.store(MAGIC, Ordering::Release);
    }

    /// Checks that an APO of this layout initialised the section: this
    /// version, and this fingerprint.
    pub fn check(&self) -> Result<(), LayoutError> {
        let magic = self.header.magic.load(Ordering::Acquire);
        if magic != MAGIC {
            return Err(LayoutError::BadMagic(magic));
        }
        let version = self.header.version.load(Ordering::Acquire);
        if version != LAYOUT_VERSION {
            return Err(LayoutError::BadVersion(version));
        }
        match self.header.layout_hash.load(Ordering::Acquire) {
            LAYOUT_HASH => Ok(()),
            other => Err(LayoutError::Fingerprint(other)),
        }
    }

    /// Every atomic of the header in layout order (the order of
    /// `header_layout`), slots included.
    pub fn fields(&self) -> Vec<Field<'a>> {
        let h = self.header;
        let mut out = vec![
            Field::U32(&h.magic),
            Field::U32(&h.version),
            Field::U32(&h.layout_hash),
            Field::U32(&h.voice_muted),
            Field::U32(&h.gain_bits),
            Field::U32(&h.tap_owner),
            Field::U32(&h.tap_rate),
            Field::U32(&h.next_lease),
            Field::U64(&h.producer_heartbeat_ms),
            Field::U64(&h.tap_write_pos),
            Field::U64(&h.tap_endpoint),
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

#[cfg(test)]
mod tests {
    use super::{
        fingerprint, tiles, Constant, Described, Header, ReaderSlot, HEADER_FIELDS, LAYOUT_HASH,
        PROTOCOL, SECTION_SIZES, SLOT_FIELDS,
    };

    /// A change of one field, and what it is called.
    type Edit = (&'static str, fn(&mut Described));

    /// Asserts that these lists give another fingerprint than this layout's.
    fn moved(
        header: &[Described],
        slot: &[Described],
        sizes: &[usize],
        protocol: &[Constant],
        what: &str,
    ) {
        assert_ne!(
            fingerprint(header, slot, sizes, protocol),
            LAYOUT_HASH,
            "{what} keeps the fingerprint"
        );
    }

    #[test]
    fn the_fingerprint_moves_with_every_name_offset_width_and_size() {
        assert_eq!(
            fingerprint(&HEADER_FIELDS, &SLOT_FIELDS, &SECTION_SIZES, &PROTOCOL),
            LAYOUT_HASH
        );
        for (fields, slot) in [(&HEADER_FIELDS[..], false), (&SLOT_FIELDS[..], true)] {
            for i in 0..fields.len() {
                let name = fields[i].0;
                let edits: [Edit; 3] = [
                    ("renaming", |field| field.0 = "renamed"),
                    ("moving", |field| field.1 += 4),
                    ("widening", |field| field.2 *= 2),
                ];
                for (what, edit) in edits {
                    let mut changed = fields.to_vec();
                    edit(&mut changed[i]);
                    let what = format!("{what} {name}");
                    if slot {
                        moved(&HEADER_FIELDS, &changed, &SECTION_SIZES, &PROTOCOL, &what);
                    } else {
                        moved(&changed, &SLOT_FIELDS, &SECTION_SIZES, &PROTOCOL, &what);
                    }
                }
            }
        }
        for i in 0..SECTION_SIZES.len() {
            let mut sizes = SECTION_SIZES;
            sizes[i] += 8;
            let what = format!("size {i}");
            moved(&HEADER_FIELDS, &SLOT_FIELDS, &sizes, &PROTOCOL, &what);
        }
        // The same values, cut otherwise: the last header field moved to
        // the slots, a size dropped.
        let last = HEADER_FIELDS.len() - 1;
        let mut slot = vec![HEADER_FIELDS[last]];
        slot.extend(SLOT_FIELDS);
        moved(
            &HEADER_FIELDS[..last],
            &slot,
            &SECTION_SIZES,
            &PROTOCOL,
            "moving a field to the slots",
        );
        moved(
            &HEADER_FIELDS,
            &SLOT_FIELDS,
            &SECTION_SIZES[..9],
            &PROTOCOL,
            "dropping a size",
        );
    }

    /// The encodings in fields of unchanged widths: the lease's bits, the
    /// gain's format, the clock's unit…
    #[test]
    fn the_fingerprint_moves_with_every_constant_of_the_protocol() {
        for i in 0..PROTOCOL.len() {
            let name = PROTOCOL[i].0;
            let mut protocol = PROTOCOL;
            protocol[i].0 = "renamed";
            let what = format!("renaming {name}");
            moved(
                &HEADER_FIELDS,
                &SLOT_FIELDS,
                &SECTION_SIZES,
                &protocol,
                &what,
            );
            let mut protocol = PROTOCOL;
            protocol[i].1 ^= 1;
            let what = format!("changing {name}");
            moved(
                &HEADER_FIELDS,
                &SLOT_FIELDS,
                &SECTION_SIZES,
                &protocol,
                &what,
            );
        }
        moved(
            &HEADER_FIELDS,
            &SLOT_FIELDS,
            &SECTION_SIZES,
            &PROTOCOL[..PROTOCOL.len() - 1],
            "dropping a constant",
        );
    }

    /// What the build asserts: every byte of the header up to the slots,
    /// and of a slot, is in a listed field. A field left out of a list, or
    /// listed with another width, leaves a gap or an overlap.
    #[test]
    fn only_lists_that_cover_every_byte_tile() {
        let readers = std::mem::offset_of!(Header, readers);
        let slot = std::mem::size_of::<ReaderSlot>();
        assert!(tiles(&HEADER_FIELDS, readers));
        assert!(tiles(&SLOT_FIELDS, slot));
        assert!(tiles(&[], 0));
        assert!(!tiles(&[], 1));
        let pad = 4;
        assert_eq!(SLOT_FIELDS[pad].0, "pad");
        let mut without = SLOT_FIELDS.to_vec();
        without.remove(pad);
        assert!(!tiles(&without, slot), "a gap where the pad was");
        assert!(
            !tiles(&SLOT_FIELDS[..SLOT_FIELDS.len() - 1], slot),
            "the last field left out"
        );
        let mut wider = SLOT_FIELDS;
        wider[pad].2 = 8;
        assert!(!tiles(&wider, slot), "the pad over the next field");
        let mut narrower = HEADER_FIELDS;
        narrower[HEADER_FIELDS.len() - 1].2 = 4;
        assert!(!tiles(&narrower, readers), "the header short of the slots");
        let huge = [("huge", 0, usize::MAX), ("next", usize::MAX, 2)];
        assert!(!tiles(&huge, 1), "an end past usize::MAX");
    }

    #[test]
    fn made_up_lists_tile_only_field_after_field() {
        // The widths of each refused list add up to `end`: only where each
        // field starts can tell it from a tiling.
        assert!(tiles(&[("a", 0, 4), ("b", 4, 4)], 8));
        assert!(!tiles(&[("a", 0, 4), ("b", 2, 4)], 8), "an overlap");
        assert!(!tiles(&[("a", 0, 4), ("b", 6, 2)], 6), "a gap");
        assert!(
            !tiles(&[("a", 0, 4), ("b", 8, 4)], 8),
            "a field past the end"
        );
        assert!(!tiles(&[("a", 4, 4), ("b", 0, 4)], 8), "out of order");
        assert!(!tiles(&[("a", 0, 4)], 8), "short of the end");
        assert!(
            !tiles(&[("a", 0, 4), ("b", 4, 8)], 8),
            "longer than the end"
        );
        assert!(tiles(&[], 0), "nothing to cover");
        assert!(!tiles(&[], 8), "an empty list covers nothing");
    }
}
