//! The form of the progressive windows that the overlay relies on, read from
//! windows that the server's own pipeline writes with the real ffmpeg.
//!
//! Contract with the overlay: `alignLateTracks` in
//! `apps/lc-overlay/web/app/core/mp4-timeline.js`, with the box reader of
//! `mp4-init.js`. Chromium ignores an edit list of more than one edit: the
//! overlay places the tracks of a window that start late itself, and handles
//! only these forms, which this test checks on every window:
//!
//! - The stream begins with `ftyp`, then `moov` (only `free` may come between),
//!   before any `moof`. Those boxes, and every box inside `moov` and `moof`, have
//!   a 32-bit size: `childBoxes` reads no other.
//! - A box after the header may have a 64-bit size, but none runs to the end of
//!   the stream (size 0): the fragments after it would keep their dates.
//! - The movie has a timescale. Each track has at most one edit list: one edit
//!   that starts the media (media time 0 or more), or empty edits (media time
//!   -1) then one such edit. The empty edits last at least half a unit of the
//!   track: the overlay removes them and moves every fragment of the track by
//!   their length. Any other list stays as it is, and Chromium plays the track
//!   out of time.
//! - Each track fragment (`traf`) has a `tfdt`, the date the overlay moves, and
//!   counts its data from its `moof` (`default-base-is-moof`, no
//!   `base_data_offset`): a `moof` whose 32-bit date overflows grows, and the
//!   overlay moves its data offsets by as much.
//!
//! A change on one side (the window arguments of `lc_media::fragmented`, the
//! ffmpeg of production, the overlay) must look at the other. The
//! `media-ffmpeg` workflow runs the windows with production's ffmpeg (5.1,
//! Debian bookworm), the nightly `ignored` job with Ubuntu's.
//!
//! The other tests check the reading of the forms without ffmpeg. The windows
//! need `ffmpeg` on the PATH:
//! `cargo test -p lc-media --test window_form_ffmpeg -- --ignored --nocapture`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use lc_media::fragment_cut::{CutSearch, CutState};
use lc_media::fragmented::{
    cut_video_treatment, FragmentedJob, FragmentedOutput, InputFeed, OutputInputs, VideoTreatment,
};
use lc_media::growing::{growing_file, GrowingFile};
use lc_media::transcode::AudioLevel;
use lc_media::MediaConfig;

/// Containers whose boxes the overlay reads, with 32-bit sizes only.
const READ_CONTAINERS: [&[u8; 4]; 9] = [
    b"moov", b"trak", b"edts", b"mdia", b"minf", b"stbl", b"mvex", b"moof", b"traf",
];
/// Boxes that may come before the header.
const LEADING: [&[u8; 4]; 2] = [b"ftyp", b"free"];
/// `tfhd` flag: the data of the fragment is found from an offset in the file.
const BASE_DATA_OFFSET: u32 = 0x00_0001;
/// `tfhd` flag: the data of the fragment is found from its `moof`.
const DEFAULT_BASE_IS_MOOF: u32 = 0x02_0000;
/// Media time of an empty edit.
const EMPTY_EDIT: i64 = -1;

/// A box: its type, where it starts, where its body starts and where it ends.
#[derive(Clone, Copy, Debug)]
struct Mp4Box {
    kind: [u8; 4],
    start: usize,
    body: usize,
    end: usize,
}

impl Mp4Box {
    fn name(&self) -> String {
        name(self.kind)
    }

    /// Whether its size is written in 64 bits.
    fn is_wide(&self) -> bool {
        self.body - self.start == 16
    }
}

