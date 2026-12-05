//! Where an MP4 that still arrives can be entered.
//!
//! A piped input cannot be seeked: ffmpeg decodes it from its start, which takes
//! half a minute to reach the middle of a ten-minute video. A plain MP4 starts
//! with the place of each of its samples: ffmpeg skips to the right one. A
//! fragmented MP4 can be entered at any of its keyframes: ffmpeg is fed its
//! header, then only the bytes from the last keyframe at or before the position.
//!
//! The keyframes are those that the file tells: a file that lies about them
//! starts a window late, on the first true one.

use std::io::{Error, ErrorKind, Read, Result, Seek, SeekFrom};

use crate::declared_duration::{has_child, read_box, Mp4Box};

/// Largest `moov` or `moof` read (a real one has a few kilobytes).
const MAX_METADATA_BYTES: u64 = 1024 * 1024;
/// Most boxes read: two hours of half-second fragments have a fifth of it.
const MAX_BOXES: u32 = 200_000;
/// Longest header of a box.
const BOX_HEADER_BYTES: u64 = 16;
/// `sample_is_non_sync_sample` in the flags of a sample.
const NON_SYNC_SAMPLE: u32 = 0x0001_0000;
/// `base_data_offset_present` in the flags of a track fragment.
const BASE_DATA_OFFSET: u32 = 0x1;

/// A place where a fragmented MP4 can be entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FragmentCut {
    /// Length of the header of the file, needed before any fragment.
    ///
    /// It leaves out the index of a whole file, which tells where the fragments
    /// were before the cut.
    pub header_len: u64,
    /// Offset of the fragment to continue with: it starts with a keyframe.
    pub offset: u64,
    /// When the file starts, microseconds.
    ///
    /// Positions count from it, the dates in the file do not.
    pub start_us: i64,
}

/// Answer of [`CutSearch::advance`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CutState {
    /// The file can be entered here.
    Found(FragmentCut),
    /// The header of the file says where each sample is: ffmpeg jumps by itself.
    Indexed,
    /// The file has not reached the position yet.
    Waiting,
    /// The file cannot be entered for this position.
    Unusable,
}

/// Search of the place of a position in a file that grows.
#[derive(Clone, Debug)]
pub struct CutSearch {
    /// Position searched, microseconds from the start of the file.
    target_us: i128,
    /// Date where the file starts, microseconds.
    start_us: i64,
    /// Offset of the next box to read.
    position: u64,
    /// Number of boxes read.
    boxes: u32,
    header: Option<Header>,
    /// Offset of the last fragment that starts with a keyframe.
    keyframe: Option<u64>,
}

impl CutSearch {
    /// Searches the entry for `target_cs`, centiseconds from `start_us`, the
    /// date in microseconds where the file starts.
    ///
    /// The dates are read as ffmpeg reads them: moved by the edit list of their
    /// track.
    #[must_use]
    pub fn new(target_cs: u64, start_us: i64) -> Self {
        Self {
            target_us: i128::from(target_cs) * 10_000,
            start_us,
            position: 0,
            boxes: 0,
            header: None,
            keyframe: None,
        }
    }

    /// Reads what was added to `input` since the last call.
    ///
    /// `received` is the length of the file that can be read, and `finished`
    /// tells that it will not grow. The entry is only known once the file goes
    /// past the position: a later fragment could still start with a closer
    /// keyframe.
    pub fn advance(
        &mut self,
        input: &mut (impl Read + Seek),
        received: u64,
        finished: bool,
    ) -> CutState {
        match self.scan(input, received) {
            Ok(Some(state)) => state,
            Ok(None) if finished => self.entry(),
            Ok(None) => CutState::Waiting,
            Err(_) => CutState::Unusable,
        }
    }

    /// `None` when the end of what was received came before an answer.
    fn scan(&mut self, input: &mut (impl Read + Seek), received: u64) -> Result<Option<CutState>> {
        loop {
            if received.saturating_sub(self.position) < BOX_HEADER_BYTES {
                return Ok(None);
            }
            let Some(found) = read_box(input, self.position)? else {
                return Ok(Some(CutState::Unusable));
            };
            // Anything looks like a box: only the first one tells an MP4.
            if self.position == 0 && &found.kind != b"ftyp" {
                return Ok(Some(CutState::Unusable));
            }
            // Only the first header counts, as in ffmpeg.
            let header = &found.kind == b"moov" && self.header.is_none();
            if header || &found.kind == b"moof" {
                if found.end > received {
                    return Ok(None);
                }
                if header && !has_child(input, &found, *b"mvex")? {
                    return Ok(Some(CutState::Indexed));
                }
                let content = read_content(input, &found)?;
                if header {
                    let Some(header) = read_header(&content, found.end) else {
                        return Ok(Some(CutState::Unusable));
                    };
                    self.header = Some(header);
                } else if has_absolute_offset(&content) {
                    return Ok(Some(CutState::Unusable));
                } else if self.reach(&content)? {
                    return Ok(Some(self.entry()));
                }
            }
            self.position = found.end;
            self.boxes += 1;
            if self.boxes > MAX_BOXES {
                return Ok(Some(CutState::Unusable));
            }
        }
    }

    /// Takes the fragment at the current position into account; `true` when it
    /// lies past the target.
    fn reach(&mut self, moof: &[u8]) -> Result<bool> {
        let header = self.header.as_ref().ok_or_else(unreadable)?;
        let video = first_sample(moof, &header.video)?;
        let audio = match &header.audio {
            Some(track) => Some(first_sample(moof, track)?),
            None => None,
        };
        let past = |sample: &Sample| sample.time_us - i128::from(self.start_us) > self.target_us;
        if video.iter().chain(audio.iter().flatten()).any(past) {
            return Ok(true);
        }
        // The sound of a picture comes with it, or it may be before.
        let complete = audio.is_none_or(|sample| sample.is_some());
        if complete && video.is_some_and(|sample| sample.keyframe) {
            self.keyframe = Some(self.position);
        }
        Ok(false)
    }

    /// The best entry seen so far.
    fn entry(&self) -> CutState {
        let cut = || {
            Some(FragmentCut {
                header_len: self.header.as_ref()?.end,
                offset: self.keyframe?,
                start_us: self.start_us,
            })
        };
        cut().map_or(CutState::Unusable, CutState::Found)
    }
}

/// The header of a fragmented MP4, with the tracks that are played.
#[derive(Clone, Debug)]
struct Header {
    /// Offset of its end.
    end: u64,
    video: Track,
    audio: Option<Track>,
}

/// A track of a fragmented MP4.
#[derive(Clone, Debug)]
struct Track {
    id: u32,
    /// Ticks per second, never zero.
    timescale: u32,
    /// Flags of the samples that state none.
    default_flags: u32,
    /// Ticks taken off the dates of its samples, as its edit list tells.
    shift: i128,
}

/// First sample of a track in a fragment.
struct Sample {
    /// When it is shown, microseconds.
    time_us: i128,
    keyframe: bool,
}

fn unreadable() -> Error {
    Error::from(ErrorKind::InvalidData)
}

fn read_content(input: &mut (impl Read + Seek), found: &Mp4Box) -> Result<Vec<u8>> {
    let length = found.end.saturating_sub(found.content);
    if length > MAX_METADATA_BYTES {
        return Err(unreadable());
    }
    input.seek(SeekFrom::Start(found.content))?;
    let mut content = Vec::new();
    input.take(length).read_to_end(&mut content)?;
    Ok(content)
}

/// Reads a `moov` box; `None` without a video that can be entered.
fn read_header(moov: &[u8], end: u64) -> Option<Header> {
    // ffmpeg reads the clock of the file wherever it is.
    let clocks = children(moov).filter(|(kind, _)| kind == b"mvhd").count();
    if !only_where_read(moov, *b"mvhd", clocks) {
        return None;
    }
    let mut video = None;
    let mut audio = None;
    // As in ffmpeg, a track counts in the clock of the file read before it.
    let mut file_timescale = None;
    for (kind, content) in children(moov) {
        if &kind == b"mvhd" {
            file_timescale = after_dates(content);
        }
        if &kind != b"trak" {
            continue;
        }
        let trak = content;
        let Some(media) = child(trak, *b"mdia") else {
            continue;
        };
        // Samples that are not in a fragment would be looked for before the cut.
        if has_samples(media) {
            return None;
        }
        let played = match child(media, *b"hdlr").and_then(|handler| handler.get(8..12)) {
            Some(b"vide") => &mut video,
            Some(b"soun") => &mut audio,
            _ => continue,
        };
        if played.is_none() {
            *played = Some(read_track(moov, trak, media, file_timescale)?);
        }
    }
    Some(Header {
        end,
        video: video?,
        audio,
    })
}

