//! Whether a media file states its own duration.
//!
//! `ffprobe` deduces the duration of some files from what they hold: on a file
//! still being downloaded it then answers the length of the received part. Only
//! a duration written in the header of the file can be trusted before the end.

use std::io::{ErrorKind, Read, Result, Seek, SeekFrom};

/// Boxes read before an MP4 header is given up (a real one has about ten).
const MAX_MP4_BOXES: usize = 256;
/// Bytes that the first frame of an MP3 holds up to the end of its counts: its
/// header, what comes before the tag, and the longest tag.
const MP3_TAG_END: u64 = 4 + 32 + 18;

/// Whether the header of `input` states the duration `ffprobe` reports for it.
///
/// `format_name` is the container `ffprobe` found, and `received` the size of the
/// file before it was read. An unknown container, or a header that cannot be
/// read, states nothing.
pub fn declares_duration(
    format_name: Option<&str>,
    input: &mut (impl Read + Seek),
    received: u64,
) -> bool {
    match format_name {
        // Both keep their duration in their header, or `ffprobe` has none.
        Some("matroska,webm" | "flac") => true,
        Some("mp3") => mp3_declares(input).unwrap_or(false),
        Some(name) if name.split(',').any(|part| part == "mp4") => {
            mp4_declares(input, received).unwrap_or(false)
        }
        _ => false,
    }
}

/// An MP4 states its duration unless it is fragmented without an index of the
/// whole file: its length is then only known by reading every fragment.
///
/// A file can also hold one index per fragment: `ffprobe` then adds up the ones
/// it read, and the entries it read of an index not yet whole.
fn mp4_declares(input: &mut (impl Read + Seek), received: u64) -> Result<bool> {
    let mut offset = 0;
    let mut in_fragments = false;
    let mut fewest_entries = None;
    for _ in 0..MAX_MP4_BOXES {
        let found = match read_box(input, offset) {
            Ok(Some(found)) => found,
            Ok(None) => break,
            // The end of what is received.
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        };
        match &found.kind {
            b"moov" if !in_fragments && !has_child(input, &found, *b"mvex")? => {
                return Ok(found.end <= received);
            }
            b"sidx" if in_fragments || found.end > received => return Ok(false),
            b"sidx" => {
                let entries = index_entries(input, &found)?;
                fewest_entries = Some(fewest_entries.map_or(entries, |few: u16| few.min(entries)));
            }
            // A `styp` opens a segment: the index after it is its own.
            b"moof" | b"styp" => in_fragments = true,
            _ => {}
        }
        offset = found.end;
    }
    Ok(fewest_entries.is_some_and(|entries| entries > 1))
}

/// Number of fragments that a segment index covers.
fn index_entries(input: &mut (impl Read + Seek), index: &Mp4Box) -> Result<u16> {
    input.seek(SeekFrom::Start(index.content))?;
    let mut version = [0_u8; 4];
    input.read_exact(&mut version)?;
    // Track, time scale, first time and offset (64 bits in later versions) and a
    // reserved field.
    let before_count = if version[0] == 0 { 18 } else { 26 };
    input.seek(SeekFrom::Current(before_count))?;
    let mut count = [0_u8; 2];
    input.read_exact(&mut count)?;
    Ok(u16::from_be_bytes(count))
}

/// Position of an MP4 box.
pub(crate) struct Mp4Box {
    pub(crate) kind: [u8; 4],
    /// First byte after its header.
    pub(crate) content: u64,
    /// First byte after the box.
    pub(crate) end: u64,
}

/// Reads the header of the box at `offset`; `None` when its size is unusable.
pub(crate) fn read_box(input: &mut (impl Read + Seek), offset: u64) -> Result<Option<Mp4Box>> {
    read_box_before(input, offset, u64::MAX)
}