fn name(kind: [u8; 4]) -> String {
    String::from_utf8_lossy(&kind).into_owned()
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(word.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    let word = bytes.get(at..at.checked_add(8)?)?;
    Some(u64::from_be_bytes(word.try_into().ok()?))
}

/// The boxes that fill `bytes[start..end]`, with 32- or 64-bit sizes.
fn boxes(bytes: &[u8], start: usize, end: usize) -> Result<Vec<Mp4Box>, String> {
    let mut found = Vec::new();
    let mut at = start;
    while at < end {
        let broken = format!("broken box header at byte {at}");
        let size = u32_at(bytes, at).ok_or_else(|| broken.clone())?;
        let kind: [u8; 4] = bytes
            .get(at + 4..at + 8)
            .and_then(|kind| kind.try_into().ok())
            .ok_or_else(|| broken.clone())?;
        let (body, length) = match size {
            0 => {
                return Err(format!(
                    "`{}` at byte {at} runs to the end of the stream (size 0)",
                    name(kind)
                ))
            }
            1 => (at + 16, u64_at(bytes, at + 8).ok_or(broken)?),
            _ => (at + 8, u64::from(size)),
        };
        let box_end = usize::try_from(length)
            .ok()
            .and_then(|length| at.checked_add(length))
            .filter(|box_end| (body..=end).contains(box_end))
            .ok_or_else(|| format!("`{}` at byte {at} does not fit: {length} bytes", name(kind)))?;
        found.push(Mp4Box {
            kind,
            start: at,
            body,
            end: box_end,
        });
        at = box_end;
    }
    Ok(found)
}

fn children(bytes: &[u8], parent: &Mp4Box, kind: [u8; 4]) -> Result<Vec<Mp4Box>, String> {
    Ok(boxes(bytes, parent.body, parent.end)?
        .into_iter()
        .filter(|child| child.kind == kind)
        .collect())
}

fn child(bytes: &[u8], parent: &Mp4Box, kind: [u8; 4]) -> Result<Mp4Box, String> {
    children(bytes, parent, kind)?
        .into_iter()
        .next()
        .ok_or_else(|| format!("`{}` without `{}`", parent.name(), name(kind)))
}

/// The 32-bit field of a full box after its creation and modification dates:
/// the timescale of `mvhd` and `mdhd`, the track number of `tkhd`.
fn after_dates(bytes: &[u8], full: &Mp4Box) -> Result<u32, String> {
    let dates = if bytes.get(full.body) == Some(&1) {
        16
    } else {
        8
    };
    u32_at(bytes, full.body + 4 + dates).ok_or_else(|| format!("`{}` too short", full.name()))
}

/// Checks that every box inside `parent`, down the containers the overlay
/// reads, has a 32-bit size.
fn check_read_sizes(bytes: &[u8], parent: &Mp4Box, path: &str) -> Result<(), String> {
    for child in boxes(bytes, parent.body, parent.end)? {
        let path = format!("{path}/{}", child.name());
        if child.is_wide() {
            return Err(format!(
                "{path} has a 64-bit size, which the overlay does not read"
            ));
        }
        if READ_CONTAINERS.contains(&&child.kind) {
            check_read_sizes(bytes, &child, &path)?;
        }
    }
    Ok(())
}

/// One edit of an `elst`: how long it lasts, in units of the movie, and where
/// it starts in the media (-1 for an empty edit).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Edit {
    duration: u64,
    media_time: i64,
}

/// How the overlay treats the edit list of a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditForm {
    /// No edit list: the track starts with the movie.
    Absent,
    /// One edit that starts the media: Chromium applies it.
    Single,
    /// Empty edits that last `delay` units of the movie, then the media: the
    /// overlay moves the track by them.
    Late { delay: u64 },
}

/// The edits as `(duration, media time)` pairs, for a message.
fn shown(edits: &[Edit]) -> String {
    let pairs: Vec<(u64, i64)> = edits
        .iter()
        .map(|edit| (edit.duration, edit.media_time))
        .collect();
    format!("{pairs:?}")
}

