//! FLAC encoder for the saved lanes: 16-bit samples, fixed-size blocks,
//! the fixed predictors of orders 0 to 4 with partitioned Rice codes,
//! constant and verbatim subframes, and the four stereo decorrelations.
//!
//! The format (RFC 9639): the `fLaC` marker, one STREAMINFO block (its MD5
//! left at zero, which means "not computed"), then one frame per block of
//! [`BLOCK_SIZE`] frames, the last one shorter. Every frame carries its
//! header CRC-8 and its CRC-16.

use std::fmt;

/// Frames per FLAC block (the last block of a stream may be shorter).
pub const BLOCK_SIZE: usize = 4_096;

/// Why a stream cannot be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlacError {
    /// FLAC carries 1 to 8 channels.
    Channels(usize),
    /// FLAC carries 1 Hz to 655 350 Hz.
    Rate(u32),
}

impl fmt::Display for FlacError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlacError::Channels(channels) => write!(f, "{channels} channels: FLAC takes 1 to 8"),
            FlacError::Rate(rate) => write!(f, "{rate} Hz: FLAC takes 1 to 655350 Hz"),
        }
    }
}

impl std::error::Error for FlacError {}

/// The FLAC file of the interleaved 16-bit `samples` (a trailing partial
/// frame is ignored).
pub fn encode_flac(samples: &[i16], channels: usize, rate: u32) -> Result<Vec<u8>, FlacError> {
    if !(1..=MAX_CHANNELS).contains(&channels) {
        return Err(FlacError::Channels(channels));
    }
    if !(1..=MAX_RATE).contains(&rate) {
        return Err(FlacError::Rate(rate));
    }
    let frames = samples.len() / channels;
    let mut out = Bits::default();
    out.bytes.extend_from_slice(b"fLaC");
    write_streaminfo(&mut out, channels, rate, frames as u64);
    for (number, block) in samples[..frames * channels]
        .chunks(BLOCK_SIZE * channels)
        .enumerate()
    {
        write_frame(&mut out, block, channels, rate, number as u64);
    }
    Ok(out.bytes)
}

/// Most channels of a FLAC stream.
const MAX_CHANNELS: usize = 8;
/// Highest rate a frame header can carry (in tens of hertz on 16 bits).
const MAX_RATE: u32 = 655_350;
/// Bits per sample of every stream.
const BITS: u32 = 16;
/// Highest fixed predictor order.
const MAX_ORDER: usize = 4;
/// Highest Rice partition order tried.
const MAX_PARTITION_ORDER: u32 = 8;
/// Highest Rice parameter of the 4-bit parameter coding (15 escapes).
const MAX_RICE: u32 = 14;

/// Bits written MSB first.
#[derive(Debug, Default, Clone)]
struct Bits {
    bytes: Vec<u8>,
    /// Bits of the unfinished last byte, in its low `pending` bits.
    current: u8,
    pending: u32,
}

impl Bits {
    /// Writes the `count` low bits of `value` (`count` ≤ 64).
    fn put(&mut self, value: u64, count: u32) {
        for shift in (0..count).rev() {
            self.bit((value >> shift) & 1 == 1);
        }
    }

    fn bit(&mut self, one: bool) {
        self.current = (self.current << 1) | u8::from(one);
        self.pending += 1;
        if self.pending == 8 {
            self.bytes.push(self.current);
            self.current = 0;
            self.pending = 0;
        }
    }

    /// `value` as a `count`-bit two's complement number.
    fn put_signed(&mut self, value: i64, count: u32) {
        self.put(value as u64, count);
    }

    /// `zeros` zero bits then a one.
    fn unary(&mut self, zeros: u64) {
        for _ in 0..zeros {
            self.bit(false);
        }
        self.bit(true);
    }

    /// Pads the last byte with zeros.
    fn align(&mut self) {
        while self.pending != 0 {
            self.bit(false);
        }
    }
}

/// STREAMINFO, the only (so last) metadata block.
fn write_streaminfo(out: &mut Bits, channels: usize, rate: u32, frames: u64) {
    out.put(1, 1); // last metadata block
    out.put(0, 7); // STREAMINFO
    out.put(34, 24);
    out.put(BLOCK_SIZE as u64, 16); // smallest block (the last one may be shorter)
    out.put(BLOCK_SIZE as u64, 16); // largest block
    out.put(0, 24); // smallest frame: unknown
    out.put(0, 24); // largest frame: unknown
    out.put(u64::from(rate), 20);
    out.put(channels as u64 - 1, 3);
    out.put(u64::from(BITS) - 1, 5);
    out.put(frames, 36);
    out.put(0, 64); // MD5: not computed
    out.put(0, 64);
}