/// [`read_box`] in a parent that ends at `end`: a 64-bit size written past it
/// is unusable, and is not read.
fn read_box_before(
    input: &mut (impl Read + Seek),
    offset: u64,
    end: u64,
) -> Result<Option<Mp4Box>> {
    input.seek(SeekFrom::Start(offset))?;
    let mut header = [0_u8; 8];
    input.read_exact(&mut header)?;
    let [a, b, c, d, kind @ ..] = header;
    let mut size = u64::from(u32::from_be_bytes([a, b, c, d]));
    let mut length = 8;
    if size == 1 {
        if end.saturating_sub(offset) < 16 {
            return Ok(None);
        }
        let mut large = [0_u8; 8];
        input.read_exact(&mut large)?;
        size = u64::from_be_bytes(large);
        length = 16;
    }
    // A size of 0 means « until the end of the file »: nothing follows.
    if size < length {
        return Ok(None);
    }
    Ok(offset.checked_add(size).map(|end| Mp4Box {
        kind,
        content: offset + length,
        end,
    }))
}

/// Whether `parent` holds a `kind` box. A box that cannot be read to its end is
/// an error: it may hold anything.
///
/// Nothing past the end of `parent` is read: whether those bytes have arrived
/// changes nothing.
pub(crate) fn has_child(
    input: &mut (impl Read + Seek),
    parent: &Mp4Box,
    kind: [u8; 4],
) -> Result<bool> {
    let mut offset = parent.content;
    for _ in 0..MAX_MP4_BOXES {
        // A rest too short for the header of a box holds none, as in ffmpeg.
        if parent.end.saturating_sub(offset) < 8 {
            return Ok(false);
        }
        match read_box_before(input, offset, parent.end)? {
            Some(child) if child.kind == kind => return Ok(true),
            Some(child) => offset = child.end,
            None => break,
        }
    }
    Err(ErrorKind::InvalidData.into())
}

/// An MP3 states its duration in the tag of its first frame.
///
/// `ffprobe` ignores a tag without its number of frames. It also ignores one of
/// `Xing` or `Info` that gives fewer bytes than the file holds (the first of
/// several sounds put end to end). It then divides the size of the file by its
/// bit rate.
fn mp3_declares(input: &mut (impl Read + Seek)) -> Result<bool> {
    input.seek(SeekFrom::Start(0))?;
    let mut header = [0_u8; 10];
    input.read_exact(&mut header)?;
    let first_frame = match header {
        [b'I', b'D', b'3', _, _, flags, sizes @ ..] => {
            let size = sizes
                .iter()
                .fold(0_u64, |size, byte| (size << 7) | u64::from(byte & 0x7f));
            let footer = if flags & 0x10 == 0 { 0 } else { 10 };
            10 + size + footer
        }
        _ => 0,
    };
    let received = input.seek(SeekFrom::End(0))?.saturating_sub(first_frame);
    input.seek(SeekFrom::Start(first_frame))?;
    let mut frame = Vec::new();
    input.take(MP3_TAG_END).read_to_end(&mut frame)?;
    Ok(mp3_tag(&frame).is_some_and(|(frames, bytes)| {
        let bytes = u64::from(bytes);
        frames > 0 && (bytes == 0 || received <= bytes + bytes / 16)
    }))
}