/// The form of an edit list, or why the overlay cannot handle it.
fn edit_form(edits: &[Edit]) -> Result<EditForm, String> {
    match edits.split_last() {
        Some((last, empty))
            if last.media_time >= 0 && empty.iter().all(|edit| edit.media_time == EMPTY_EDIT) =>
        {
            if empty.is_empty() {
                Ok(EditForm::Single)
            } else {
                let delay = empty
                    .iter()
                    .fold(0u64, |delay, edit| delay.saturating_add(edit.duration));
                Ok(EditForm::Late { delay })
            }
        }
        _ => Err(format!(
            "edit list {} is neither one edit that starts the media nor empty edits then one",
            shown(edits)
        )),
    }
}

/// The edits of an `elst`, versions 0 and 1.
fn read_edits(bytes: &[u8], elst: &Mp4Box) -> Result<Vec<Edit>, String> {
    let body = bytes.get(elst.body..elst.end).unwrap_or_default();
    let wide = body.first() == Some(&1);
    let size = if wide { 20 } else { 12 };
    let count = u32_at(body, 4).ok_or("`elst` without its count")?;
    let entries = body.get(8..).unwrap_or_default();
    if usize::try_from(count)
        .ok()
        .and_then(|count| count.checked_mul(size))
        != Some(entries.len())
    {
        return Err(format!(
            "`elst` counts {count} edits in {} bytes",
            entries.len()
        ));
    }
    Ok(entries
        .chunks_exact(size)
        .map(|entry| {
            if wide {
                Edit {
                    duration: u64_at(entry, 0).unwrap_or_default(),
                    media_time: u64_at(entry, 8).unwrap_or_default().cast_signed(),
                }
            } else {
                Edit {
                    duration: u64::from(u32_at(entry, 0).unwrap_or_default()),
                    media_time: i64::from(u32_at(entry, 4).unwrap_or_default().cast_signed()),
                }
            }
        })
        .collect())
}

/// The empty edits in units of the track, rounded as the overlay rounds them.
fn track_delay(delay: u64, track_scale: u32, movie_scale: u32) -> u128 {
    let movie = u128::from(movie_scale);
    (2 * u128::from(delay) * u128::from(track_scale) + movie) / (2 * movie)
}

/// A track of a window, as the overlay sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackForm {
    id: u32,
    handler: String,
    form: EditForm,
}

fn read_track(bytes: &[u8], trak: &Mp4Box, movie_scale: u32) -> Result<TrackForm, String> {
    let id = after_dates(bytes, &child(bytes, trak, *b"tkhd")?)?;
    let mdia = child(bytes, trak, *b"mdia")?;
    let track_scale = after_dates(bytes, &child(bytes, &mdia, *b"mdhd")?)?;
    let hdlr = child(bytes, &mdia, *b"hdlr")?;
    let handler = bytes
        .get(hdlr.body + 8..hdlr.body + 12)
        .map(|kind| String::from_utf8_lossy(kind).into_owned())
        .ok_or("`hdlr` too short")?;
    let track = |error: String| format!("track {id} ({handler}): {error}");
    let lists = children(bytes, trak, *b"edts")?;
    let form = match lists.as_slice() {
        [] => EditForm::Absent,
        [edts] => {
            let elsts = children(bytes, edts, *b"elst")?;
            let [elst] = elsts.as_slice() else {
                return Err(track(format!("{} edit lists in its `edts`", elsts.len())));
            };
            let edits = read_edits(bytes, elst).map_err(track)?;
            let form = edit_form(&edits).map_err(track)?;
            if let EditForm::Late { delay } = form {
                if track_delay(delay, track_scale, movie_scale) == 0 {
                    return Err(track(format!(
                        "edit list {}: its empty edits last less than half a unit of the \
                         track ({track_scale} a second, the movie {movie_scale}), the overlay \
                         leaves the list",
                        shown(&edits)
                    )));
                }
            }
            form
        }
        _ => return Err(track(format!("{} `edts` boxes", lists.len()))),
    };
    Ok(TrackForm { id, handler, form })
}