/// One frame: header, one subframe per channel (stereo decorrelated when
/// it saves bits), padding, CRC-16.
fn write_frame(out: &mut Bits, block: &[i16], channels: usize, rate: u32, number: u64) {
    let frames = block.len() / channels;
    let channel = |index: usize| -> Vec<i64> {
        block
            .iter()
            .skip(index)
            .step_by(channels)
            .map(|sample| i64::from(*sample))
            .collect()
    };
    let (assignment, subframes) = if channels == 2 {
        stereo(channel(0), channel(1))
    } else {
        let subframes = (0..channels)
            .map(|c| Subframe::plan(channel(c), BITS))
            .collect();
        (channels as u64 - 1, subframes)
    };
    let mut frame = Bits::default();
    frame.put(0b11_1111_1111_1110, 14); // sync
    frame.put(0, 1); // reserved
    frame.put(0, 1); // fixed block size
    let explicit_size = frames != BLOCK_SIZE;
    // 0b1100: 256 × 2⁴ = 4096; 0b0111: 16-bit size after the number.
    frame.put(if explicit_size { 0b0111 } else { 0b1100 }, 4);
    frame.put(rate_code(rate), 4);
    frame.put(assignment, 4);
    frame.put(0b100, 3); // 16 bits per sample
    frame.put(0, 1); // reserved
    write_utf8_number(&mut frame, number);
    if explicit_size {
        frame.put(frames as u64 - 1, 16);
    }
    if rate_code(rate) == RATE_IN_TENS {
        frame.put(u64::from(rate / 10), 16);
    }
    frame.put(u64::from(crc8(&frame.bytes)), 8);
    for subframe in &subframes {
        subframe.write(&mut frame);
    }
    frame.align();
    let crc = crc16(&frame.bytes);
    frame.put(u64::from(crc), 16);
    out.bytes.extend_from_slice(&frame.bytes);
}

/// Frame header code of the rate given in tens of hertz after the header.
const RATE_IN_TENS: u64 = 0b1110;

fn rate_code(rate: u32) -> u64 {
    match rate {
        8_000 => 0b0100,
        16_000 => 0b0101,
        22_050 => 0b0110,
        24_000 => 0b0111,
        32_000 => 0b1000,
        44_100 => 0b1001,
        48_000 => 0b1010,
        96_000 => 0b1011,
        rate if rate % 10 == 0 => RATE_IN_TENS,
        // Taken from STREAMINFO.
        _ => 0,
    }
}

/// The cheapest stereo coding: independent, left/side, side/right or
/// mid/side (the side channel takes one more bit).
fn stereo(left: Vec<i64>, right: Vec<i64>) -> (u64, Vec<Subframe>) {
    let side: Vec<i64> = left.iter().zip(&right).map(|(l, r)| l - r).collect();
    let mid: Vec<i64> = left.iter().zip(&right).map(|(l, r)| (l + r) >> 1).collect();
    let l = Subframe::plan(left, BITS);
    let r = Subframe::plan(right, BITS);
    let s = Subframe::plan(side, BITS + 1);
    let m = Subframe::plan(mid, BITS);
    let options = [
        (0b0001, l.cost + r.cost),
        (0b1000, l.cost + s.cost),
        (0b1001, s.cost + r.cost),
        (0b1010, m.cost + s.cost),
    ];
    let best = options
        .iter()
        .min_by_key(|(_, cost)| *cost)
        .map_or(0b0001, |(code, _)| *code);
    let pair = match best {
        0b1000 => vec![l, s],
        0b1001 => vec![s, r],
        0b1010 => vec![m, s],
        _ => vec![l, r],
    };
    (best, pair)
}

/// How a subframe is coded.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Coding {
    /// Every sample equal.
    Constant,
    /// The samples as they are.
    Verbatim,
    /// A fixed predictor and its Rice-coded residual.
    Fixed {
        order: usize,
        partition_order: u32,
        parameters: Vec<u32>,
    },
}

/// One channel of a frame, with its cheapest coding.
#[derive(Debug, Clone)]
struct Subframe {
    samples: Vec<i64>,
    /// Bits per sample (17 for a side channel).
    bits: u32,
    coding: Coding,
    /// Bits the coding takes (estimated for the Rice codes).
    cost: u64,
}

/// Header of a subframe: padding bit, type, wasted-bits flag.
const SUBFRAME_HEADER: u64 = 8;
/// Residual header: coding method and partition order.
const RESIDUAL_HEADER: u64 = 6;
/// Rice parameter of a partition.
const PARAMETER_BITS: u64 = 4;