/// Whether a `mdia` box lists samples.
fn has_samples(media: &[u8]) -> bool {
    let table = child(media, *b"minf").and_then(|content| child(content, *b"stbl"));
    table
        .into_iter()
        .flat_map(children)
        .filter(|(kind, _)| matches!(kind, b"stsz" | b"stz2"))
        .any(|(_, sizes)| u32_at(sizes, 8) != Some(0))
}

/// A track in the clock `file_timescale` of its file, if it has one.
fn read_track(
    moov: &[u8],
    trak: &[u8],
    media: &[u8],
    file_timescale: Option<u32>,
) -> Option<Track> {
    let id = after_dates(child(trak, *b"tkhd")?)?;
    let timescale = clock(after_dates(child(media, *b"mdhd")?)?)?;
    let default_flags = children(child(moov, *b"mvex")?)
        .filter(|(kind, _)| kind == b"trex")
        .find(|(_, defaults)| u32_at(defaults, 4) == Some(id))
        .and_then(|(_, defaults)| u32_at(defaults, 20))?;
    Some(Track {
        id,
        timescale,
        default_flags,
        shift: edit_shift(trak, timescale, file_timescale)?,
    })
}

/// Ticks that ffmpeg takes off the dates of a track: where its media starts,
/// less an empty edit that comes first. As in ffmpeg, the other edits do not
/// move the dates, and the last list of the track with a whole edit counts.
///
/// `None` for a list that ffmpeg refuses or that is not looked for where it is,
/// or one that needs the clock of the file when none was read before the track.
fn edit_shift(trak: &[u8], timescale: u32, file_timescale: Option<u32>) -> Option<i128> {
    let lists: Vec<&[u8]> = children(trak)
        .filter(|(kind, _)| kind == b"edts")
        .flat_map(|(_, edits)| children(edits))
        .filter(|(kind, _)| kind == b"elst")
        .map(|(_, list)| list)
        .collect();
    // ffmpeg reads a list anywhere in the track, and refuses an edit that
    // lasts less than zero in any of them.
    if !only_where_read(trak, *b"elst", lists.len())
        || lists
            .iter()
            .copied()
            .flat_map(edits)
            .any(|(duration, _)| duration < 0)
    {
        return None;
    }
    let Some(list) = lists.iter().rfind(|list| edits(list).next().is_some()) else {
        return Some(0);
    };
    let mut empty = 0;
    let mut start = 0;
    let mut first_media = 0;
    for (index, (duration, time)) in edits(list).take(2).enumerate() {
        if index == 0 && time == -1 {
            empty = duration;
            first_media = 1;
        } else if index == first_media {
            // Any other time below zero is not read.
            start = time.max(0);
        }
    }
    if empty == 0 && start == 0 {
        return Some(0);
    }
    // The empty edit counts in the clock of the file, rounded to the nearest
    // tick of the track. ffmpeg cannot date a track beyond 64 bits of ticks.
    let file_timescale = i128::from(clock(file_timescale?)?);
    let ticks = (empty * i128::from(timescale) + file_timescale / 2) / file_timescale;
    Some(start - i128::from(i64::try_from(ticks).ok()?))
}

/// The `(duration, media time)` edits of a list, as ffmpeg reads them: as many
/// as its length holds, whatever its count says, signed except a duration on
/// 32 bits.
fn edits(list: &[u8]) -> impl Iterator<Item = (i128, i128)> + '_ {
    let wide = list.first() == Some(&1);
    let size = if wide { 20 } else { 12 };
    let edits = list.get(8..).unwrap_or_default();
    edits.chunks_exact(size).filter_map(move |edit| {
        Some(if wide {
            (
                u64_at(edit, 0)?.cast_signed().into(),
                u64_at(edit, 8)?.cast_signed().into(),
            )
        } else {
            (
                u32_at(edit, 0)?.into(),
                u32_at(edit, 4)?.cast_signed().into(),
            )
        })
    })
}

/// Whether `kind` shows up in `content` only as the `read` boxes that are
/// looked for: ffmpeg reads such a box anywhere.
fn only_where_read(content: &[u8], kind: [u8; 4], read: usize) -> bool {
    content.windows(4).filter(|bytes| *bytes == kind).count() == read
}

/// A clock that ffmpeg reads as it is: ticks per second above zero, on 31 bits.
fn clock(ticks: u32) -> Option<u32> {
    (1..=i32::MAX.cast_unsigned())
        .contains(&ticks)
        .then_some(ticks)
}

/// Value that follows the creation and modification dates of a header box: on
/// 64 bits in its version 1 only, as ffmpeg reads them.
fn after_dates(header: &[u8]) -> Option<u32> {
    let dates = if *header.first()? == 1 { 16 } else { 8 };
    u32_at(header, 4 + dates)
}

/// Whether a fragment tells where its media is from the start of the file: in a
/// file that was cut, it would be looked for further than it is.
fn has_absolute_offset(moof: &[u8]) -> bool {
    children(moof)
        .filter(|(kind, _)| kind == b"traf")
        .filter_map(|(_, traf)| u32_at(child(traf, *b"tfhd")?, 0))
        .any(|flags| flags & BASE_DATA_OFFSET != 0)
}

/// First sample of `track` in a `moof` box; `None` when it holds none.
fn first_sample(moof: &[u8], track: &Track) -> Result<Option<Sample>> {
    for (_, traf) in children(moof).filter(|(kind, _)| kind == b"traf") {
        let header = child(traf, *b"tfhd").ok_or_else(unreadable)?;
        if u32_at(header, 4).ok_or_else(unreadable)? != track.id {
            continue;
        }
        for (_, run) in children(traf).filter(|(kind, _)| kind == b"trun") {
            if u32_at(run, 4).ok_or_else(unreadable)? > 0 {
                let sample = read_sample(traf, header, run, track);
                return sample.map(Some).ok_or_else(unreadable);
            }
        }
    }
    Ok(None)
}

/// First sample of a run that is not empty.
fn read_sample(traf: &[u8], header: &[u8], run: &[u8], track: &Track) -> Option<Sample> {
    let mut fields = Fields::new(header, 8);
    for flag in [0x2, 0x8, 0x10] {
        fields.skip(flag);
    }
    let default_flags = fields.take(0x20)?.unwrap_or(track.default_flags);

    let base = child(traf, *b"tfdt")?;
    let decoded = match base.first()? {
        0 => u64::from(u32_at(base, 4)?),
        _ => (u64::from(u32_at(base, 4)?) << 32) | u64::from(u32_at(base, 8)?),
    };

    let mut fields = Fields::new(run, 8);
    fields.skip(0x1);
    let first_flags = fields.take(0x4)?;
    fields.skip(0x100);
    fields.skip(0x200);
    let own_flags = fields.take(0x400)?;
    // Signed in both versions of the box, as ffmpeg reads it.
    let shown_after = fields.take(0x800)?.unwrap_or(0).cast_signed();
    let flags = first_flags.or(own_flags).unwrap_or(default_flags);
    let ticks = i128::from(decoded) + i128::from(shown_after) - track.shift;
    Some(Sample {
        // Always rounded down: two dates stay as far apart as they are.
        time_us: (ticks * 1_000_000).div_euclid(i128::from(track.timescale)),
        keyframe: flags & NON_SYNC_SAMPLE == 0,
    })
}

/// Optional fields of a box, of four bytes each, announced by its flags.
struct Fields<'a> {
    content: &'a [u8],
    flags: u32,
    at: usize,
}

impl<'a> Fields<'a> {
    /// Fields of `content` from the offset `at`.
    fn new(content: &'a [u8], at: usize) -> Self {
        Self {
            content,
            flags: u32_at(content, 0).unwrap_or(0),
            at,
        }
    }

    fn skip(&mut self, flag: u32) {
        if self.flags & flag != 0 {
            self.at += 4;
        }
    }

    /// `Some(None)` for a field that is not there, `None` for one cut short.
    fn take(&mut self, flag: u32) -> Option<Option<u32>> {
        if self.flags & flag == 0 {
            return Some(None);
        }
        let value = u32_at(self.content, self.at)?;
        self.at += 4;
        Some(Some(value))
    }
}

/// First `kind` box directly inside `content`.
fn child(content: &[u8], kind: [u8; 4]) -> Option<&[u8]> {
    children(content)
        .find(|(found, _)| *found == kind)
        .map(|(_, content)| content)
}