/// Checks the track fragments of a `moof`, whose tracks are `tracks`.
fn check_fragment(bytes: &[u8], moof: &Mp4Box, tracks: &[u32]) -> Result<(), String> {
    for traf in children(bytes, moof, *b"traf")? {
        let fragment = |error: String| format!("fragment at byte {}: {error}", moof.start);
        let tfhd = child(bytes, &traf, *b"tfhd").map_err(fragment)?;
        let header =
            |at| u32_at(bytes, tfhd.body + at).ok_or_else(|| fragment("`tfhd` too short".into()));
        let flags = header(0)? & 0x00ff_ffff;
        let id = header(4)?;
        if !tracks.contains(&id) {
            return Err(fragment(format!("track {id} is not in the header")));
        }
        if flags & BASE_DATA_OFFSET != 0 || flags & DEFAULT_BASE_IS_MOOF == 0 {
            return Err(fragment(format!(
                "track {id} does not count its data from its `moof` (`tfhd` flags {flags:#08x})"
            )));
        }
        let dates = children(bytes, &traf, *b"tfdt")?.len();
        if dates != 1 {
            return Err(fragment(format!(
                "track {id} has {dates} `tfdt` boxes instead of one"
            )));
        }
    }
    Ok(())
}

/// The tracks of a window when the overlay can place them, why not otherwise.
fn read_window(bytes: &[u8]) -> Result<Vec<TrackForm>, String> {
    let top = boxes(bytes, 0, bytes.len())?;
    if top.first().map(|first| &first.kind) != Some(b"ftyp") {
        return Err("the stream does not begin with `ftyp`".into());
    }
    let header = top
        .iter()
        .position(|found| &found.kind == b"moov")
        .ok_or("the stream has no `moov`")?;
    if let Some(early) = top[..header]
        .iter()
        .find(|found| !LEADING.contains(&&found.kind))
    {
        return Err(format!("`{}` comes before the `moov`", early.name()));
    }
    if let Some(wide) = top[..=header].iter().find(|found| found.is_wide()) {
        return Err(format!(
            "`{}` has a 64-bit size, which the overlay does not read up to the `moov`",
            wide.name()
        ));
    }
    let moov = top[header];
    check_read_sizes(bytes, &moov, "moov")?;
    let movie_scale = after_dates(bytes, &child(bytes, &moov, *b"mvhd")?)?;
    if movie_scale == 0 {
        return Err("the movie has no timescale".into());
    }
    let tracks = children(bytes, &moov, *b"trak")?
        .iter()
        .map(|trak| read_track(bytes, trak, movie_scale))
        .collect::<Result<Vec<_>, _>>()?;
    let ids: Vec<u32> = tracks.iter().map(|track| track.id).collect();
    let mut fragments = 0;
    for moof in top.iter().filter(|found| &found.kind == b"moof") {
        check_read_sizes(bytes, moof, "moof")?;
        check_fragment(bytes, moof, &ids)?;
        fragments += 1;
    }
    if fragments == 0 {
        return Err("the stream has no fragment".into());
    }
    Ok(tracks)
}

// --------------------------------------------------------------------------
// The forms, without ffmpeg
// --------------------------------------------------------------------------

fn words(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect()
}