impl Subframe {
    /// The cheapest coding of `samples`, `bits` bits each.
    fn plan(samples: Vec<i64>, bits: u32) -> Subframe {
        let width = u64::from(bits);
        if let Some(first) = samples.first() {
            if samples.iter().all(|sample| sample == first) {
                return Subframe {
                    samples,
                    bits,
                    coding: Coding::Constant,
                    cost: SUBFRAME_HEADER + width,
                };
            }
        }
        let mut coding = Coding::Verbatim;
        let mut cost = SUBFRAME_HEADER + samples.len() as u64 * width;
        // At least one residual sample after the warm-up.
        for order in 0..=MAX_ORDER.min(samples.len().saturating_sub(1)) {
            let residual = residual(&samples, order);
            let (partition_order, parameters, rice) = rice_plan(&residual, samples.len(), order);
            let total = SUBFRAME_HEADER + order as u64 * width + RESIDUAL_HEADER + rice;
            if total < cost {
                cost = total;
                coding = Coding::Fixed {
                    order,
                    partition_order,
                    parameters,
                };
            }
        }
        Subframe {
            samples,
            bits,
            coding,
            cost,
        }
    }

    fn write(&self, out: &mut Bits) {
        out.put(0, 1);
        match &self.coding {
            Coding::Constant => {
                out.put(0b00_0000, 6);
                out.put(0, 1); // no wasted bits
                out.put_signed(self.samples.first().copied().unwrap_or(0), self.bits);
            }
            Coding::Verbatim => {
                out.put(0b00_0001, 6);
                out.put(0, 1);
                for sample in &self.samples {
                    out.put_signed(*sample, self.bits);
                }
            }
            Coding::Fixed {
                order,
                partition_order,
                parameters,
            } => {
                out.put(0b00_1000 | *order as u64, 6);
                out.put(0, 1);
                for sample in self.samples.iter().take(*order) {
                    out.put_signed(*sample, self.bits);
                }
                out.put(0b00, 2); // Rice, 4-bit parameters
                out.put(u64::from(*partition_order), 4);
                let residual = residual(&self.samples, *order);
                let parts = partitions(&residual, self.samples.len(), *order, *partition_order);
                for (part, parameter) in parts.into_iter().zip(parameters) {
                    out.put(u64::from(*parameter), 4);
                    for value in part {
                        out.unary(value >> parameter);
                        out.put(*value, *parameter);
                    }
                }
            }
        }
    }
}

/// The folded residual of the fixed predictor of `order`.
fn residual(samples: &[i64], order: usize) -> Vec<u64> {
    (order..samples.len())
        .map(|n| zigzag(samples[n] - predict(samples, n, order)))
        .collect()
}

/// The fixed prediction of `samples[n]` (`n ≥ order`).
fn predict(samples: &[i64], n: usize, order: usize) -> i64 {
    let at = |back: usize| samples[n - back];
    match order {
        0 => 0,
        1 => at(1),
        2 => 2 * at(1) - at(2),
        3 => 3 * at(1) - 3 * at(2) + at(3),
        _ => 4 * at(1) - 6 * at(2) + 4 * at(3) - at(4),
    }
}

/// The partition order and Rice parameters coding `residual` (of a block
/// of `block` samples whose first `order` are warm-up) in the fewest bits,
/// and that estimated count.
fn rice_plan(residual: &[u64], block: usize, order: usize) -> (u32, Vec<u32>, u64) {
    // The finest order whose partitions are whole shares of the block and
    // whose first partition holds more than the warm-up.
    let finest = (0..=MAX_PARTITION_ORDER)
        .take_while(|p| block.is_multiple_of(1 << p) && block >> p > order)
        .last()
        .unwrap_or(0);
    // (sum, count) of each partition at the finest order, then merged
    // pairwise for the coarser ones.
    let mut level: Vec<(u64, u64)> = partitions(residual, block, order, finest)
        .into_iter()
        .map(|part| (part.iter().sum(), part.len() as u64))
        .collect();
    let mut best: Option<(u32, Vec<u32>, u64)> = None;
    for partition_order in (0..=finest).rev() {
        let mut parameters = Vec::with_capacity(level.len());
        let mut bits = 0u64;
        for (sum, count) in &level {
            let (parameter, cost) = rice_parameter(*sum, *count);
            parameters.push(parameter);
            bits += PARAMETER_BITS + cost;
        }
        if best.as_ref().is_none_or(|(_, _, cost)| bits <= *cost) {
            best = Some((partition_order, parameters, bits));
        }
        level = level
            .chunks(2)
            .map(|pair| {
                pair.iter()
                    .fold((0, 0), |(s, c), (sum, count)| (s + sum, c + count))
            })
            .collect();
    }
    best.unwrap_or((0, vec![0], 0))
}