/// Number of frames and of bytes (0 when unknown) that the tag of the first
/// frame of an MP3 gives: `VBRI`, or `Xing` and `Info` when they hold the
/// number of frames.
fn mp3_tag(frame: &[u8]) -> Option<(u32, u32)> {
    let [0xff, version, rates, mode, tag @ ..] = frame else {
        return None;
    };
    // Synchronization, then layer III; a version, a bit rate and a sample rate
    // that exist.
    if version & 0xe6 != 0xe2
        || version & 0x18 == 0x08
        || rates & 0xf0 == 0xf0
        || rates & 0x0c == 0x0c
    {
        return None;
    }
    // What comes before the tag depends on the version, 1 or a later one, and on
    // the channels. `VBRI` always has the same place.
    let side = match (version & 0x18 == 0x18, mode & 0xc0 == 0xc0) {
        (true, false) => 32,
        (true, true) | (false, false) => 17,
        (false, true) => 9,
    };
    match tag.get(side..)? {
        [b'X', b'i', b'n', b'g', counts @ ..] | [b'I', b'n', b'f', b'o', counts @ ..] => {
            let (flags, counts) = split_u32(counts)?;
            let (frames, counts) = split_u32(counts).filter(|_| flags & 1 == 1)?;
            let bytes = if flags & 2 == 2 {
                split_u32(counts)?.0
            } else {
                0
            };
            Some((frames, bytes))
        }
        _ => match tag.get(32..)? {
            // Version, delay and quality.
            [b'V', b'B', b'R', b'I', 0, 1, _, _, _, _, counts @ ..] => {
                let (bytes, counts) = split_u32(counts)?;
                Some((split_u32(counts)?.0, bytes))
            }
            _ => None,
        },
    }
}