fn join(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn boxed(kind: [u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let body = parts.concat();
    let size = u32::try_from(body.len() + 8).unwrap();
    join(&[&size.to_be_bytes(), &kind, &body])
}

/// A box whose size is written in 64 bits.
fn wide_boxed(kind: [u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let body = parts.concat();
    let size = u64::try_from(body.len() + 16).unwrap();
    join(&[&1u32.to_be_bytes(), &kind, &size.to_be_bytes(), &body])
}

/// `mvhd`, `tkhd` and `mdhd` version 0: `value` follows the two dates.
fn after_two_dates(kind: [u8; 4], value: u32) -> Vec<u8> {
    boxed(kind, &[&words(&[0, 0, 0, value, 0])])
}

fn ftyp() -> Vec<u8> {
    boxed(*b"ftyp", &[b"isom", &words(&[0x200])])
}

/// A header with one sound track, number 1, whose edit list is `edits`.
fn moov(movie_scale: u32, track_scale: u32, edits: Option<&[(u32, i32)]>) -> Vec<u8> {
    let edts = edits.map(|edits| {
        let mut list = words(&[0, u32::try_from(edits.len()).unwrap()]);
        for (duration, time) in edits {
            list.extend(words(&[*duration, time.cast_unsigned(), 0x0001_0000]));
        }
        boxed(*b"edts", &[&boxed(*b"elst", &[&list])])
    });
    let hdlr = boxed(*b"hdlr", &[&words(&[0, 0]), b"soun", &words(&[0, 0, 0, 0])]);
    let mdia = boxed(*b"mdia", &[&after_two_dates(*b"mdhd", track_scale), &hdlr]);
    let tkhd = after_two_dates(*b"tkhd", 1);
    let trak = boxed(*b"trak", &[&tkhd, &edts.unwrap_or_default(), &mdia]);
    boxed(*b"moov", &[&after_two_dates(*b"mvhd", movie_scale), &trak])
}

/// A track fragment of track 1, with these `tfhd` flags and maybe a `tfdt`.
fn traf(flags: u32, with_tfdt: bool) -> Vec<u8> {
    let tfhd = boxed(*b"tfhd", &[&words(&[flags, 1])]);
    let tfdt = if with_tfdt {
        boxed(*b"tfdt", &[&words(&[1 << 24, 0, 1024])])
    } else {
        Vec::new()
    };
    let trun = boxed(*b"trun", &[&words(&[1, 1, 16])]);
    boxed(*b"traf", &[&tfhd, &tfdt, &trun])
}

fn moof(traf: &[u8]) -> Vec<u8> {
    boxed(*b"moof", &[&boxed(*b"mfhd", &[&words(&[0, 1])]), traf])
}

fn mdat() -> Vec<u8> {
    boxed(*b"mdat", &[&[0; 16]])
}

/// Edits as `(duration, media time)` pairs.
type Pairs = &'static [(u32, i32)];

/// The sound of ffmpeg's windows: half a second late, after its priming.
const LATE_SOUND: Pairs = &[(500, -1), (0, 1024)];

fn sound_late_window() -> Vec<u8> {
    let fragment = moof(&traf(DEFAULT_BASE_IS_MOOF, true));
    [
        ftyp(),
        moov(1000, 48_000, Some(LATE_SOUND)),
        fragment.clone(),
        mdat(),
        fragment,
        mdat(),
    ]
    .concat()
}

fn edits(pairs: &[(u64, i64)]) -> Vec<Edit> {
    pairs
        .iter()
        .map(|&(duration, media_time)| Edit {
            duration,
            media_time,
        })
        .collect()
}

/// The same forms as `alignLateTracks` (see `mp4-timeline.test.mjs`).
#[test]
fn the_edit_lists_the_overlay_handles_are_accepted() {
    assert_eq!(edit_form(&edits(&[(3_000, 0)])), Ok(EditForm::Single));
    assert_eq!(edit_form(&edits(&[(0, 1_024)])), Ok(EditForm::Single));
    assert_eq!(
        edit_form(&edits(&[(1_500, -1), (3_000, 1_024)])),
        Ok(EditForm::Late { delay: 1_500 })
    );
    assert_eq!(
        edit_form(&edits(&[(500, -1), (200, -1), (0, 0)])),
        Ok(EditForm::Late { delay: 700 })
    );
}

#[test]
fn any_other_edit_list_is_refused_with_its_form() {
    let lists: [&[(u64, i64)]; 8] = [
        &[],
        &[(500, -1)],
        &[(3_000, 0), (500, -1)],
        &[(3_000, 0), (3_000, 0)],
        &[(500, -1), (100, -2)],
        &[(500, -2), (3_000, 0)],
        &[(500, -1), (3_000, 0), (500, -1)],
        &[(500, -1), (3_000, 0), (3_000, 0)],
    ];
    for pairs in lists {
        let error = edit_form(&edits(pairs)).expect_err(&format!("{pairs:?}"));
        assert!(error.contains(&format!("{pairs:?}")), "{error}");
    }
}

#[test]
fn a_window_the_overlay_can_place_is_read() {
    let late = read_window(&sound_late_window()).unwrap();
    let sound = |form| {
        vec![TrackForm {
            id: 1,
            handler: "soun".into(),
            form,
        }]
    };
    assert_eq!(late, sound(EditForm::Late { delay: 500 }));

    let fragment = moof(&traf(DEFAULT_BASE_IS_MOOF, true));
    let forms: [(Option<Pairs>, EditForm); 3] = [
        (None, EditForm::Absent),
        (Some(&[(0, 1_024)]), EditForm::Single),
        // Half a unit of the track is rounded up, as the overlay rounds it.
        (Some(&[(1, -1), (0, 0)]), EditForm::Late { delay: 1 }),
    ];
    for (edits, form) in forms {
        let header = moov(2_000, 1_000, edits);
        let window = [
            ftyp(),
            boxed(*b"free", &[]),
            header,
            fragment.clone(),
            mdat(),
        ]
        .concat();
        assert_eq!(read_window(&window), Ok(sound(form)), "{edits:?}");
    }

    // After the header, a box may have a 64-bit size.
    let mfhd = boxed(*b"mfhd", &[&words(&[0, 1])]);
    let fragment = traf(DEFAULT_BASE_IS_MOOF, true);
    let wide = [
        ftyp(),
        moov(1000, 48_000, Some(LATE_SOUND)),
        wide_boxed(*b"moof", &[&mfhd, &fragment]),
        wide_boxed(*b"mdat", &[&[0; 16]]),
    ]
    .concat();
    assert_eq!(read_window(&wide), Ok(late));
}

#[test]
fn a_window_the_overlay_cannot_place_is_refused_with_what_is_wrong() {
    let fragment = || moof(&traf(DEFAULT_BASE_IS_MOOF, true));
    let header = || moov(1000, 48_000, Some(LATE_SOUND));
    let refused = |window: Vec<u8>, expected: &str| {
        let error = read_window(&window).expect_err(expected);
        assert!(error.contains(expected), "{expected}: {error}");
    };

    // Edit lists.
    let list: Option<Pairs> = Some(&[(0, 1_024), (500, -1)]);
    refused(
        [ftyp(), moov(1000, 48_000, list), fragment(), mdat()].concat(),
        "track 1 (soun): edit list [(0, 1024), (500, -1)]",
    );
    // Less than half a unit of the track.
    let short: Option<Pairs> = Some(&[(1, -1), (0, 0)]);
    refused(
        [ftyp(), moov(3_000, 1_000, short), fragment(), mdat()].concat(),
        "less than half a unit",
    );
    refused(
        [
            ftyp(),
            moov(0, 48_000, Some(LATE_SOUND)),
            fragment(),
            mdat(),
        ]
        .concat(),
        "no timescale",
    );
    let mut miscounted = sound_late_window();
    let count = miscounted
        .windows(4)
        .position(|kind| kind == b"elst")
        .unwrap()
        + 8;
    miscounted[count + 3] = 3;
    refused(miscounted, "counts 3 edits in 24 bytes");

    // Box sizes.
    let open = join(&[&0u32.to_be_bytes(), b"mdat", &[0; 16]]);
    refused(
        [ftyp(), header(), fragment(), open, fragment()].concat(),
        "runs to the end of the stream (size 0)",
    );
    let wide_header = wide_boxed(*b"moov", &[&header()[8..]]);
    refused(
        [ftyp(), wide_header, fragment(), mdat()].concat(),
        "`moov` has a 64-bit size",
    );
    let mfhd = boxed(*b"mfhd", &[&words(&[0, 1])]);
    let wide_traf = wide_boxed(*b"traf", &[&traf(DEFAULT_BASE_IS_MOOF, true)[8..]]);
    refused(
        [
            ftyp(),
            header(),
            boxed(*b"moof", &[&mfhd, &wide_traf]),
            mdat(),
        ]
        .concat(),
        "moof/traf has a 64-bit size",
    );
    refused(
        [ftyp(), mdat(), header(), fragment()].concat(),
        "`mdat` comes before the `moov`",
    );
    refused([ftyp(), header(), mdat()].concat(), "no fragment");

    // Track fragments.
    refused(
        [
            ftyp(),
            header(),
            moof(&traf(DEFAULT_BASE_IS_MOOF, false)),
            mdat(),
        ]
        .concat(),
        "track 1 has 0 `tfdt` boxes",
    );
    for flags in [0, BASE_DATA_OFFSET, BASE_DATA_OFFSET | DEFAULT_BASE_IS_MOOF] {
        refused(
            [ftyp(), header(), moof(&traf(flags, true)), mdat()].concat(),
            "does not count its data from its `moof`",
        );
    }
}

// --------------------------------------------------------------------------
// The windows of the real pipeline
// --------------------------------------------------------------------------

/// Length of a source, seconds.
const SOURCE_SEC: f64 = 6.0;
/// Where the windows start: between two pictures.
const WINDOW_CS: u64 = 234;

async fn ffmpeg(config: &MediaConfig, args: &[&str]) {
    let output = tokio::process::Command::new(&config.tools.ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .await
        .expect("ffmpeg runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Writes a source, H.264 with B-frames (a keyframe each second) and AAC,
/// whose picture starts `picture_late` seconds after the start of the file and
/// its sound `sound_late` seconds after it.
async fn make_source(config: &MediaConfig, path: &Path, picture_late: f64, sound_late: f64) {
    let picture = format!(
        "testsrc2=size=320x180:rate=25:duration={},setpts=PTS+{picture_late}/TB",
        SOURCE_SEC - picture_late
    );
    let sound = format!(
        "sine=frequency=440:sample_rate=48000:duration={},asetpts=PTS+{sound_late}/TB",
        SOURCE_SEC - sound_late
    );
    let args = [
        // Keeps the late start of each input.
        "-copyts",
        "-f",
        "lavfi",
        "-i",
        &picture,
        "-f",
        "lavfi",
        "-i",
        &sound,
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "25",
        "-keyint_min",
        "25",
        "-sc_threshold",
        "0",
        "-c:a",
        "aac",
        "-movflags",
        "+faststart",
        path.to_str().expect("utf-8 path"),
    ];
    ffmpeg(config, &args).await;
}

/// The source, as a download that has ended.
async fn spooled(source: &Path, path: PathBuf) -> GrowingFile {
    let (mut writer, file) = growing_file(path).expect("spool");
    let bytes = std::fs::read(source).expect("source");
    writer.append(&bytes).await.expect("append");
    writer.complete();
    file
}

/// Runs the server's pipeline on `job` into `path`: the bytes and the output.
async fn write(config: &MediaConfig, path: PathBuf, job: FragmentedJob) -> (Vec<u8>, GrowingFile) {
    let (writer, output) = growing_file(path).expect("output");
    let running = FragmentedOutput::spawn(config, job, writer).expect("spawn");
    tokio::time::timeout(Duration::from_secs(60), output.wait_finished())
        .await
        .expect("the output ends")
        .expect("output");
    drop(running);
    (std::fs::read(output.path()).expect("output bytes"), output)
}

fn job(
    inputs: OutputInputs,
    start_cs: u64,
    video: VideoTreatment,
    level: AudioLevel,
) -> FragmentedJob {
    FragmentedJob {
        inputs,
        start_cs,
        video,
        level,
        card: None,
    }
}

fn single(from: InputFeed) -> OutputInputs {
    OutputInputs::Single { from }
}

/// A first output encoded with B-frames, as for a source that is not normalized.
fn first_encode() -> VideoTreatment {
    VideoTreatment::Encode {
        encoder: "libx264".to_string(),
        preset: "veryfast".to_string(),
        scale: None,
        source_codec: Some("h264".to_string()),
    }
}

/// The encode of a window: NVENC in production, without B-frames, as here.
fn window_encode() -> VideoTreatment {
    VideoTreatment::Encode {
        encoder: "libx264".to_string(),
        preset: "ultrafast".to_string(),
        scale: None,
        source_codec: Some("h264".to_string()),
    }
}

/// Every window the server writes, from every input it reads, on sources whose
/// picture or sound starts late, has a form the overlay can place.
#[tokio::test]
#[ignore = "nécessite ffmpeg/ffprobe installés"]
async fn windows_have_the_form_the_overlay_aligns() {
    let config = MediaConfig::default();
    let dir = tempfile::tempdir().expect("tempdir");
    let level = AudioLevel::Gain {
        gain_db: 3.0,
        limit: 0.89,
    };
    let mut refused = Vec::new();
    let mut late = Vec::new();
    for (index, (source_name, picture_late, sound_late)) in [
        ("on time", 0.0, 0.0),
        ("sound late", 0.0, 1.0),
        ("picture late", 1.0, 0.0),
    ]
    .into_iter()
    .enumerate()
    {
        let path = |what: &str| dir.path().join(format!("{index}-{what}.mp4"));
        let source = path("source");
        make_source(&config, &source, picture_late, sound_late).await;
        let spool = spooled(&source, path("spool")).await;
        let file = || single(InputFeed::File(source.clone()));
        let first = job(file(), 0, VideoTreatment::Copy, level.clone());
        let (first, first_output) = write(&config, path("first"), first).await;
        let received = u64::try_from(first.len()).unwrap();
        let mut reader = std::fs::File::open(first_output.path()).expect("first output");
        let cut = match CutSearch::new(WINDOW_CS, 0).advance(&mut reader, received, true) {
            CutState::Found(cut) => cut,
            other => panic!("{source_name}: the first output cannot be entered: {other:?}"),
        };
        let entered = OutputInputs::Normalized {
            output: first_output.clone(),
            cut,
        };
        let jobs = [
            ("first output, encoded", file(), 0, first_encode()),
            (
                "window in the whole file",
                file(),
                WINDOW_CS,
                window_encode(),
            ),
            (
                "window decoded from the start of a pipe",
                single(InputFeed::Stdin(spool.clone())),
                WINDOW_CS,
                window_encode(),
            ),
            (
                "window in a pipe with its index",
                single(InputFeed::Indexed(spool.clone())),
                WINDOW_CS,
                window_encode(),
            ),
        ];
        let mut windows = vec![("first output, copied", first)];
        for (number, (case, inputs, start_cs, video)) in jobs.into_iter().enumerate() {
            let written = job(inputs, start_cs, video, level.clone());
            let output = path(&format!("window-{number}"));
            windows.push((case, write(&config, output, written).await.0));
        }
        // As the server, a window in an output keeps its level.
        let window = job(
            entered,
            WINDOW_CS,
            cut_video_treatment(window_encode()),
            AudioLevel::Keep,
        );
        windows.push((
            "window in the first output",
            write(&config, path("entered"), window).await.0,
        ));

        for (case, bytes) in windows {
            match read_window(&bytes) {
                Ok(tracks) => {
                    println!("{source_name}, {case}: {tracks:?}");
                    for track in tracks {
                        if matches!(track.form, EditForm::Late { .. }) {
                            late.push((source_name, track.handler));
                        }
                    }
                }
                Err(error) => refused.push(format!("{source_name}, {case}: {error}")),
            }
        }
    }
    assert!(
        refused.is_empty(),
        "windows that the overlay cannot place:\n{}",
        refused.join("\n")
    );
    // The late tracks reach the overlay as empty edits: the form it moves is
    // the one checked here.
    for (source_name, handler) in [("sound late", "soun"), ("picture late", "vide")] {
        assert!(
            late.iter()
                .any(|(name, track)| *name == source_name && track == handler),
            "{source_name}: no window starts its `{handler}` track with an empty edit: {late:?}"
        );
    }
}