/// The Rice parameter for `count` values summing to `sum`, and its cost,
/// estimated as `count × (k + 1) + sum / 2^k`.
fn rice_parameter(sum: u64, count: u64) -> (u32, u64) {
    (0..=MAX_RICE)
        .map(|parameter| {
            let cost = count * (u64::from(parameter) + 1) + (sum >> parameter);
            (parameter, cost)
        })
        .min_by_key(|(_, cost)| *cost)
        .unwrap_or((0, 0))
}

/// The residual cut into `2^partition_order` partitions of the block (the
/// first one short of the warm-up samples).
fn partitions(residual: &[u64], block: usize, order: usize, partition_order: u32) -> Vec<&[u64]> {
    let size = block >> partition_order;
    let mut parts = Vec::with_capacity(1 << partition_order);
    let mut start = 0;
    for index in 0..1usize << partition_order {
        let len = if index == 0 { size - order } else { size };
        let end = (start + len).min(residual.len());
        parts.push(&residual[start..end]);
        start = end;
    }
    parts
}

/// Signed to unsigned: 0, -1, 1, -2, 2… become 0, 1, 2, 3, 4…
fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// The frame number as FLAC writes it (UTF-8 style, up to 36 bits).
fn write_utf8_number(out: &mut Bits, number: u64) {
    if number < 0x80 {
        out.put(number, 8);
        return;
    }
    // Continuation bytes carry 6 bits each; the first byte the rest.
    let continuation = match number {
        n if n < 0x800 => 1,
        n if n < 0x1_0000 => 2,
        n if n < 0x20_0000 => 3,
        n if n < 0x400_0000 => 4,
        n if n < 0x8000_0000 => 5,
        _ => 6,
    };
    let lead_bits = 6 - continuation;
    let marker = (0xFF00u64 >> (continuation + 1)) & 0xFF;
    out.put(
        marker | (number >> (6 * continuation)) & ((1 << lead_bits) - 1),
        8,
    );
    for index in (0..continuation).rev() {
        out.put(0x80 | ((number >> (6 * index)) & 0x3F), 8);
    }
}