fn split_u32(bytes: &[u8]) -> Option<(u32, &[u8])> {
    let (number, rest) = bytes.split_first_chunk()?;
    Some((u32::from_be_bytes(*number), rest))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::io::Cursor;

    use super::*;

    const MP4: Option<&str> = Some("mov,mp4,m4a,3gp,3g2,mj2");
    const MP3: Option<&str> = Some("mp3");
    /// Headers of an MP3 frame, in stereo.
    const MPEG1: [u8; 4] = [0xff, 0xfb, 0x90, 0x40];
    const MPEG2: [u8; 4] = [0xff, 0xf3, 0x90, 0x40];
    const MPEG2_5: [u8; 4] = [0xff, 0xe3, 0x90, 0x40];
    /// Mode of a frame in mono.
    const MONO: u8 = 0xc0;

    fn boxed(kind: [u8; 4], content: &[u8]) -> Vec<u8> {
        let size = u32::try_from(content.len() + 8).unwrap();
        [&size.to_be_bytes()[..], &kind, content].concat()
    }

    /// Same box with a 64-bit size.
    fn boxed_large(kind: [u8; 4], content: &[u8]) -> Vec<u8> {
        let size = u64::try_from(content.len() + 16).unwrap();
        [
            &1_u32.to_be_bytes()[..],
            &kind,
            &size.to_be_bytes(),
            content,
        ]
        .concat()
    }

    fn declares(format_name: Option<&str>, bytes: &[u8]) -> bool {
        let received = bytes.len() as u64;
        declares_duration(format_name, &mut Cursor::new(bytes), received)
    }

    /// Segment index of `entries` fragments.
    fn sidx(version: u8, entries: u16) -> Vec<u8> {
        let times = if version == 0 { 8 } else { 16 };
        let mut content = vec![version, 0, 0, 0];
        // Track, time scale, first time and offset, reserved field.
        content.extend_from_slice(&vec![0xff; 8 + times + 2]);
        content.extend_from_slice(&entries.to_be_bytes());
        content.extend_from_slice(&vec![0xff; usize::from(entries) * 12]);
        boxed(*b"sidx", &content)
    }

    fn fragmented_moov() -> Vec<u8> {
        boxed(
            *b"moov",
            &[boxed(*b"mvhd", b"x"), boxed(*b"mvex", b"")].concat(),
        )
    }

    fn id3(size: [u8; 4], flags: u8, content: &[u8]) -> Vec<u8> {
        [b"ID3\x04\x00", &[flags][..], &size, content].concat()
    }

    #[test]
    fn containers_that_state_their_duration_need_no_reading() {
        assert!(declares(Some("matroska,webm"), b""));
        assert!(declares(Some("flac"), b""));
        // The same bytes state it in their own container only.
        let movie = boxed(*b"moov", &boxed(*b"mvhd", b"x"));
        let [tag, ..] = tags(25, 5_000);
        for (container, bytes) in [(MP4, movie), (MP3, mp3(&tag))] {
            assert!(declares(container, &bytes));
            for other in [None, Some("mpegts"), Some("ogg"), Some("aac"), Some("wav")] {
                assert!(!declares(other, &bytes), "{other:?}");
            }
        }
    }

    #[test]
    fn a_plain_mp4_states_its_duration() {
        let moov = boxed(
            *b"moov",
            &[boxed(*b"mvhd", b"x"), boxed(*b"trak", b"")].concat(),
        );
        let file = [boxed(*b"ftyp", b"isom"), moov.clone()].concat();
        assert!(declares(MP4, &file));
        assert!(declares(
            MP4,
            &[boxed_large(*b"mdat", b"media"), moov].concat()
        ));
        assert!(declares(
            MP4,
            &boxed_large(*b"moov", &boxed(*b"mvhd", b"x"))
        ));
        assert!(!declares(Some("mp3"), &file));
    }

    #[test]
    fn a_fragmented_mp4_states_it_only_in_the_index_of_the_whole_file() {
        let fragment = [boxed(*b"moof", b""), boxed(*b"mdat", b"media")].concat();
        let file = |parts: &[&[u8]]| [&fragmented_moov(), &parts.concat()[..]].concat();
        assert!(!declares(MP4, &file(&[])));
        assert!(!declares(MP4, &file(&[&fragment])));
        for version in [0, 1] {
            let index = sidx(version, 30);
            assert!(declares(MP4, &file(&[&index])));
            assert!(declares(MP4, &file(&[&index, &fragment])));
            // One index per track.
            assert!(declares(MP4, &file(&[&index, &index, &fragment])));
            assert!(declares(MP4, &file(&[&sidx(version, 2), &fragment])));
            // The index of one fragment: the next ones have theirs.
            for lone in [sidx(version, 0), sidx(version, 1)] {
                assert!(!declares(MP4, &file(&[&lone, &fragment])));
                assert!(!declares(MP4, &file(&[&index, &lone, &fragment])));
                assert!(!declares(MP4, &file(&[&lone, &index, &fragment])));
            }
            assert!(!declares(MP4, &file(&[&fragment, &index])));
            assert!(!declares(MP4, &file(&[&index, &fragment, &index])));
            // A later segment, with its own index.
            let segment = boxed(*b"styp", b"msdh");
            assert!(declares(MP4, &file(&[&index, &segment, &fragment])));
            assert!(!declares(MP4, &file(&[&segment, &index, &fragment])));
            assert!(!declares(
                MP4,
                &file(&[&index, &segment, &index, &fragment])
            ));
            // The end of what is received, anywhere in the index.
            for cut in 0..index.len() {
                assert!(!declares(MP4, &file(&[&index[..cut]])), "cut at {cut}");
            }
            for cut in 0..8 {
                assert!(declares(MP4, &file(&[&index, &fragment[..cut]])));
            }
        }
        // A header after a fragment is not the one of the file.
        let late = boxed(*b"moov", &boxed(*b"mvhd", b"x"));
        assert!(!declares(MP4, &file(&[&fragment, &late])));
    }

    /// The file grows while `ffprobe` reads it: what came later is not in the
    /// duration it found.
    #[test]
    fn a_header_received_after_the_probe_states_nothing() {
        let index = [fragmented_moov(), sidx(0, 30)].concat();
        let moov = boxed(*b"moov", &boxed(*b"mvhd", b"x"));
        for header in [index, moov] {
            let whole = header.len() as u64;
            let file = [header, vec![0; 100]].concat();
            let declares = |received| {
                let mut file = Cursor::new(&file);
                declares_duration(MP4, &mut file, received)
            };
            for received in [0, whole - 1] {
                assert!(!declares(received));
            }
            for received in [whole, whole + 100, u64::MAX] {
                assert!(declares(received));
            }
        }
        // More bytes only tell more about an MP3.
        let [tag, ..] = tags(25, 5_000);
        assert!(declares_duration(MP3, &mut Cursor::new(mp3(&tag)), 0));
    }

    #[test]
    fn a_long_indexed_mp4_is_not_read_to_its_end() {
        let many = boxed(*b"free", b"").repeat(MAX_MP4_BOXES);
        let file = [fragmented_moov(), sidx(0, 2), many, sidx(0, 1)].concat();
        assert!(declares(MP4, &file));
    }

    #[test]
    fn a_header_that_cannot_be_read_states_nothing() {
        /// Fails once its bytes are read, unlike a file that just ends.
        struct Broken(Cursor<Vec<u8>>);
        impl Read for Broken {
            fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
                match self.0.read(buffer)? {
                    0 => Err(std::io::ErrorKind::PermissionDenied.into()),
                    count => Ok(count),
                }
            }
        }
        impl Seek for Broken {
            fn seek(&mut self, position: SeekFrom) -> Result<u64> {
                self.0.seek(position)
            }
        }
        let index = [fragmented_moov(), sidx(0, 30)].concat();
        assert!(declares(MP4, &index));
        for bytes in [Vec::new(), index] {
            let mut broken = Broken(Cursor::new(bytes));
            assert!(!declares_duration(MP4, &mut broken, 4_096));
            assert!(!declares_duration(MP3, &mut broken, 4_096));
        }
    }

    #[test]
    fn an_unreadable_mp4_states_nothing() {
        let moov = boxed(
            *b"moov",
            &[boxed(*b"mvhd", b"x"), boxed(*b"trak", b"")].concat(),
        );
        // Cut inside the header: the missing boxes may be `mvex`.
        for cut in 0..moov.len() {
            assert!(!declares(MP4, &moov[..cut]), "cut at {cut}");
        }
        for size in [0_u32, 1, 2, 7] {
            let bad = [&size.to_be_bytes()[..], b"free"].concat();
            assert!(!declares(MP4, &[bad.clone(), moov.clone()].concat()));
            assert!(!declares(MP4, &boxed(*b"moov", &bad)), "size {size}");
        }
        // A 64-bit size smaller than its own header, or past the last offset.
        for size in [15_u64, u64::MAX] {
            let bad = [&1_u32.to_be_bytes()[..], b"free", &size.to_be_bytes()].concat();
            assert!(!declares(
                MP4,
                &[boxed(*b"free", b""), bad, moov.clone()].concat()
            ));
        }
        // Too many boxes, at the top or inside the header.
        let many = boxed(*b"free", b"").repeat(MAX_MP4_BOXES);
        assert!(!declares(MP4, &[many.clone(), moov.clone()].concat()));
        assert!(!declares(MP4, &boxed(*b"moov", &many)));
        assert!(declares(MP4, &[many[8..].to_vec(), moov].concat()));
    }

    /// Bytes past the end of a box are not its own: they are not read, and
    /// whether they arrived changes nothing.
    #[test]
    fn a_child_is_looked_for_inside_its_parent_only() {
        let found = |bytes: &[u8]| {
            let mut input = Cursor::new(bytes);
            let parent = read_box(&mut input, 0).unwrap().unwrap();
            has_child(&mut input, &parent, *b"mvex").ok()
        };
        for (mvex, header) in [(boxed(*b"mvex", b""), 8), (boxed_large(*b"mvex", b""), 16)] {
            for inside in 0..=header {
                let content = [boxed(*b"mvhd", b"x"), mvex[..inside].to_vec()].concat();
                let moov = boxed(*b"moov", &content);
                let expected = match inside {
                    // Too short for the header of a box: it holds none, as in ffmpeg.
                    0..8 => Some(false),
                    // A 64-bit size past the end of the parent is not the one of
                    // this box.
                    _ if inside < header => None,
                    _ => Some(true),
                };
                let file = [moov.clone(), mvex[inside..].to_vec()].concat();
                assert_eq!(found(&file), expected, "{inside} of {header} bytes");
                assert_eq!(
                    found(&moov),
                    expected,
                    "{inside} of {header} bytes, received"
                );
            }
        }
    }

    /// First frame of an MP3, up to the end of its tag.
    fn mp3_frame(header: [u8; 4], side: usize, tag: &[u8]) -> Vec<u8> {
        [&header[..], &vec![0; side], tag].concat()
    }

    /// First frame in stereo of an MPEG 1 MP3: every tag has the same place.
    fn mp3(tag: &[u8]) -> Vec<u8> {
        mp3_frame(MPEG1, 32, tag)
    }

    /// `Xing` or `Info` tag, with its flags and its counts.
    fn xing(magic: [u8; 4], flags: u8, counts: &[u32]) -> Vec<u8> {
        let counts: Vec<u8> = counts.iter().flat_map(|n| n.to_be_bytes()).collect();
        [&magic[..], &[0, 0, 0, flags], &counts].concat()
    }

    fn vbri(version: u16, bytes: u32, frames: u32) -> Vec<u8> {
        [
            &b"VBRI"[..],
            &version.to_be_bytes(),
            &[0xff; 4],
            &bytes.to_be_bytes(),
            &frames.to_be_bytes(),
        ]
        .concat()
    }

    /// The tags that hold these counts.
    fn tags(frames: u32, bytes: u32) -> [Vec<u8>; 3] {
        [
            xing(*b"Xing", 0x0f, &[frames, bytes]),
            xing(*b"Info", 3, &[frames, bytes]),
            vbri(1, bytes, frames),
        ]
    }

    #[test]
    fn an_mp3_states_its_duration_in_its_first_frame() {
        for tag in tags(25, 5_000) {
            assert!(declares(MP3, &mp3(&tag)));
            // After a 129-byte ID3 tag (7 bits per byte), with a footer.
            let padding = vec![0_u8; 129 + 10];
            let file = [id3([0, 0, 1, 1], 0x10, &padding), mp3(&tag)].concat();
            assert!(declares(MP3, &file));
            // The end of what is received, anywhere in the frame.
            for cut in 0..mp3(&tag).len() {
                assert!(!declares(MP3, &mp3(&tag)[..cut]), "cut at {cut}");
            }
            // The same words inside the ID3 tag mean nothing.
            let inside = id3([0, 0, 1, 0x48], 0, &[mp3(&tag), vec![0; 200]].concat());
            assert!(!declares(MP3, &inside));
        }
        assert!(!declares(MP3, &[0_u8; 4096]));
        assert!(!declares(MP3, &mp3(&vbri(2, 5_000, 25))));
        for magic in [*b"Xing", *b"Info"] {
            // The number of frames is enough: no byte count follows.
            let file = [mp3(&xing(magic, 1, &[25])), vec![0, 0, 0, 1]].concat();
            assert!(declares(MP3, &file));
            for flags in [0, 2, 0xfe] {
                assert!(!declares(MP3, &mp3(&xing(magic, flags, &[25, 5_000]))));
            }
            assert!(!declares(MP3, &mp3(&xing(magic, 3, &[25]))));
        }
    }

    /// `ffprobe` finds the tag at one place, which the header of the frame tells.
    #[test]
    fn the_tag_of_an_mp3_is_read_where_the_frame_holds_it() {
        let mono = |[a, b, c, _]: [u8; 4]| [a, b, c, MONO];
        let frames = [
            (MPEG1, 32),
            (mono(MPEG1), 17),
            (MPEG2, 17),
            (mono(MPEG2), 9),
            (MPEG2_5, 17),
            (mono(MPEG2_5), 9),
        ];
        let [xing, _, vbri] = tags(25, 5_000);
        for (header, side) in frames {
            for place in [0, 9, 17, 31, 32, 33, 64] {
                let found = declares(MP3, &mp3_frame(header, place, &xing));
                assert_eq!(found, place == side, "{header:x?} at {place}");
                let found = declares(MP3, &mp3_frame(header, place, &vbri));
                assert_eq!(found, place == 32, "VBRI, {header:x?} at {place}");
            }
            // Dual channel, and joint stereo, are not mono.
            for mode in [0_u8, 0x80] {
                let [a, b, c, _] = header;
                let place = if b == 0xfb { 32 } else { 17 };
                assert!(declares(MP3, &mp3_frame([a, b, c, mode], place, &xing)));
            }
            // With a checksum.
            let [a, b, c, d] = header;
            assert!(declares(MP3, &mp3_frame([a, b & 0xfe, c, d], side, &xing)));
        }
        // Not the header of a layer III frame.
        for header in [
            [0xfe, 0xfb],
            [0xff, 0xdb],
            [0xff, 0xbb],
            [0xff, 0x7b],
            [0xff, 0xfd],
            [0xff, 0xff],
            [0xff, 0xf9],
        ] {
            let header = [header[0], header[1], 0x90, 0x40];
            assert!(!declares(MP3, &mp3_frame(header, 32, &xing)), "{header:x?}");
        }
        // A version, a bit rate or a sample rate that does not exist.
        for header in [[0xff, 0xeb, 0x90, 0x40], [0xff, 0xeb, 0x90, MONO]] {
            for place in [9, 17, 32] {
                assert!(!declares(MP3, &mp3_frame(header, place, &xing)));
            }
        }
        for (rates, exist) in [
            (0x00, true),
            (0xe8, true),
            (0xf0, false),
            (0xf8, false),
            (0x0c, false),
            (0x9c, false),
            (0xfc, false),
        ] {
            let frame = mp3_frame([0xff, 0xfb, rates, 0x40], 32, &xing);
            assert_eq!(declares(MP3, &frame), exist, "{rates:x}");
        }
    }

    /// `ffprobe` ignores a tag without its frames, then divides the size of the
    /// file by its bit rate.
    #[test]
    fn an_mp3_tag_without_frames_states_nothing() {
        for tag in tags(0, 5_000) {
            assert!(!declares(MP3, &mp3(&tag)));
        }
        for tag in tags(1, 5_000) {
            assert!(declares(MP3, &mp3(&tag)));
        }
    }

    /// `ffprobe` ignores the tag of a file that holds more than it says: it is
    /// the one of the first of several sounds put end to end.
    #[test]
    fn an_mp3_longer_than_its_tag_says_states_nothing() {
        for tag in tags(25, 1_600) {
            for lead in [Vec::new(), id3([0, 0, 0x10, 0], 0, &[0; 2_048])] {
                let received = |audio: usize| {
                    let mut file = [lead.clone(), mp3(&tag)].concat();
                    file.resize(lead.len() + audio, 0);
                    file
                };
                assert!(declares(MP3, &received(800)));
                assert!(declares(MP3, &received(1_600)));
                // A sixteenth more.
                assert!(declares(MP3, &received(1_700)));
                assert!(!declares(MP3, &received(1_701)));
                assert!(!declares(MP3, &received(100_000)));
            }
        }
        // No byte count.
        for tag in tags(25, 0) {
            let mut file = mp3(&tag);
            file.resize(100_000, 0);
            assert!(declares(MP3, &file));
        }
        for tag in tags(25, u32::MAX) {
            assert!(declares(MP3, &mp3(&tag)));
        }
    }

    #[test]
    fn the_size_of_an_id3_tag_is_read_exactly() {
        let [tag, ..] = tags(25, 5_000_000);
        // Right after the tag: a wrong size finds no frame there.
        for (size, length) in [([0, 0, 0, 5], 5), ([0, 1, 0, 0], 1 << 14)] {
            for (flags, footer) in [(0, 0), (0x10, 10)] {
                let body = vec![0_u8; length + footer];
                let file = [id3(size, flags, &body), mp3(&tag)].concat();
                assert!(declares(MP3, &file), "{size:?} {flags}");
            }
        }
    }
}