/// Boxes directly inside `content`, up to the first broken one.
fn children(content: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut rest = content;
    std::iter::from_fn(move || {
        let size = usize::try_from(u32_at(rest, 0)?).ok()?;
        let kind = rest.get(4..8)?.try_into().ok()?;
        let content = rest.get(8..size)?;
        rest = rest.get(size..)?;
        Some((kind, content))
    })
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let value = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(value.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    let value = bytes.get(at..at.checked_add(8)?)?;
    Some(u64::from_be_bytes(value.try_into().ok()?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::io::Cursor;

    use super::*;

    const VIDEO: u32 = 1;
    const AUDIO: u32 = 2;
    const TIMESCALE: u32 = 15_360;
    const KEY: u32 = 0x0200_0000;
    const DELTA: u32 = 0x0101_0000;

    fn boxed(kind: [u8; 4], content: &[u8]) -> Vec<u8> {
        let size = u32::try_from(8 + content.len()).unwrap();
        [&size.to_be_bytes()[..], &kind, content].concat()
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_be_bytes())
            .collect()
    }

    fn trak(id: u32, handler: [u8; 4], timescale: u32) -> Vec<u8> {
        edited_trak(id, handler, timescale, &[])
    }

    /// A track with its `edts` box.
    fn edited_trak(id: u32, handler: [u8; 4], timescale: u32, edits: &[u8]) -> Vec<u8> {
        let media = [
            boxed(*b"mdhd", &words(&[0, 0, 0, timescale, 0, 0])),
            boxed(
                *b"hdlr",
                &[&words(&[0, 0])[..], &handler, &[0; 12]].concat(),
            ),
        ]
        .concat();
        boxed(
            *b"trak",
            &[
                boxed(*b"tkhd", &words(&[0, 0, 0, id, 0])),
                edits.to_vec(),
                boxed(*b"mdia", &media),
            ]
            .concat(),
        )
    }

    /// `edts` box listing `(duration, media time)` edits, in 64 bits when `wide`.
    fn edit_list(wide: bool, entries: &[(u64, i64)]) -> Vec<u8> {
        let version = if wide { 0x0100_0000 } else { 0 };
        let mut list = words(&[version, u32::try_from(entries.len()).unwrap()]);
        for (duration, time) in entries {
            if wide {
                list.extend(duration.to_be_bytes());
                list.extend(time.to_be_bytes());
            } else {
                let time = i32::try_from(*time).unwrap().cast_unsigned();
                list.extend(words(&[u32::try_from(*duration).unwrap(), time]));
            }
            // Played at normal speed.
            list.extend(words(&[0x0001_0000]));
        }
        boxed(*b"edts", &boxed(*b"elst", &list))
    }

    /// [`header`] with a clock of `ticks` per second for the file, and an edit
    /// list on each track.
    fn edited_header(ticks: u32, video: &[u8], audio: &[u8]) -> Vec<u8> {
        let moov = [
            boxed(
                *b"mvhd",
                &words(&[&[0, 0, 0, ticks][..], &[0; 21]].concat()),
            ),
            edited_trak(AUDIO, *b"soun", 48_000, audio),
            edited_trak(VIDEO, *b"vide", TIMESCALE, video),
            boxed(*b"mvex", &[trex(AUDIO, KEY), trex(VIDEO, DELTA)].concat()),
        ]
        .concat();
        [boxed(*b"ftyp", b"isom\0\0\x02\0"), boxed(*b"moov", &moov)].concat()
    }

    fn trex(id: u32, flags: u32) -> Vec<u8> {
        boxed(*b"trex", &words(&[0, id, 1, 0, 0, flags]))
    }

    fn silent_tracks() -> Vec<u8> {
        [
            trak(VIDEO, *b"vide", TIMESCALE),
            boxed(*b"mvex", &trex(VIDEO, DELTA)),
        ]
        .concat()
    }

    /// `ftyp` and `moov`, with the sound before the video.
    fn header() -> Vec<u8> {
        let moov = [
            boxed(*b"mvhd", &words(&[0; 25])),
            trak(AUDIO, *b"soun", 48_000),
            trak(VIDEO, *b"vide", TIMESCALE),
            boxed(*b"mvex", &[trex(AUDIO, KEY), trex(VIDEO, DELTA)].concat()),
        ]
        .concat();
        [boxed(*b"ftyp", b"isom\0\0\x02\0"), boxed(*b"moov", &moov)].concat()
    }

    /// `tfdt` of a track fragment, 64 bits as ffmpeg writes it.
    fn tfdt(time: u64) -> Vec<u8> {
        boxed(
            *b"tfdt",
            &[&words(&[0x0100_0000])[..], &time.to_be_bytes()].concat(),
        )
    }

    /// Track fragment as ffmpeg writes it: the flags of the first sample apart.
    fn traf(id: u32, time: u64, first_flags: u32, shown_after: u32) -> Vec<u8> {
        boxed(
            *b"traf",
            &[
                boxed(*b"tfhd", &words(&[0x0002_0038, id, 512, 1_000, DELTA])),
                tfdt(time),
                boxed(
                    *b"trun",
                    &words(&[0x0000_0a05, 2, 100, first_flags, 900, shown_after, 800, 0]),
                ),
            ]
            .concat(),
        )
    }

    fn sound(seconds: u32) -> Vec<u8> {
        traf(AUDIO, u64::from(seconds) * 48_000, KEY, 0)
    }

    fn moof(trafs: &[Vec<u8>]) -> Vec<u8> {
        boxed(
            *b"moof",
            &[boxed(*b"mfhd", &words(&[0, 1])), trafs.concat()].concat(),
        )
    }

    /// One fragment whose video starts at `seconds`, with its media.
    fn fragment(seconds: f64, first_flags: u32) -> Vec<u8> {
        let ticks = (seconds * f64::from(TIMESCALE)).round() as u64;
        [
            moof(&[
                traf(VIDEO, ticks, first_flags, 0),
                traf(AUDIO, (seconds * 48_000.0) as u64, KEY, 0),
            ]),
            boxed(*b"mdat", &[7; 64]),
        ]
        .concat()
    }

    /// A file of half-second fragments, with a keyframe every `gop` fragments.
    /// Returns it with the offset of each fragment.
    fn file(fragments: usize, gop: usize) -> (Vec<u8>, Vec<u64>) {
        let mut bytes = header();
        let mut offsets = Vec::new();
        for index in 0..fragments {
            offsets.push(bytes.len() as u64);
            let flags = if index % gop == 0 { KEY } else { DELTA };
            bytes.extend(fragment(index as f64 / 2.0, flags));
        }
        (bytes, offsets)
    }

    fn search(bytes: &[u8], target_cs: u64, finished: bool) -> CutState {
        CutSearch::new(target_cs, 0).advance(&mut Cursor::new(bytes), bytes.len() as u64, finished)
    }

    fn found(offset: u64) -> CutState {
        CutState::Found(FragmentCut {
            header_len: header().len() as u64,
            offset,
            start_us: 0,
        })
    }

    #[test]
    fn the_last_keyframe_before_the_position_is_the_entry() {
        // Keyframes at 0, 2, 4, 6 and 8 s.
        let (bytes, offsets) = file(20, 4);
        assert_eq!(search(&bytes, 500, false), found(offsets[8]));
        assert_eq!(search(&bytes, 599, false), found(offsets[8]));
        assert_eq!(search(&bytes, 600, false), found(offsets[12]));
        assert_eq!(search(&bytes, 30, false), found(offsets[0]));
    }

    #[test]
    fn a_position_not_reached_yet_waits_and_the_search_goes_on() {
        let (bytes, offsets) = file(20, 4);
        let mut search = CutSearch::new(450, 0);
        let mut input = Cursor::new(&bytes);
        for index in [2, 5, 9] {
            assert_eq!(
                search.advance(&mut input, offsets[index], false),
                CutState::Waiting,
                "fragment {index}"
            );
        }
        // Cut inside the fragment that goes past the position.
        assert_eq!(
            search.advance(&mut input, offsets[10] + 40, false),
            CutState::Waiting
        );
        assert_eq!(
            search.advance(&mut input, offsets[11], false),
            found(offsets[8])
        );
    }

    #[test]
    fn only_the_received_bytes_are_read() {
        let (bytes, offsets) = file(20, 4);
        for received in [
            0,
            7,
            15,
            16,
            40,
            offsets[0] - 1,
            offsets[0] + 20,
            offsets[3] + 20,
        ] {
            let state = CutSearch::new(100, 0).advance(&mut Cursor::new(&bytes), received, false);
            assert_eq!(state, CutState::Waiting, "{received} bytes");
        }
    }

    #[test]
    fn a_finished_file_is_entered_at_its_last_keyframe() {
        // Keyframes at 0, 2 and 4 s; the file ends at 5 s.
        let (bytes, offsets) = file(10, 4);
        assert_eq!(search(&bytes, 480, false), CutState::Waiting);
        assert_eq!(search(&bytes, 480, true), found(offsets[8]));
        assert_eq!(search(&bytes, 99_999, true), found(offsets[8]));
    }

    #[test]
    fn a_position_before_the_first_keyframe_has_no_entry() {
        let mut bytes = [header(), fragment(0.0, DELTA)].concat();
        let first = bytes.len() as u64;
        bytes.extend([fragment(1.0, KEY), fragment(2.0, KEY)].concat());
        assert_eq!(search(&bytes, 99, false), CutState::Unusable);
        assert_eq!(search(&bytes, 99, true), CutState::Unusable);
        assert_eq!(search(&bytes, 100, false), found(first));
    }

    /// ffmpeg moves the dates of a track by its edit list: a video with B-frames
    /// shows its first picture at zero, a sound may start late.
    #[test]
    fn the_dates_are_read_after_the_edit_lists() {
        // Each picture is shown 0.125 s after it is decoded.
        let shown_late = |seconds: u32, flags| {
            let video = traf(VIDEO, u64::from(seconds * TIMESCALE), flags, TIMESCALE / 8);
            [moof(&[video, sound(seconds)]), boxed(*b"mdat", &[1])].concat()
        };
        let body = [shown_late(0, KEY), shown_late(2, KEY), shown_late(9, DELTA)];
        let pictures = edit_list(false, &[(9_000, i64::from(TIMESCALE / 8))]);
        let found = |head: &[u8], index: usize| {
            let before: usize = body[..index].iter().map(Vec::len).sum();
            CutState::Found(FragmentCut {
                header_len: head.len() as u64,
                offset: (head.len() + before) as u64,
                start_us: 0,
            })
        };
        let head = edited_header(1_000, &pictures, &[]);
        let bytes = [head.clone(), body.concat()].concat();
        assert_eq!(search(&bytes, 199, false), found(&head, 0));
        assert_eq!(search(&bytes, 200, false), found(&head, 1));
        assert_eq!(search(&bytes, 899, false), found(&head, 1));
        assert_eq!(search(&bytes, 900, false), CutState::Waiting);
        // Without its list, the keyframe at 2 s is shown at 2.125 s.
        let bytes = [header(), body.concat()].concat();
        assert_eq!(search(&bytes, 200, false), found(&header(), 0));
        // The sound starts 1.5 s late: the fragment at 2 s ends at 3.5 s.
        let sound = edit_list(true, &[(1_500, -1), (9_000, 0)]);
        let head = edited_header(1_000, &pictures, &sound);
        let bytes = [head.clone(), body.concat()].concat();
        assert_eq!(search(&bytes, 349, false), found(&head, 0));
        assert_eq!(search(&bytes, 350, false), found(&head, 1));
    }

    /// A list whose dates need a clock that ffmpeg does not read as it is.
    #[test]
    fn a_track_whose_edit_list_cannot_be_read_is_unusable() {
        let pictures = edit_list(false, &[(9_000, i64::from(TIMESCALE / 8))]);
        let (_, offsets) = file(20, 4);
        let body = file(20, 4).0[offsets[0] as usize..].to_vec();
        let entry = |head: Vec<u8>| search(&[head, body.clone()].concat(), 300, false);
        let mvhd = |ticks| {
            boxed(
                *b"mvhd",
                &words(&[&[0, 0, 0, ticks][..], &[0; 21]].concat()),
            )
        };
        let moov = |boxes: &[Vec<u8>]| {
            let mut moov = boxes.concat();
            moov.extend(boxed(
                *b"mvex",
                &[trex(AUDIO, KEY), trex(VIDEO, DELTA)].concat(),
            ));
            [boxed(*b"ftyp", b"isom\0\0\x02\0"), boxed(*b"moov", &moov)].concat()
        };
        let sound = || edited_trak(AUDIO, *b"soun", 48_000, &[]);
        // A clock of the file on 31 bits is read; ffmpeg replaces any other.
        let largest = i32::MAX.cast_unsigned();
        assert!(matches!(
            entry(edited_header(largest, &pictures, &[])),
            CutState::Found(_)
        ));
        for ticks in [0, largest + 1] {
            assert_eq!(
                entry(edited_header(ticks, &pictures, &[])),
                CutState::Unusable
            );
        }
        // The clock of the file comes after the track: ffmpeg does not move it.
        let video = edited_trak(VIDEO, *b"vide", TIMESCALE, &pictures);
        let late_clock = moov(&[sound(), video, mvhd(1_000)]);
        assert_eq!(entry(late_clock), CutState::Unusable);
        // The same for the clock of the track.
        for ticks in [0, largest + 1] {
            let video = edited_trak(VIDEO, *b"vide", ticks, &[]);
            assert_eq!(
                entry(moov(&[mvhd(1_000), sound(), video])),
                CutState::Unusable
            );
        }
        // ffmpeg reads a list anywhere in the track, and the clock of the file
        // anywhere before it: elsewhere than where they are looked for, they
        // make the file unusable.
        let inside = |boxes: &[Vec<u8>]| edited_trak(VIDEO, *b"vide", TIMESCALE, &boxes.concat());
        let video = inside(std::slice::from_ref(&pictures));
        let read = entry(moov(&[mvhd(1_000), sound(), video.clone()]));
        assert!(matches!(read, CutState::Found(_)), "{read:?}");
        for video in [
            inside(&[boxed(*b"elst", &pictures[16..])]),
            inside(&[boxed(*b"udta", &pictures)]),
            inside(&[mvhd(2_000), pictures.clone()]),
        ] {
            assert_eq!(
                entry(moov(&[mvhd(1_000), sound(), video])),
                CutState::Unusable
            );
        }
        let nested = boxed(*b"udta", &mvhd(2_000));
        assert_eq!(
            entry(moov(&[mvhd(1_000), nested, sound(), video])),
            CutState::Unusable
        );
    }

    /// What each list takes off the dates, in ticks of a track of 15 360 per
    /// second, in a file of 1 000 per second.
    #[test]
    fn an_edit_list_shifts_the_dates_as_ffmpeg_does() {
        let shift = |list: Vec<u8>, file| edit_shift(&list, TIMESCALE, file);
        let clock = Some(1_000);
        for wide in [false, true] {
            let list = |entries: &[(u64, i64)]| edit_list(wide, entries);
            // The media starts after its first ticks: B-frames, or the priming
            // of a sound.
            assert_eq!(shift(list(&[(9_000, 1_920)]), clock), Some(1_920));
            // An empty edit comes first: 1.5 s in the clock of the file.
            let late = (1_500, -1);
            assert_eq!(shift(list(&[late, (9_000, 0)]), clock), Some(-23_040));
            assert_eq!(
                shift(list(&[late, (9_000, 1_920)]), clock),
                Some(1_920 - 23_040)
            );
            assert_eq!(shift(list(&[late]), clock), Some(-23_040));
            // Only the first edit with media counts.
            let first = list(&[(9_000, 1_920), (9_000, 99)]);
            assert_eq!(shift(first, clock), Some(1_920));
            let after = list(&[late, late, (9_000, 99)]);
            assert_eq!(shift(after, clock), Some(-23_040));
            // A media time below zero is not a start.
            assert_eq!(shift(list(&[(9_000, -2)]), clock), Some(0));
            // Rounded to the nearest tick of the track: 1/7 s is 2 194.3 ticks,
            // 2/7 s is 4 388.6.
            assert_eq!(shift(list(&[(1, -1)]), Some(7)), Some(-2_194));
            assert_eq!(shift(list(&[(2, -1)]), Some(7)), Some(-4_389));
            // Without a clock of the file that ffmpeg reads as it is, only a
            // list that moves nothing is read.
            for file in [None, Some(0), Some(0x8000_0000)] {
                assert_eq!(shift(list(&[(9_000, 1_920)]), file), None);
                assert_eq!(shift(list(&[(1_500, -1)]), file), None);
                assert_eq!(shift(list(&[(9_000, 0)]), file), Some(0));
                assert_eq!(shift(list(&[]), file), Some(0));
            }
            let largest = Some(i32::MAX.cast_unsigned());
            assert_eq!(shift(list(&[(1, -1)]), largest), Some(0));
            // The length of the list tells how many edits it holds, whatever
            // its count says.
            let mut counted = list(&[late, (9_000, 1_920)]);
            for count in [0, 1, 9] {
                counted[23] = count;
                assert_eq!(shift(counted.clone(), clock), Some(1_920 - 23_040));
            }
            // An edit cut short is not read.
            let mut edits = counted[16..].to_vec();
            edits.truncate(edits.len() - 4);
            let cut = boxed(*b"edts", &boxed(*b"elst", &edits));
            assert_eq!(shift(cut, clock), Some(-23_040));
            // The last list of the track counts.
            let elst = |entries: &[(u64, i64)]| list(entries)[8..].to_vec();
            let lists = [elst(&[(9_000, 99)]), elst(&[(9_000, 1_920)])].concat();
            assert_eq!(shift(boxed(*b"edts", &lists), clock), Some(1_920));
            let boxes = [list(&[(9_000, 99)]), list(&[(9_000, 1_920)])].concat();
            assert_eq!(shift(boxes, clock), Some(1_920));
            // Unless it has no whole edit: the one before it stays.
            let whole = list(&[(9_000, 0)])[16..].to_vec();
            let short = whole.len() - 1;
            for last in [&whole[..0], &whole[..4], &whole[..8], &whole[..short]] {
                let lists = [elst(&[late, (9_000, 0)]), boxed(*b"elst", last)].concat();
                assert_eq!(shift(boxed(*b"edts", &lists), clock), Some(-23_040));
                let alone = boxed(*b"edts", &boxed(*b"elst", last));
                assert_eq!(shift(alone, clock), Some(0));
            }
        }
        // ffmpeg refuses an edit that lasts less than zero, on 64 bits, wherever
        // it is in the track: as a third edit, or in a list replaced later.
        let wide = |entries: &[(u64, i64)]| edit_list(true, entries);
        let read = |list: Vec<u8>| edit_shift(&list, TIMESCALE, clock);
        let below = 1 << 63;
        assert_eq!(read(wide(&[(below, -1)])), None);
        assert_eq!(read(wide(&[(1_500, -1), (9_000, 0), (u64::MAX, 0)])), None);
        let lists = [&wide(&[(below, 0)])[8..], &wide(&[(9_000, 1_920)])[8..]].concat();
        assert_eq!(read(boxed(*b"edts", &lists)), None);
        // From zero to the largest, it is read.
        let largest = below - 1;
        assert_eq!(read(wide(&[(0, 1_920)])), Some(1_920));
        assert_eq!(read(wide(&[(largest, 1_920)])), Some(1_920));
        // Beyond 64 bits of ticks, ffmpeg cannot date the track.
        let rescaled = |file| edit_shift(&wide(&[(largest, -1)]), TIMESCALE, Some(file));
        assert_eq!(rescaled(TIMESCALE), Some(-i128::from(i64::MAX)));
        assert_eq!(rescaled(TIMESCALE - 1), None);
        // Half a tick is one: 0.5 is 1, 1.5 is 2.
        let half = |duration| edit_shift(&wide(&[(duration, -1)]), TIMESCALE, Some(2 * TIMESCALE));
        assert_eq!(half(1), Some(-1));
        assert_eq!(half(3), Some(-2));
        // No list, or a box without one.
        assert_eq!(edit_shift(b"", TIMESCALE, None), Some(0));
        assert_eq!(edit_shift(&boxed(*b"edts", b""), TIMESCALE, None), Some(0));
    }

    /// As in ffmpeg, only a header box of version 1 has its dates on 64 bits.
    #[test]
    fn a_header_box_above_version_one_is_read_as_version_zero() {
        let pictures = edit_list(false, &[(1_500, -1), (9_000, 0)]);
        let (bytes, offsets) = file(20, 4);
        let body = &bytes[offsets[0] as usize..];
        let entry = |head: &[u8]| search(&[head, body].concat(), 300, false);
        let head = edited_header(1_000, &pictures, &[]);
        let expected = entry(&head);
        assert!(matches!(expected, CutState::Found(_)), "{expected:?}");
        // The clock of the file and the number of each track.
        let versions: Vec<usize> = head
            .windows(4)
            .enumerate()
            .filter(|(_, kind)| *kind == b"mvhd" || *kind == b"tkhd")
            .map(|(at, _)| at + 4)
            .collect();
        assert_eq!(versions.len(), 3);
        let mut versioned = head;
        for at in versions {
            versioned[at] = 2;
        }
        assert_eq!(entry(&versioned), expected);
    }

    /// Dates far from zero are compared without overflow.
    #[test]
    fn a_date_far_from_zero_is_read_whole() {
        let far = |time: u64, start_us| {
            let video = [
                boxed(*b"tfhd", &words(&[0x0002_0000, VIDEO])),
                tfdt(time),
                boxed(*b"trun", &words(&[0x4, 1, KEY])),
            ]
            .concat();
            let video = boxed(*b"traf", &video);
            let file = [header(), moof(&[video, sound(0)])].concat();
            CutSearch::new(0, start_us).advance(&mut Cursor::new(&file), file.len() as u64, true)
        };
        // Past the position at once: nothing comes before it.
        assert_eq!(far(u64::MAX, 0), CutState::Unusable);
        // The file starts an hour after zero: the position counts from there.
        assert_eq!(
            far(3_600 * u64::from(TIMESCALE), 3_600_000_000),
            CutState::Found(FragmentCut {
                header_len: header().len() as u64,
                offset: header().len() as u64,
                start_us: 3_600_000_000,
            })
        );
    }

    #[test]
    fn a_keyframe_is_dated_when_it_is_shown() {
        // Decoded at 2 s, shown 0.5 s later.
        let late = traf(VIDEO, u64::from(2 * TIMESCALE), KEY, TIMESCALE / 2);
        let late = moof(&[late, sound(2)]);
        let mut bytes = [header(), fragment(0.0, KEY)].concat();
        let offset = bytes.len() as u64;
        bytes.extend([late, boxed(*b"mdat", &[1]), fragment(9.0, DELTA)].concat());
        assert_eq!(search(&bytes, 249, false), found(header().len() as u64));
        assert_eq!(search(&bytes, 250, false), found(offset));
    }

    /// Both versions of `trun` are read as ffmpeg reads them: the offset of a
    /// picture has a sign.
    #[test]
    fn a_negative_offset_moves_a_keyframe_back() {
        let shown_before = (TIMESCALE / 2).cast_signed().wrapping_neg().cast_unsigned();
        for version in [0x0000_0a05, 0x0100_0a05] {
            let run = boxed(*b"trun", &words(&[version, 1, 100, KEY, 900, shown_before]));
            let early = boxed(
                *b"traf",
                &[
                    boxed(*b"tfhd", &words(&[0x0002_0038, VIDEO, 512, 1_000, DELTA])),
                    tfdt(u64::from(2 * TIMESCALE)),
                    run,
                ]
                .concat(),
            );
            let early = moof(&[early, sound(0)]);
            let mut bytes = [header(), fragment(0.0, KEY)].concat();
            let offset = bytes.len() as u64;
            bytes.extend([early, boxed(*b"mdat", &[1]), fragment(9.0, DELTA)].concat());
            assert_eq!(search(&bytes, 149, false), found(header().len() as u64));
            assert_eq!(search(&bytes, 150, false), found(offset));
        }
    }

    /// Whether the second fragment, `middle`, is seen as a keyframe at 2 s;
    /// `None` when it makes the file unusable.
    fn enters_at(middle: &[Vec<u8>]) -> Option<bool> {
        let mut bytes = [header(), fragment(0.0, KEY)].concat();
        let offset = bytes.len() as u64;
        bytes.extend(
            [
                moof(&[boxed(*b"traf", &middle.concat()), sound(2)]),
                boxed(*b"mdat", &[1]),
                fragment(9.0, DELTA),
            ]
            .concat(),
        );
        match search(&bytes, 300, false) {
            CutState::Unusable => None,
            state if state == found(offset) => Some(true),
            state if state == found(header().len() as u64) => Some(false),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_flags_of_a_sample_come_from_the_closest_place() {
        let time = || tfdt(u64::from(2 * TIMESCALE));
        let bare_run = || boxed(*b"trun", &words(&[0, 1]));
        // Track defaults: the video samples are not keyframes.
        let plain = boxed(*b"tfhd", &words(&[0x0002_0000, VIDEO]));
        assert_eq!(enters_at(&[plain.clone(), time(), bare_run()]), Some(false));
        // Fragment defaults, after every optional field.
        for (flags, fields) in [(0x0002_0020, vec![KEY]), (0x0002_003a, vec![1, 2, 3, KEY])] {
            let own = boxed(*b"tfhd", &words(&[&[flags, VIDEO][..], &fields].concat()));
            assert_eq!(
                enters_at(&[own, time(), bare_run()]),
                Some(true),
                "{flags:x}"
            );
        }
        // Flags of the sample itself, after its duration and size.
        for (flags, fields) in [
            (0x400, vec![KEY]),
            (0x701, vec![100, 512, 900, KEY]),
            (0xf01, vec![100, 512, 900, KEY, 0]),
        ] {
            let run = boxed(*b"trun", &words(&[&[flags, 1][..], &fields].concat()));
            assert_eq!(
                enters_at(&[plain.clone(), time(), run]),
                Some(true),
                "{flags:x}"
            );
        }
        // The flags of the first sample win over the fragment's.
        let key = boxed(*b"tfhd", &words(&[0x0002_0020, VIDEO, KEY]));
        let first = boxed(*b"trun", &words(&[0x5, 1, 100, DELTA]));
        assert_eq!(enters_at(&[key, time(), first]), Some(false));
    }

    /// ffmpeg may play it, at a date that is not known here.
    #[test]
    fn a_fragment_that_cannot_be_dated_is_unusable() {
        let time = || tfdt(u64::from(2 * TIMESCALE));
        let key = || boxed(*b"tfhd", &words(&[0x0002_0020, VIDEO, KEY]));
        let run = |values: &[u32]| boxed(*b"trun", &words(values));
        assert_eq!(enters_at(&[key(), run(&[0, 1])]), None, "no date");
        let short = run(&[0x5, 1, 100]);
        assert_eq!(enters_at(&[key(), time(), short]), None, "cut short");
        assert_eq!(enters_at(&[key(), time(), run(&[0])]), None, "no count");
        // A fragment without a sample starts with nothing, dated or not.
        assert_eq!(enters_at(&[key(), time(), run(&[0, 0])]), Some(false));
        assert_eq!(enters_at(&[key(), time()]), Some(false));
        // The first run with a sample is the start.
        let empty = run(&[0x4, 0, DELTA]);
        assert_eq!(enters_at(&[key(), time(), empty, run(&[0, 1])]), Some(true));
    }

    /// What is before the entry is not fed: it must not hold the sound of what
    /// comes after.
    #[test]
    fn a_fragment_without_its_sound_is_not_an_entry() {
        let picture = |seconds: u32| {
            let video = traf(VIDEO, u64::from(seconds * TIMESCALE), KEY, 0);
            [moof(&[video]), boxed(*b"mdat", &[1])].concat()
        };
        let mixed = [fragment(0.0, KEY), picture(2), fragment(9.0, KEY)].concat();
        let mixed = [header(), mixed].concat();
        assert_eq!(search(&mixed, 300, false), found(header().len() as u64));
        // A sound always apart.
        let apart = [moof(&[sound(0)]), picture(0), moof(&[sound(9)]), picture(9)].concat();
        let apart = [header(), apart].concat();
        assert_eq!(search(&apart, 300, false), CutState::Unusable);
        // A video that has no sound.
        let silent = [boxed(*b"ftyp", b"isom"), boxed(*b"moov", &silent_tracks())].concat();
        let bytes = [silent.clone(), picture(0), picture(9)].concat();
        assert_eq!(
            search(&bytes, 300, false),
            CutState::Found(FragmentCut {
                header_len: silent.len() as u64,
                offset: silent.len() as u64,
                start_us: 0,
            })
        );
    }

    /// The pictures may end before the sound.
    #[test]
    fn a_sound_past_the_position_ends_the_search() {
        let sound = |seconds| [moof(&[sound(seconds)]), boxed(*b"mdat", &[1])].concat();
        let ended = [header(), fragment(0.0, KEY), sound(2), sound(3)].concat();
        assert_eq!(search(&ended, 300, false), CutState::Waiting);
        let passed = [ended, sound(4)].concat();
        assert_eq!(search(&passed, 300, false), found(header().len() as u64));
        // A sound that cannot be dated.
        let undated = [
            boxed(*b"tfhd", &words(&[0x0002_0000, AUDIO])),
            boxed(*b"trun", &words(&[0, 1])),
        ]
        .concat();
        let undated = moof(&[
            traf(VIDEO, u64::from(2 * TIMESCALE), KEY, 0),
            boxed(*b"traf", &undated),
        ]);
        let undated = [header(), fragment(0.0, KEY), undated, fragment(9.0, KEY)].concat();
        assert_eq!(search(&undated, 300, false), CutState::Unusable);
    }

    /// The file may start before its first picture, or after its date zero.
    #[test]
    fn a_position_counts_from_the_start_of_the_file() {
        let (bytes, offsets) = file(20, 4);
        let at = |target_cs, start_us| {
            let mut search = CutSearch::new(target_cs, start_us);
            search.advance(&mut Cursor::new(&bytes), bytes.len() as u64, false)
        };
        let found = |index: usize, start_us| {
            CutState::Found(FragmentCut {
                header_len: header().len() as u64,
                offset: offsets[index],
                start_us,
            })
        };
        // The file starts 1.5 s before zero: the keyframe at 4 s is at 5.5 s.
        assert_eq!(at(550, -1_500_000), found(8, -1_500_000));
        assert_eq!(at(549, -1_500_000), found(4, -1_500_000));
        assert_eq!(at(350, 500_000), found(8, 500_000));
        assert_eq!(at(349, 500_000), found(4, 500_000));
        assert_eq!(at(149, -1_500_000), CutState::Unusable);
    }

    /// Its first pictures are not in a fragment.
    #[test]
    fn a_header_with_samples_is_unusable() {
        let with = |table: Vec<u8>| {
            let media = [
                boxed(*b"mdhd", &words(&[0, 0, 0, 48_000, 0, 0])),
                boxed(*b"hdlr", &[&words(&[0, 0])[..], b"soun"].concat()),
                boxed(*b"minf", &boxed(*b"stbl", &table)),
            ]
            .concat();
            let track = [
                boxed(*b"tkhd", &words(&[0, 0, 0, AUDIO, 0])),
                boxed(*b"mdia", &media),
            ]
            .concat();
            let tracks = [
                trak(VIDEO, *b"vide", TIMESCALE),
                boxed(*b"trak", &track),
                boxed(*b"mvex", &[trex(AUDIO, KEY), trex(VIDEO, DELTA)].concat()),
            ]
            .concat();
            let head = [boxed(*b"ftyp", b"isom"), boxed(*b"moov", &tracks)].concat();
            search(&head, 100, false)
        };
        for kind in [*b"stsz", *b"stz2"] {
            let table = |count| boxed(kind, &words(&[0, 0, count]));
            assert_eq!(with(table(0)), CutState::Waiting, "{kind:?}");
            assert_eq!(with(table(1)), CutState::Unusable, "{kind:?}");
        }
    }

    /// A file of tiny boxes would keep a thread busy for minutes.
    #[test]
    fn a_file_of_too_many_boxes_is_unusable() {
        let boxes = |count: u32| {
            let filler: Vec<u8> = (0..count).flat_map(|_| boxed(*b"free", b"")).collect();
            // Enough to read the last of them.
            [header(), filler, vec![0; 8]].concat()
        };
        // The header is made of two boxes.
        assert_eq!(search(&boxes(MAX_BOXES - 2), 100, false), CutState::Waiting);
        assert_eq!(
            search(&boxes(MAX_BOXES - 1), 100, false),
            CutState::Unusable
        );
    }

    #[test]
    fn both_lengths_of_a_date_are_read() {
        let wide = |kind: [u8; 4], value: u32| {
            boxed(kind, &words(&[0x0100_0000, 0, 0, 0, 0, value, 0, 0, 0]))
        };
        let media = [
            wide(*b"mdhd", 1_000),
            boxed(*b"hdlr", &[&words(&[0, 0])[..], b"vide"].concat()),
        ]
        .concat();
        let moov = [
            boxed(
                *b"trak",
                &[wide(*b"tkhd", VIDEO), boxed(*b"mdia", &media)].concat(),
            ),
            boxed(*b"mvex", &trex(VIDEO, KEY)),
        ]
        .concat();
        let at = |seconds: u32| {
            let short = boxed(*b"tfdt", &words(&[0, seconds * 1_000]));
            let traf = [
                boxed(*b"tfhd", &words(&[0x0002_0000, VIDEO])),
                short,
                boxed(*b"trun", &words(&[0, 1])),
            ]
            .concat();
            moof(&[boxed(*b"traf", &traf)])
        };
        let head = [boxed(*b"ftyp", b"isom"), boxed(*b"moov", &moov)].concat();
        let bytes = [head.clone(), at(0), at(3), at(6)].concat();
        assert_eq!(
            search(&bytes, 450, false),
            CutState::Found(FragmentCut {
                header_len: head.len() as u64,
                offset: (head.len() + at(0).len()) as u64,
                start_us: 0,
            })
        );
    }

    #[test]
    fn a_fragment_without_video_is_passed() {
        // A sound, then a track that is not played.
        let other = [moof(&[sound(1)]), moof(&[traf(3, 99 * 48_000, KEY, 0)])].concat();
        let mut bytes = [header(), other.clone(), fragment(0.0, KEY), other].concat();
        let offset = bytes.len() as u64;
        bytes.extend([fragment(2.0, KEY), fragment(9.0, KEY)].concat());
        assert_eq!(search(&bytes, 300, false), found(offset));
    }

    #[test]
    fn a_file_without_a_video_track_is_unusable() {
        let tracks = [
            trak(AUDIO, *b"soun", 48_000),
            boxed(*b"mvex", &trex(AUDIO, KEY)),
        ]
        .concat();
        let start = || boxed(*b"ftyp", b"isom");
        let sound = [start(), boxed(*b"moov", &tracks)].concat();
        assert_eq!(search(&sound, 100, false), CutState::Unusable);
        // The fragments of a track that states no default are not trusted.
        let other = [
            trak(VIDEO, *b"vide", TIMESCALE),
            boxed(*b"mvex", &trex(AUDIO, KEY)),
        ]
        .concat();
        let bare = [start(), boxed(*b"moov", &other), fragment(0.0, KEY)].concat();
        assert_eq!(search(&bare, 100, false), CutState::Unusable);
        // Nor those that come before any track.
        let headless = [start(), fragment(0.0, KEY)].concat();
        assert_eq!(search(&headless, 100, false), CutState::Unusable);
        // Nor the dates of a track without a clock.
        let timeless = [
            start(),
            boxed(
                *b"moov",
                &[
                    trak(VIDEO, *b"vide", 0),
                    boxed(*b"mvex", &trex(VIDEO, DELTA)),
                ]
                .concat(),
            ),
            fragment(0.0, KEY),
            fragment(2.0, KEY),
        ]
        .concat();
        assert_eq!(search(&timeless, 100, false), CutState::Unusable);
        // A finished file without a fragment, or without anything.
        assert_eq!(search(b"", 100, true), CutState::Unusable);
        assert_eq!(search(&header(), 100, true), CutState::Unusable);
        assert_eq!(search(&header(), 100, false), CutState::Waiting);
    }

    /// ffmpeg jumps by itself in a file whose header says where each sample is.
    #[test]
    fn a_plain_mp4_is_indexed_by_its_header() {
        let tracks = [
            trak(AUDIO, *b"soun", 48_000),
            trak(VIDEO, *b"vide", TIMESCALE),
        ]
        .concat();
        let mut bytes = [boxed(*b"ftyp", b"isom"), boxed(*b"moov", &tracks)].concat();
        let whole = bytes.len() as u64;
        // Only the start of the media is there.
        bytes.extend([&[0, 0x10, 0, 0][..], b"mdat", &[7; 64]].concat());
        assert_eq!(search(&bytes, 100, false), CutState::Indexed);
        // Its header is not there yet.
        let early = CutSearch::new(100, 0).advance(&mut Cursor::new(&bytes), whole - 1, false);
        assert_eq!(early, CutState::Waiting);
        // The header of a long video is large: it is not read whole.
        let table = boxed(*b"stsz", &vec![0; MAX_METADATA_BYTES as usize]);
        let long = [
            boxed(*b"ftyp", b"isom"),
            boxed(
                *b"moov",
                &[trak(VIDEO, *b"vide", TIMESCALE), boxed(*b"trak", &table)].concat(),
            ),
        ]
        .concat();
        assert_eq!(search(&long, 100, false), CutState::Indexed);
        // A sound has no keyframe to find, and its header is enough.
        let sound = [
            boxed(*b"ftyp", b"M4A "),
            boxed(*b"moov", &trak(AUDIO, *b"soun", 48_000)),
        ]
        .concat();
        assert_eq!(search(&sound, 100, false), CutState::Indexed);
    }

    /// The header may come last, once everything is there.
    #[test]
    fn a_header_at_the_end_is_waited_for() {
        let media = [boxed(*b"ftyp", b"isom"), boxed(*b"mdat", &[7; 64])].concat();
        assert_eq!(search(&media, 100, false), CutState::Waiting);
        assert_eq!(search(&media, 100, true), CutState::Unusable);
    }

    /// Other formats are not read as a box that never ends.
    #[test]
    fn a_file_that_is_not_an_mp4_is_unusable_at_once() {
        // WebM, MP3 and MPEG-TS.
        for start in [
            [
                0x1a, 0x45, 0xdf, 0xa3, 1, 0, 0, 0, 0, 0, 0, 0x1f, 0x42, 0x86, 0x81, 1,
            ],
            *b"ID3TSSE in a tag",
            *b"G@ one TS packet",
        ] {
            assert_eq!(search(&start, 100, false), CutState::Unusable, "{start:?}");
        }
        // The first box tells, wherever the others are.
        let (bytes, _) = file(4, 1);
        let late = [boxed(*b"free", &[0; 16]), bytes].concat();
        assert_eq!(search(&late, 100, false), CutState::Unusable);
    }

    /// An index lists the fragments where they were: it is not fed with a cut.
    #[test]
    fn the_header_stops_before_the_index() {
        let index = boxed(*b"sidx", &[0; 44]);
        let mut bytes = [header(), index, fragment(0.0, KEY)].concat();
        let offset = bytes.len() as u64;
        bytes.extend([fragment(2.0, KEY), fragment(9.0, KEY)].concat());
        assert_eq!(search(&bytes, 300, false), found(offset));
    }

    /// ffmpeg would look for the media where it was before the cut.
    #[test]
    fn a_fragment_with_an_absolute_offset_is_unusable() {
        let absolute = |id: u32, seconds: u32| {
            let track = [
                boxed(*b"tfhd", &words(&[0x0000_0001, id, 0, 4_096])),
                tfdt(u64::from(seconds) * u64::from(TIMESCALE)),
                boxed(*b"trun", &words(&[0x4, 1, KEY])),
            ]
            .concat();
            boxed(*b"traf", &track)
        };
        let video = [header(), moof(&[absolute(VIDEO, 0)])].concat();
        assert_eq!(search(&video, 100, false), CutState::Unusable);
        // The sound is at the wrong place too.
        let sound = moof(&[
            traf(VIDEO, u64::from(2 * TIMESCALE), KEY, 0),
            absolute(AUDIO, 2),
        ]);
        let mixed = [header(), fragment(0.0, KEY), sound, fragment(9.0, KEY)].concat();
        assert_eq!(search(&mixed, 100, false), CutState::Unusable);
        // One after the entry would stop the window there.
        let later = [
            fragment(0.0, KEY),
            fragment(2.0, KEY),
            moof(&[absolute(VIDEO, 9)]),
        ];
        let later = [header(), later.concat()].concat();
        assert_eq!(search(&later, 300, false), CutState::Unusable);
    }

    /// ffmpeg keeps the first header of a file.
    #[test]
    fn a_second_header_is_passed() {
        let mut bytes = [header(), fragment(0.0, KEY), header()].concat();
        let offset = bytes.len() as u64;
        bytes.extend([fragment(2.0, KEY), header(), fragment(9.0, KEY)].concat());
        assert_eq!(search(&bytes, 100, false), found(header().len() as u64));
        assert_eq!(search(&bytes, 300, false), found(offset));
        // Even one that tells where each sample is.
        let plain = boxed(*b"moov", &trak(VIDEO, *b"vide", 1));
        let mut bytes = [header(), fragment(0.0, KEY), plain].concat();
        let offset = bytes.len() as u64;
        bytes.extend([fragment(2.0, KEY), fragment(9.0, KEY)].concat());
        assert_eq!(search(&bytes, 300, false), found(offset));
    }

    #[test]
    fn a_broken_box_is_unusable() {
        let (bytes, _) = file(4, 1);
        for size in [0_u32, 7] {
            let broken = [&bytes[..], &size.to_be_bytes(), b"mdat", &[0; 8]].concat();
            assert_eq!(search(&broken, 9_000, false), CutState::Unusable, "{size}");
        }
        // Metadata too large to be real.
        let huge = (MAX_METADATA_BYTES + 9).to_be_bytes();
        let mut oversized = [&bytes[..], &huge[4..], b"moof"].concat();
        oversized.resize(bytes.len() + MAX_METADATA_BYTES as usize + 9, 0);
        assert_eq!(search(&oversized, 9_000, false), CutState::Unusable);
        oversized.pop();
        assert_eq!(search(&oversized, 9_000, false), CutState::Waiting);
    }

    #[test]
    fn metadata_up_to_the_limit_is_read() {
        let padding = MAX_METADATA_BYTES as usize - 8 - (fragment(2.0, KEY).len() - 72 - 8);
        let filled = boxed(
            *b"moof",
            &[
                &fragment(2.0, KEY)[8..fragment(2.0, KEY).len() - 72],
                &boxed(*b"free", &vec![0; padding]),
            ]
            .concat(),
        );
        assert_eq!(filled.len(), 1_048_584);
        let mut bytes = [header(), fragment(0.0, KEY)].concat();
        let offset = bytes.len() as u64;
        bytes.extend([filled, fragment(9.0, KEY)].concat());
        assert_eq!(search(&bytes, 300, false), found(offset));
    }

    /// A file written by ffmpeg, as a source or an output can be.
    async fn make_real_file(
        config: &crate::config::MediaConfig,
        path: &std::path::Path,
        picture_late: f64,
        sound_late: Option<f64>,
        movflags: &str,
    ) {
        let picture =
            format!("testsrc2=size=160x90:rate=25:duration=12,setpts=PTS+{picture_late}/TB");
        // `-copyts` keeps the late start of each input.
        let mut args = vec!["-hide_banner", "-loglevel", "error", "-y", "-copyts"];
        args.extend(["-f", "lavfi", "-i", &picture]);
        let sound = sound_late.map(|late| {
            format!("sine=frequency=440:sample_rate=48000:duration=16,asetpts=PTS+{late}/TB")
        });
        if let Some(sound) = &sound {
            args.extend(["-f", "lavfi", "-i", sound]);
        }
        // A keyframe every 2 s, with B-frames, in fragments of half a second.
        args.extend([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-pix_fmt",
            "yuv420p",
            "-bf",
            "2",
            "-g",
            "50",
            "-keyint_min",
            "50",
            "-sc_threshold",
            "0",
        ]);
        if sound.is_some() {
            args.extend(["-c:a", "aac"]);
        }
        let path = path.to_str().expect("utf-8 path");
        args.extend(["-movflags", movflags, "-frag_duration", "500000", path]);
        crate::sync_check::run(&config.tools.ffmpeg, &args).await;
    }

    /// Where ffmpeg starts the file, seconds.
    async fn real_start(config: &crate::config::MediaConfig, path: &str) -> f64 {
        let args = [
            "-v",
            "error",
            "-show_entries",
            "format=start_time",
            "-of",
            "csv=p=0",
            path,
        ];
        let start = crate::sync_check::run(&config.tools.ffprobe, &args).await;
        String::from_utf8_lossy(&start)
            .trim()
            .parse()
            .expect("start of the file")
    }

    /// Date in seconds and offset of each keyframe, as ffmpeg reads them.
    async fn real_keyframes(config: &crate::config::MediaConfig, path: &str) -> Vec<(f64, u64)> {
        let args = [
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time,pos,flags",
            "-of",
            "compact=p=0",
            path,
        ];
        let packets = crate::sync_check::run(&config.tools.ffprobe, &args).await;
        let field = |line: &str, name: &str| -> String {
            line.split('|')
                .find_map(|item| item.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or_else(|| panic!("{name} in {line}"))
                .to_string()
        };
        String::from_utf8_lossy(&packets)
            .lines()
            .filter(|line| field(line, "flags").starts_with('K'))
            .map(|line| {
                let date = field(line, "pts_time").parse().expect("date");
                (date, field(line, "pos").parse().expect("offset"))
            })
            .collect()
    }

    /// `bytes` with the content of the boxes on `path` changed by `change`.
    fn rewritten(bytes: &[u8], path: &[[u8; 4]], change: &dyn Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
        let Some((kind, rest)) = path.split_first() else {
            return change(bytes);
        };
        children(bytes)
            .flat_map(|(found, content)| {
                let content = if found == *kind {
                    rewritten(content, rest, change)
                } else {
                    content.to_vec()
                };
                boxed(found, &content)
            })
            .collect()
    }

    /// Where the header of a file ends, and where each of its fragments starts.
    fn layout(file: &[u8]) -> (u64, Vec<u64>) {
        let (mut header_end, mut fragments, mut at) = (0, Vec::new(), 0);
        while let Some(size) = u32_at(file, at) {
            assert!(size >= 8, "box of {size} bytes at {at}");
            let end = at + size as usize;
            match file.get(at + 4..at + 8) {
                Some(kind) if kind == b"moov" => header_end = end as u64,
                Some(kind) if kind == b"moof" => fragments.push(at as u64),
                _ => {}
            }
            at = end;
        }
        (header_end, fragments)
    }

    /// A header changed as no muxer writes it, and whether it is still entered.
    type Change = (&'static str, fn(&[u8]) -> Vec<u8>, bool);

    /// Headers that ffmpeg reads all the same, in a file of one track.
    const CHANGES: [Change; 7] = [
        ("as-written", <[u8]>::to_vec, true),
        (
            "empty-list-after",
            |file| {
                let after = |edts: &[u8]| [edts, &boxed(*b"elst", &[0; 8])].concat();
                rewritten(file, &[*b"moov", *b"trak", *b"edts"], &after)
            },
            true,
        ),
        (
            "list-cut-short-after",
            |file| {
                let after = |edts: &[u8]| [edts, &boxed(*b"elst", &[0; 4])].concat();
                rewritten(file, &[*b"moov", *b"trak", *b"edts"], &after)
            },
            true,
        ),
        (
            "mvhd-version-2",
            |file| {
                let version = |mvhd: &[u8]| [&[2][..], &mvhd[1..]].concat();
                rewritten(file, &[*b"moov", *b"mvhd"], &version)
            },
            true,
        ),
        (
            "tkhd-version-2",
            |file| {
                let version = |tkhd: &[u8]| [&[2][..], &tkhd[1..]].concat();
                rewritten(file, &[*b"moov", *b"trak", *b"tkhd"], &version)
            },
            true,
        ),
        // ffmpeg reads these lists; they are not looked for there.
        (
            "list-in-the-track",
            |file| {
                let unboxed = |trak: &[u8]| -> Vec<u8> {
                    children(trak)
                        .flat_map(|(kind, content)| match &kind {
                            b"edts" => content.to_vec(),
                            _ => boxed(kind, content),
                        })
                        .collect()
                };
                rewritten(file, &[*b"moov", *b"trak"], &unboxed)
            },
            false,
        ),
        (
            "list-in-the-media",
            |file| {
                let moved = |trak: &[u8]| -> Vec<u8> {
                    let edts = boxed(*b"edts", child(trak, *b"edts").expect("edts"));
                    children(trak)
                        .flat_map(|(kind, content)| match &kind {
                            b"edts" => Vec::new(),
                            b"mdia" => boxed(kind, &[&edts, content].concat()),
                            _ => boxed(kind, content),
                        })
                        .collect()
                };
                rewritten(file, &[*b"moov", *b"trak"], &moved)
            },
            false,
        ),
    ];

    /// Files as ffmpeg writes them: the entry is the fragment of the last
    /// keyframe that ffmpeg itself dates at or before the position, counted from
    /// where the file starts. The positions are 10 to 20 ms before a keyframe and
    /// 20 to 30 ms after it: less than the 80 ms of B-frames taken off by an edit
    /// list.
    /// Without sound, the file of the late picture starts 4 s after zero, with
    /// an empty edit: no sound stops the search. Its header is also changed in
    /// ways that ffmpeg reads all the same.
    #[tokio::test]
    #[ignore = "nécessite ffmpeg/ffprobe installés"]
    async fn a_real_file_is_entered_at_the_keyframe_that_ffmpeg_dates() {
        let config = crate::config::MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let edited = "dash+frag_keyframe+empty_moov+delay_moov+default_base_moof";
        // Without edit list, the first picture is moved to zero.
        let plain = "dash+frag_keyframe+empty_moov+default_base_moof";
        for (name, picture_late, sound_late, movflags) in [
            ("late-picture", 4.0, None, edited),
            ("late-picture-with-sound", 4.0, Some(0.0), edited),
            ("late-sound", 0.0, Some(1.0), edited),
            ("without-edit-list", 0.0, None, plain),
            ("without-edit-list-with-sound", 0.0, Some(0.0), plain),
        ] {
            let path = dir.path().join(format!("{name}.mp4"));
            make_real_file(&config, &path, picture_late, sound_late, movflags).await;
            let written = std::fs::read(&path).expect("read");
            let changes = if name == "late-picture" {
                &CHANGES[..]
            } else {
                &CHANGES[..1]
            };
            for (change, rewrite, entered) in changes {
                let name = format!("{name}, {change}");
                let path = dir.path().join(format!("{name}.mp4"));
                let bytes = rewrite(&written);
                std::fs::write(&path, &bytes).expect("write");
                let text = path.to_str().expect("utf-8 path");
                let start = real_start(&config, text).await;
                if sound_late.is_none() {
                    assert!(
                        (start - picture_late).abs() < 0.1,
                        "{name} starts at {start} s"
                    );
                }
                let start_us = (start * 1_000_000.0).round() as i64;
                let keyframes = real_keyframes(&config, text).await;
                assert_eq!(keyframes.len(), 6, "{name}: {keyframes:?}");
                let (header_len, fragments) = layout(&bytes);
                for index in 1..keyframes.len() {
                    // ffmpeg 5.1 starts a file at the priming of its sound: a
                    // keyframe is not always on a whole centisecond.
                    let at = (keyframes[index].0 - start) * 100.0;
                    let (after, before) = ((at + 3.0).floor() as u64, (at - 1.0).floor() as u64);
                    for (target_cs, keyframe) in [(after, index), (before, index - 1)] {
                        // The first one is left out: no sound comes with it when
                        // the sound starts late.
                        if keyframe == 0 {
                            continue;
                        }
                        let mut search = CutSearch::new(target_cs, start_us);
                        let state =
                            search.advance(&mut Cursor::new(&bytes), bytes.len() as u64, true);
                        // The fragment that holds the keyframe.
                        let at_keyframe = fragments
                            .iter()
                            .copied()
                            .filter(|&offset| offset < keyframes[keyframe].1)
                            .max();
                        let expected = match at_keyframe {
                            Some(offset) if *entered => CutState::Found(FragmentCut {
                                header_len,
                                offset,
                                start_us,
                            }),
                            _ => CutState::Unusable,
                        };
                        assert_eq!(
                            state, expected,
                            "{name} at {target_cs} cs: keyframes {keyframes:?}"
                        );
                    }
                }
            }
        }
    }
}