/// CRC-8 of frame headers (polynomial x⁸ + x² + x + 1).
fn crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for byte in bytes {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// CRC-16 of frames (polynomial x¹⁶ + x¹⁵ + x² + 1).
fn crc16(bytes: &[u8]) -> u16 {
    let mut crc = 0u16;
    for byte in bytes {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x8005
            } else {
                crc << 1
            };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use proptest::prelude::*;

    use super::*;

    fn decode(bytes: &[u8]) -> (claxon::metadata::StreamInfo, Vec<i16>) {
        let mut reader = claxon::FlacReader::new(Cursor::new(bytes)).expect("valid FLAC");
        let info = reader.streaminfo();
        let samples = reader
            .samples()
            .map(|sample| i16::try_from(sample.expect("valid frame")).expect("16-bit sample"))
            .collect();
        (info, samples)
    }

    fn round_trip(samples: &[i16], channels: usize) {
        let bytes = encode_flac(samples, channels, 48_000).unwrap();
        let (info, decoded) = decode(&bytes);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.channels as usize, channels);
        assert_eq!(info.bits_per_sample, 16);
        let frames = samples.len() / channels;
        assert_eq!(info.samples, (frames > 0).then_some(frames as u64));
        assert_eq!(decoded, samples[..frames * channels]);
    }

    fn noise(len: usize, seed: u32) -> Vec<i16> {
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as i16
            })
            .collect()
    }

    fn sine(frames: usize, channels: usize, amplitude: f32) -> Vec<i16> {
        (0..frames * channels)
            .map(|index| {
                let n = (index / channels) as f32;
                let phase = (index % channels) as f32;
                (amplitude * (std::f32::consts::TAU * 440.0 * n / 48_000.0 + phase).sin()) as i16
            })
            .collect()
    }

    #[test]
    fn the_file_starts_with_the_marker_and_streaminfo() {
        let bytes = encode_flac(&[1, 2, 3], 1, 48_000).unwrap();
        assert_eq!(&bytes[..4], b"fLaC");
        // Last metadata block, type 0 (STREAMINFO), 34 bytes.
        assert_eq!(&bytes[4..8], &[0x80, 0, 0, 34]);
    }

    #[test]
    fn mono_and_stereo_noise_round_trip() {
        round_trip(&noise(10_000, 1), 1);
        round_trip(&noise(20_000, 2), 2);
    }

    #[test]
    fn the_extremes_round_trip_in_every_stereo_mode() {
        // Full-scale opposite channels: the side channel needs 17 bits.
        let mut samples = Vec::new();
        for n in 0..9_000 {
            let (left, right) = match n % 4 {
                0 => (i16::MAX, i16::MIN),
                1 => (i16::MIN, i16::MAX),
                2 => (i16::MIN, i16::MIN),
                _ => (i16::MAX, 0),
            };
            samples.extend([left, right]);
        }
        round_trip(&samples, 2);
        round_trip(&samples, 1);
    }

    #[test]
    fn block_boundaries_round_trip() {
        for frames in [1, 2, 15, 16, 17, 4_095, 4_096, 4_097, 3 * 4_096 + 5] {
            round_trip(&sine(frames, 2, 20_000.0), 2);
            round_trip(&noise(frames, frames as u32), 1);
        }
    }

    #[test]
    fn an_empty_stream_is_a_valid_file() {
        round_trip(&[], 1);
        round_trip(&[], 2);
    }

    #[test]
    fn a_trailing_partial_frame_is_ignored() {
        round_trip(&[5, -5, 7], 2);
    }

    #[test]
    fn more_than_two_channels_round_trip() {
        round_trip(&noise(6 * 5_000, 3), 6);
        round_trip(&sine(5_000, 8, 9_000.0), 8);
    }

    #[test]
    fn silence_takes_almost_nothing() {
        let bytes = encode_flac(&vec![0; 48_000 * 10 * 2], 2, 48_000).unwrap();
        assert!(bytes.len() < 4_000, "{} bytes", bytes.len());
        round_trip(&vec![-3; 9_000], 1);
    }

    #[test]
    fn a_tone_compresses_well() {
        let samples = sine(48_000 * 2, 2, 12_000.0);
        let bytes = encode_flac(&samples, 2, 48_000).unwrap();
        assert!(
            bytes.len() * 3 < samples.len() * 2,
            "{} of {}",
            bytes.len(),
            samples.len() * 2
        );
        // Identical channels: one of them costs nothing next to the other.
        let mono_tone = sine(48_000 * 2, 1, 12_000.0);
        let doubled: Vec<i16> = mono_tone.iter().flat_map(|s| [*s, *s]).collect();
        let doubled_bytes = encode_flac(&doubled, 2, 48_000).unwrap();
        let mono_bytes = encode_flac(&mono_tone, 1, 48_000).unwrap();
        assert!(
            doubled_bytes.len() < mono_bytes.len() * 11 / 10,
            "{} vs {}",
            doubled_bytes.len(),
            mono_bytes.len()
        );
        round_trip(&doubled, 2);
    }

    #[test]
    fn noise_never_grows_much_past_its_raw_size() {
        let samples = noise(48_000, 9);
        let bytes = encode_flac(&samples, 1, 48_000).unwrap();
        assert!(
            bytes.len() < samples.len() * 2 + 2_000,
            "{} bytes",
            bytes.len()
        );
    }

    #[test]
    fn other_rates_are_written_as_given() {
        for rate in [8_000, 44_100, 96_000, 655_350] {
            let bytes = encode_flac(&noise(5_000, rate), 1, rate).unwrap();
            let (info, decoded) = decode(&bytes);
            assert_eq!(info.sample_rate, rate);
            assert_eq!(decoded, noise(5_000, rate));
        }
    }

    #[test]
    fn unsupported_formats_are_refused() {
        assert_eq!(encode_flac(&[], 0, 48_000), Err(FlacError::Channels(0)));
        assert_eq!(encode_flac(&[], 9, 48_000), Err(FlacError::Channels(9)));
        assert_eq!(encode_flac(&[], 1, 0), Err(FlacError::Rate(0)));
        assert_eq!(encode_flac(&[], 1, 655_351), Err(FlacError::Rate(655_351)));
        assert!(encode_flac(&[], 8, 1).is_ok());
    }

    #[test]
    fn errors_say_what_flac_takes() {
        let channels = FlacError::Channels(9).to_string();
        assert!(
            channels.contains('9') && channels.contains("1 to 8"),
            "{channels}"
        );
        let rate = FlacError::Rate(0).to_string();
        assert!(rate.contains("0 Hz") && rate.contains("655350"), "{rate}");
    }

    /// Bits read MSB first, as RFC 9639 lays them out.
    struct Reader<'a> {
        bytes: &'a [u8],
        bit: usize,
    }

    impl Reader<'_> {
        fn take(&mut self, count: u32) -> u64 {
            (0..count).fold(0, |value, _| {
                let bit = (self.bytes[self.bit / 8] >> (7 - self.bit % 8)) & 1;
                self.bit += 1;
                (value << 1) | u64::from(bit)
            })
        }

        fn unary(&mut self) -> u64 {
            let mut zeros = 0;
            while self.take(1) == 0 {
                zeros += 1;
            }
            zeros
        }
    }

    /// What the header of a frame says.
    #[derive(Debug)]
    struct FrameHeader {
        block: u64,
        rate_code: u64,
        /// The rate the header gives (`None`: the one of STREAMINFO).
        rate: Option<u64>,
        assignment: u64,
    }

    /// The header of the first frame, read by the RFC, and a reader on its
    /// first subframe.
    fn first_frame(bytes: &[u8]) -> (FrameHeader, Reader<'_>) {
        // `fLaC`, the metadata block header, the 34 bytes of STREAMINFO.
        let mut reader = Reader {
            bytes,
            bit: (4 + 4 + 34) * 8,
        };
        assert_eq!(reader.take(15), 0b111_1111_1111_1100, "sync code");
        assert_eq!(reader.take(1), 0, "fixed block size");
        let size_code = reader.take(4);
        let rate_code = reader.take(4);
        let assignment = reader.take(4);
        assert_eq!(reader.take(3), 0b100, "16 bits per sample");
        assert_eq!(reader.take(1), 0);
        let continuation = (reader.take(8) as u8).leading_ones().saturating_sub(1);
        for _ in 0..continuation {
            assert_eq!(reader.take(8) >> 6, 0b10, "coded number");
        }
        let block = match size_code {
            0b0110 => reader.take(8) + 1,
            0b0111 => reader.take(16) + 1,
            0b1000..=0b1111 => 256 << (size_code - 8),
            code => panic!("block size code {code:#06b}"),
        };
        let table = [
            88_200, 176_400, 192_000, 8_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 96_000,
        ];
        let rate = match rate_code {
            0 => None,
            1..=11 => Some(table[rate_code as usize - 1]),
            12 => Some(reader.take(8) * 1_000),
            13 => Some(reader.take(16)),
            14 => Some(reader.take(16) * 10),
            code => panic!("rate code {code:#06b}"),
        };
        reader.take(8); // CRC-8: claxon checks it in the round trips
        let header = FrameHeader {
            block,
            rate_code,
            rate,
            assignment,
        };
        (header, reader)
    }

    /// How a subframe is coded, as a decoder reads it.
    #[derive(Debug, PartialEq, Eq)]
    enum Coded {
        Constant,
        Verbatim,
        /// A fixed predictor and the Rice parameter of each partition.
        Fixed {
            order: u64,
            parameters: Vec<u64>,
        },
    }

    /// The coding of the first subframe of the first frame of a mono file.
    fn first_subframe(bytes: &[u8]) -> Coded {
        let (header, mut reader) = first_frame(bytes);
        assert_eq!(header.assignment, 0, "one channel");
        assert_eq!(reader.take(1), 0, "padding bit");
        let kind = reader.take(6);
        assert_eq!(reader.take(1), 0, "no wasted bits");
        match kind {
            0 => Coded::Constant,
            1 => Coded::Verbatim,
            0b00_1000..=0b00_1100 => {
                let order = kind & 0b111;
                reader.take(16 * order as u32); // warm-up samples
                assert_eq!(reader.take(2), 0, "Rice codes, 4-bit parameters");
                let partition_order = reader.take(4);
                let size = header.block >> partition_order;
                let parameters = (0..1u64 << partition_order)
                    .map(|index| {
                        let parameter = reader.take(4);
                        let count = if index == 0 { size - order } else { size };
                        for _ in 0..count {
                            reader.unary();
                            reader.take(parameter as u32);
                        }
                        parameter
                    })
                    .collect();
                Coded::Fixed { order, parameters }
            }
            kind => panic!("subframe type {kind:#08b}"),
        }
    }

    #[test]
    fn frame_numbers_are_coded_as_rfc_9639_says() {
        let coded = |number: u64| {
            let mut out = Bits::default();
            write_utf8_number(&mut out, number);
            assert_eq!(out.pending, 0);
            out.bytes
        };
        // Up to 21 bits, the coding is UTF-8's.
        let mut utf8 = [0; 4];
        for c in (0..0x11_0000).filter_map(char::from_u32) {
            let expected = c.encode_utf8(&mut utf8).as_bytes();
            assert_eq!(coded(u64::from(c)), expected, "{:#x}", u32::from(c));
        }
        // Then it goes on, up to 36 bits in 7 bytes.
        let longer: [(u64, &[u8]); 7] = [
            (0x1F_FFFF, &[0xF7, 0xBF, 0xBF, 0xBF]),
            (0x20_0000, &[0xF8, 0x88, 0x80, 0x80, 0x80]),
            (0x3FF_FFFF, &[0xFB, 0xBF, 0xBF, 0xBF, 0xBF]),
            (0x400_0000, &[0xFC, 0x84, 0x80, 0x80, 0x80, 0x80]),
            (0x7FFF_FFFF, &[0xFD, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF]),
            (0x8000_0000, &[0xFE, 0x82, 0x80, 0x80, 0x80, 0x80, 0x80]),
            (0xF_FFFF_FFFF, &[0xFE, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF]),
        ];
        for (number, expected) in longer {
            assert_eq!(coded(number), expected, "{number:#x}");
        }
    }

    #[test]
    fn every_frame_header_gives_the_rate() {
        // The RFC 9639 codes of the common rates.
        for (rate, code) in [
            (8_000, 0b0100),
            (16_000, 0b0101),
            (22_050, 0b0110),
            (24_000, 0b0111),
            (32_000, 0b1000),
            (44_100, 0b1001),
            (48_000, 0b1010),
            (96_000, 0b1011),
        ] {
            let (header, _) = first_frame(&encode_flac(&[1, 2, 3], 1, rate).unwrap());
            assert_eq!(
                (header.rate_code, header.rate),
                (code, Some(u64::from(rate))),
                "{rate} Hz"
            );
        }
        // Another rate: in tens of hertz after the header when it can be…
        for rate in [44_110, 655_350] {
            let (header, _) = first_frame(&encode_flac(&[1, 2, 3], 1, rate).unwrap());
            assert_eq!(header.rate, Some(u64::from(rate)));
        }
        // … else the frames refer to STREAMINFO.
        let (header, _) = first_frame(&encode_flac(&[1, 2, 3], 1, 11_025).unwrap());
        assert_eq!((header.rate_code, header.rate), (0, None));
    }

    /// A 64-frame block of the integer polynomial `f`.
    fn polynomial(f: impl Fn(i64) -> i64) -> Vec<i16> {
        (0..64).map(|n| i16::try_from(f(n)).unwrap()).collect()
    }

    /// Polynomials of degree 1 to 3, and the fixed order that predicts each
    /// exactly (order k is exact on polynomials of degree below k).
    fn polynomials() -> [(Vec<i16>, u64); 3] {
        [
            (polynomial(|n| 500 * n - 16_000), 2),
            (polynomial(|n| 30 * (n - 32) * (n - 32)), 3),
            (polynomial(|n| (n - 32).pow(3)), 4),
        ]
    }

    #[test]
    fn a_polynomial_takes_the_lowest_fixed_order_that_predicts_it_exactly() {
        let constant = encode_flac(&[7; 64], 1, 48_000).unwrap();
        assert_eq!(first_subframe(&constant), Coded::Constant);
        for (samples, order) in polynomials() {
            let coded = first_subframe(&encode_flac(&samples, 1, 48_000).unwrap());
            // A residual of zeros: one bit each.
            let expected = Coded::Fixed {
                order,
                parameters: vec![0],
            };
            assert_eq!(coded, expected);
        }
        let noise = encode_flac(&noise(64, 5), 1, 48_000).unwrap();
        assert_eq!(first_subframe(&noise), Coded::Verbatim);
    }

    #[test]
    fn the_planned_cost_is_what_the_subframe_writes() {
        // The Rice part is an estimate, exact for a residual of zeros; the
        // constant and verbatim codings are counted exactly.
        let mut blocks: Vec<(Vec<i16>, u32)> = polynomials()
            .into_iter()
            .map(|(samples, _)| (samples, BITS))
            .collect();
        blocks.push((vec![7; 64], BITS));
        blocks.push((noise(64, 5), BITS));
        // A side channel.
        blocks.push((noise(64, 6), BITS + 1));
        for (samples, bits) in blocks {
            let subframe = Subframe::plan(samples.iter().map(|s| i64::from(*s)).collect(), bits);
            let mut out = Bits::default();
            subframe.write(&mut out);
            let written = out.bytes.len() as u64 * 8 + u64::from(out.pending);
            assert_eq!(subframe.cost, written, "{:?}", subframe.coding);
        }
    }

    #[test]
    fn silence_next_to_noise_keeps_a_one_bit_rice_code() {
        // Partitioned Rice codes: the silent half does not pay the loud
        // half's parameter.
        let mut samples = vec![0; BLOCK_SIZE / 2];
        samples.extend(noise(BLOCK_SIZE / 2, 4).iter().map(|sample| sample >> 5));
        let coded = first_subframe(&encode_flac(&samples, 1, 48_000).unwrap());
        let Coded::Fixed {
            order: 0,
            parameters,
        } = &coded
        else {
            panic!("{coded:?}");
        };
        let (silent, loud) = parameters.split_at(parameters.len() / 2);
        assert!(!silent.is_empty(), "{coded:?}");
        assert!(
            silent.iter().all(|p| *p == 0) && loud.iter().all(|p| *p >= 7),
            "{coded:?}"
        );
    }

    #[test]
    fn no_rice_partition_is_left_empty() {
        // As libFLAC requires, every partition holds a residual sample. Here
        // partitions of one sample, the first one empty after the warm-up,
        // would be cheaper than two.
        let samples = [10_000, 10_000, 10_000, 26_000];
        let coded = first_subframe(&encode_flac(&samples, 1, 48_000).unwrap());
        assert!(
            matches!(&coded, Coded::Fixed { order: 1, parameters } if parameters.len() == 2),
            "{coded:?}"
        );
    }

    fn interleave(left: impl Fn(usize) -> i16, right: impl Fn(usize) -> i16) -> Vec<i16> {
        (0..BLOCK_SIZE).flat_map(|n| [left(n), right(n)]).collect()
    }

    #[test]
    fn each_stereo_coding_is_taken_when_it_is_the_cheapest() {
        let wobble: Vec<i16> = noise(BLOCK_SIZE, 8).iter().map(|s| s >> 6).collect();
        let cases = [
            // Two different constants: each channel on its own.
            (interleave(|_| 1_000, |_| -1_000), 0b0001),
            // A constant left: left and side (the side is the wobble).
            (interleave(|_| 1_000, |n| 1_000 + wobble[n]), 0b1000),
            (interleave(|n| 1_000 + wobble[n], |_| 1_000), 0b1001),
            // Opposite channels: the mid is silent.
            (interleave(|n| wobble[n], |n| -wobble[n]), 0b1010),
        ];
        for (samples, assignment) in cases {
            let bytes = encode_flac(&samples, 2, 48_000).unwrap();
            assert_eq!(first_frame(&bytes).0.assignment, assignment);
            assert_eq!(decode(&bytes).1, samples);
        }
    }

    /// Signals that exercise every subframe kind: runs (constant),
    /// slopes and curves (fixed orders), noise (verbatim), extremes.
    fn signal() -> impl Strategy<Value = Vec<i16>> {
        prop::collection::vec(
            prop_oneof![
                (any::<i16>(), 1usize..5_000).prop_map(|(value, len)| vec![value; len]),
                (any::<i16>(), -300i32..300, 1usize..5_000).prop_map(|(start, step, len)| {
                    (0..len)
                        .map(|n| (i32::from(start) + step * n as i32).clamp(-32_768, 32_767) as i16)
                        .collect()
                }),
                prop::collection::vec(any::<i16>(), 1..3_000),
                prop::collection::vec(
                    prop::sample::select(vec![i16::MIN, i16::MAX, 0, -1]),
                    1..3_000
                ),
                (1.0f32..32_000.0, 20.0f32..20_000.0, 1usize..5_000).prop_map(
                    |(amplitude, hz, len)| {
                        (0..len)
                            .map(|n| {
                                (amplitude
                                    * (std::f32::consts::TAU * hz * n as f32 / 48_000.0).sin())
                                    as i16
                            })
                            .collect()
                    }
                ),
            ],
            1..4,
        )
        .prop_map(|parts| parts.concat())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(160))]

        /// Whatever the signal and the channel count, the decoder reads
        /// back exactly what was encoded.
        #[test]
        fn any_signal_round_trips(samples in signal(), channels in 1usize..=3) {
            let frames = samples.len() / channels;
            let bytes = encode_flac(&samples, channels, 48_000).unwrap();
            let (info, decoded) = decode(&bytes);
            prop_assert_eq!(info.channels as usize, channels);
            prop_assert_eq!(info.samples, (frames > 0).then_some(frames as u64));
            prop_assert_eq!(&decoded[..], &samples[..frames * channels]);
        }
    }
}
