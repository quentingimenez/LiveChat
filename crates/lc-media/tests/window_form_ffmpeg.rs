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
//! The windows come from every input the server reads: a whole file, a pipe
//! decoded from its start or with its index, a fragmented source entered at a
//! keyframe, the sound apart, a normalized output, a card laid over the video.
//! Each has a picture and a sound, as its source. Each track starts and ends
//! where the source has it, as ffprobe reads it, give or take a picture, the
//! priming of the sound and one AAC frame for production's ffmpeg; its sound
//! starts after its picture as in the source, within milliseconds from the
//! start of an output and half a picture from a window between two (see
//! [`expected`]). Not with the sound apart in a file that starts elsewhere than
//! the picture's (see [`why_undated`]), which only those windows escape.
//! These bounds let a whole window moved by up to 23 ms either way pass (the
//! margin of production's ffmpeg 5.1), and a cut window moved 30 ms early too.
//! A sound alone is streamed as an MP3, outside this contract: the test only
//! checks that it is one, which `alignLateTracks` leaves as it is (`null`, see
//! `mp4-timeline.test.mjs`).
//!
//! A change on one side (the window arguments of `lc_media::fragmented`, the
//! ffmpeg of production, the overlay) must look at the other. The
//! `media-ffmpeg` workflow runs the windows with production's ffmpeg (5.1,
//! Debian bookworm), then plays them through the overlay's own readers
//! (`apps/lc-overlay/dev/check-server-windows.mjs`, on the folder that
//! `LC_WINDOW_FORMS_DIR` names): each track where the edit lists of the window
//! place it, and within the same bounds. The nightly `ignored` job runs them
//! with Ubuntu's.
//!
//! The other tests check the reading of the forms without ffmpeg. The windows
//! need `ffmpeg` on the PATH:
//! `cargo test -p lc-media --test window_form_ffmpeg -- --ignored --nocapture`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lc_media::card_overlay::{CardOverlay, ProgressiveCard};
use lc_media::fragment_cut::{CutSearch, CutState};
use lc_media::fragmented::{
    cut_video_treatment, FragmentedJob, FragmentedOutput, InputFeed, OutputInputs, VideoTreatment,
};
use lc_media::growing::{growing_file, GrowingFile};
use lc_media::transcode::AudioLevel;
use lc_media::tweet_card::{CardVideoTarget, TweetCardContent, TweetVideo};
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
/// Folder where the real test writes its windows and where each may place its
/// tracks (`windows.json`, see [`expected_json`]), when set: the `media-ffmpeg`
/// workflow plays them through the overlay's readers.
const FORMS_DIR_VAR: &str = "LC_WINDOW_FORMS_DIR";

/// A window the pipeline wrote.
struct Window {
    case: &'static str,
    path: PathBuf,
    bytes: Vec<u8>,
    start_cs: u64,
    /// Whether its picture is encoded.
    encoded: bool,
    /// Whether its sound is copied from an output.
    sound_copied: bool,
    /// Why its dates are not checked against the source, if they are not.
    undated: Option<&'static str>,
}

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

/// Copies the `streams` of `from` into `to`, with these `movflags`, each
/// starting where it starts in `from`.
async fn copy(config: &MediaConfig, from: &Path, streams: &str, movflags: &str, to: &Path) {
    let args = [
        // A picture or a sound copied alone would otherwise start at zero.
        "-copyts",
        "-i",
        from.to_str().expect("utf-8 path"),
        "-map",
        streams,
        "-c",
        "copy",
        "-movflags",
        movflags,
        to.to_str().expect("utf-8 path"),
    ];
    ffmpeg(config, &args).await;
}

/// The fragmented source at `path`, downloaded into `spool` and entered where a
/// window at [`WINDOW_CS`] starts, as the server enters it.
async fn entered_source(config: &MediaConfig, path: &Path, spool: PathBuf) -> InputFeed {
    // As the server, the position counts from the start of the file.
    let start_us = (start_of(config, path).await * 1_000_000.0).round() as i64;
    let file = spooled(path, spool).await;
    let mut reader = std::fs::File::open(file.path()).expect("spool");
    match CutSearch::new(WINDOW_CS, start_us).advance(&mut reader, file.received(), true) {
        CutState::Found(cut) => InputFeed::Cut { file, cut },
        other => panic!("{} cannot be entered: {other:?}", path.display()),
    }
}

/// Where the file at `path` starts, as ffprobe reads it, seconds.
async fn start_of(config: &MediaConfig, path: &Path) -> f64 {
    let limit = Duration::from_secs(30);
    lc_media::probe::probe(&config.tools.ffprobe, path, limit)
        .await
        .expect("probe the file")
        .start_sec
        .expect("start of the file")
}

/// A tweet card laid over the video, as for a tweet that is streamed.
fn tweet_card(config: &MediaConfig, dir: &Path) -> Arc<CardOverlay> {
    let card = ProgressiveCard::Tweet {
        content: Box::new(TweetCardContent {
            author_name: "Someone".to_string(),
            author_handle: "someone".to_string(),
            text: "a tweet with a video".to_string(),
            video: Some(TweetVideo { aspect: 16.0 / 9.0 }),
            ..Default::default()
        }),
        target: CardVideoTarget::Parent,
    };
    let rendered = card.render(Some(320), Some(180)).expect("render the card");
    let target = card.target();
    let overlay =
        CardOverlay::write(&rendered, target, config.video.max_height, dir).expect("card pictures");
    Arc::new(overlay)
}

/// Where a track of a window starts and ends, seconds from the start of the
/// window.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Span {
    start: f64,
    end: f64,
}

/// The span of each track of the window at `path`, by handler (`vide`,
/// `soun`), as its packets give it: ffprobe applies the edit list as the
/// overlay places it (the empty edits before the track, then the media time of
/// the edit that starts it).
async fn spans(config: &MediaConfig, path: &Path) -> Vec<(String, Span)> {
    let output = tokio::process::Command::new(&config.tools.ffprobe)
        .args(["-v", "error", "-of", "json", "-show_entries"])
        .arg("packet=codec_type,pts_time,duration_time")
        .arg(path)
        .output()
        .await
        .expect("ffprobe runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let read: serde_json::Value = serde_json::from_slice(&output.stdout).expect("ffprobe JSON");
    let mut spans: Vec<(String, Span)> = Vec::new();
    for packet in read["packets"].as_array().expect("packets") {
        let handler = match packet["codec_type"].as_str() {
            Some("video") => "vide",
            Some("audio") => "soun",
            _ => continue,
        };
        let time = |key: &str| {
            packet[key]
                .as_str()
                .and_then(|time| time.parse::<f64>().ok())
        };
        let start = time("pts_time")
            .unwrap_or_else(|| panic!("{}: packet without date: {packet}", path.display()));
        // A packet may have no duration (the first of a copied sound).
        let end = start + time("duration_time").unwrap_or(0.0);
        match spans.iter_mut().find(|(known, _)| known == handler) {
            Some((_, span)) => {
                span.start = span.start.min(start);
                span.end = span.end.max(end);
            }
            None => spans.push((handler.to_string(), Span { start, end })),
        }
    }
    spans
}

/// One picture of the sources, seconds.
const PICTURE_SEC: f64 = 1.0 / 25.0;
/// One AAC frame of the sources and of the windows, seconds.
const AAC_FRAME_SEC: f64 = 1024.0 / 48_000.0;
/// Rounding of the dates, seconds: ffprobe prints microseconds, and the muxer
/// writes the empty edit before a late track in milliseconds, rounded down,
/// once in the source and once in the window.
const ROUNDING_SEC: f64 = 0.002;
/// How far production's ffmpeg (5.1) may date a whole window from where 6.1,
/// which measured [`expected`], dates it: one AAC frame, either way. The
/// repository records that 5.1 reads a fragmented file from the priming of its
/// sound, one frame before zero (`finalize.rs`), and starts an output there,
/// its picture one frame after zero (design spec, §4.1 step 7). Neither was
/// measured here; both move every track of a window together, which leaves
/// the start of its sound after the start of its picture as it is.
///
/// The widest edge is the first packet of a sound that starts after the
/// window: two frames and the rounding early on 6.1, 42.7 + 1.3 = 44.0 ms
/// measured; one frame more on 5.1, 65.3 ms. Its bound is two frames, the
/// rounding and one frame: 42.7 + 2 + 21.3 = 66.0 ms.
const FFMPEG_5_1_SEC: f64 = AAC_FRAME_SEC;
/// Two files start together when their starts are this close, seconds.
const SAME_START_SEC: f64 = 0.001;

/// Where an edge of a track may be, or how long after its picture a sound may
/// start, seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Bounds {
    low: f64,
    high: f64,
}

impl Bounds {
    /// From `early` before `at` to `late` after it.
    fn around(at: f64, early: f64, late: f64) -> Self {
        Self {
            low: at - early,
            high: at + late,
        }
    }

    /// The same, `margin` wider on each side.
    fn widened(self, margin: f64) -> Self {
        Self {
            low: self.low - margin,
            high: self.high + margin,
        }
    }

    fn holds(self, value: f64) -> bool {
        (self.low..=self.high).contains(&value)
    }
}

/// Where the tracks of a window may start and end (`[start, end]`, seconds
/// from the start of the window), and how long after its picture its sound may
/// start.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Expected {
    picture: [Bounds; 2],
    sound: [Bounds; 2],
    gap: Bounds,
}

/// What a window from `start_cs` may be, from a source whose picture starts
/// `picture_late` seconds after its start and its sound `sound_late` seconds
/// after it: each track where the source has it, both up to the end of the
/// source, give or take what ffmpeg 6.1 was measured to do, and the rounding
/// ([`ROUNDING_SEC`]); then [`FFMPEG_5_1_SEC`] wider on each edge.
///
/// - The picture starts at its first picture from there. An `encoded` picture
///   comes at a constant frame rate counted from the start of the window: a
///   picture that falls between two of its places comes at either, and so
///   does the last one. An encoded picture that starts after the window starts
///   with it: ffmpeg repeats its first picture until then.
/// - The first packet of an encoded sound comes before the sound by the
///   priming of the encoder, one AAC frame. 6.1 also keeps the priming of a
///   sound that starts after the window, one frame more; whether 5.1 does is
///   not measured: one frame or two. A sound copied from an output
///   (`sound_copied`) starts at its first whole frame from the start of the
///   window: up to one frame after it.
/// - The last packet of a sound ends after it by what fills its frame, and
///   ffprobe counts it whole, as the frame after: up to two frames.
///
/// How long after its picture the sound starts follows from those, without
/// the margin of 5.1: a sound moved from its picture by 30 ms is out of it, or
/// starts out of its own bounds (see the test below), and one moved by 58.6 ms,
/// as before PR 317, by far.
fn expected(
    picture_late: f64,
    sound_late: f64,
    start_cs: u64,
    encoded: bool,
    sound_copied: bool,
) -> Expected {
    let at = start_cs as f64 / 100.0;
    let end = SOURCE_SEC - at;
    // The first picture from the start of the window, and how much earlier or
    // later the window may show it.
    let (picture, early, late) = if picture_late >= at {
        let start = if encoded { 0.0 } else { picture_late - at };
        (start, 0.0, 0.0)
    } else {
        let skipped = ((at - picture_late) / PICTURE_SEC - 1e-6).ceil();
        let next = picture_late + skipped * PICTURE_SEC - at;
        if encoded && next > 1e-6 {
            (next, next, PICTURE_SEC - next)
        } else {
            (next, 0.0, 0.0)
        }
    };
    let picture = [
        Bounds::around(picture, early, late),
        Bounds::around(end, early, late),
    ];
    let sound_at = (sound_late - at).max(0.0);
    let sound_start = if sound_copied {
        Bounds::around(sound_at, 0.0, AAC_FRAME_SEC)
    } else if sound_late > at {
        Bounds::around(sound_at - AAC_FRAME_SEC, AAC_FRAME_SEC, 0.0)
    } else {
        Bounds::around(sound_at - AAC_FRAME_SEC, 0.0, 0.0)
    };
    let sound = [sound_start, Bounds::around(end, 0.0, 2.0 * AAC_FRAME_SEC)];
    let [picture, sound] =
        [picture, sound].map(|edges| edges.map(|edge| edge.widened(ROUNDING_SEC)));
    let gap = Bounds {
        low: sound[0].low - picture[0].high,
        high: sound[0].high - picture[0].low,
    };
    Expected {
        picture: picture.map(|edge| edge.widened(FFMPEG_5_1_SEC)),
        sound: sound.map(|edge| edge.widened(FFMPEG_5_1_SEC)),
        gap,
    }
}

/// What is wrong with the tracks of a window placed at `measured`, when it
/// should be as `expected` says.
fn misplaced(measured: &[(String, Span)], expected: &Expected) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut starts = [None, None];
    let tracks = [("vide", expected.picture), ("soun", expected.sound)];
    for ((handler, [start, end]), first) in tracks.into_iter().zip(&mut starts) {
        let Some((_, got)) = measured.iter().find(|(known, _)| known == handler) else {
            wrong.push(format!("no `{handler}` packet"));
            continue;
        };
        *first = Some(got.start);
        for (edge, got, bounds) in [("starts", got.start, start), ("ends", got.end, end)] {
            if !bounds.holds(got) {
                wrong.push(format!(
                    "`{handler}` {edge} at {got:.4} s, not within {:.4}..{:.4} s",
                    bounds.low, bounds.high
                ));
            }
        }
    }
    if let [Some(picture), Some(sound)] = starts {
        let gap = sound - picture;
        if !expected.gap.holds(gap) {
            wrong.push(format!(
                "the sound starts {gap:.4} s after the picture, not within {:.4}..{:.4} s",
                expected.gap.low, expected.gap.high
            ));
        }
    }
    wrong
}

/// The tracks of `measured`, the picture moved by `picture` seconds and the
/// sound by `sound`.
fn shifted(measured: &[(String, Span)], picture: f64, sound: f64) -> Vec<(String, Span)> {
    measured
        .iter()
        .map(|(handler, span)| {
            let by = if handler == "vide" { picture } else { sound };
            let span = Span {
                start: span.start + by,
                end: span.end + by,
            };
            (handler.clone(), span)
        })
        .collect()
}

/// Windows as ffmpeg 6.1 wrote them hold, and would as 5.1 may date them; a
/// sound moved from its picture does not, nor a window moved whole.
#[test]
fn a_window_is_expected_where_its_source_has_its_tracks() {
    let placed = |picture: [f64; 2], sound: [f64; 2]| {
        let span = |[start, end]: [f64; 2]| Span { start, end };
        vec![
            ("vide".to_string(), span(picture)),
            ("soun".to_string(), span(sound)),
        ]
    };
    // Measured on the real windows (ffmpeg 6.1.1): a picture between two
    // places at 0 or 0.04 s, the sound one or two frames early, or copied.
    let measured = [
        (
            "first output of a late sound",
            expected(0.0, 1.0, 0, false, false),
            placed([0.0, 6.0], [0.956, 6.012]),
        ),
        (
            "first output, on time",
            expected(0.0, 0.0, 0, true, false),
            placed([0.0, 6.0], [-0.021_333, 6.016]),
        ),
        (
            "first output of a late picture, copied",
            expected(1.0, 0.0, 0, false, false),
            placed([1.0, 6.0], [-0.021_333, 6.016]),
        ),
        (
            "first output of a late picture, encoded",
            expected(1.0, 0.0, 0, true, false),
            placed([0.0, 6.0], [-0.021_333, 6.016]),
        ),
        (
            "window, picture at the start",
            expected(0.0, 1.0, 234, true, false),
            placed([0.0, 3.68], [-0.021_333, 3.690_7]),
        ),
        (
            "window, picture one place later",
            expected(0.0, 0.0, 234, true, false),
            placed([0.04, 3.68], [-0.021_333, 3.690_7]),
        ),
        (
            "window in an output",
            expected(0.0, 1.0, 234, true, true),
            placed([0.04, 3.68], [0.002, 3.671_3]),
        ),
    ];
    for (name, expected, window) in &measured {
        assert_eq!(misplaced(window, expected), Vec::<String>::new(), "{name}");
        for shift in [-FFMPEG_5_1_SEC, FFMPEG_5_1_SEC] {
            let moved = shifted(window, shift, shift);
            assert_eq!(
                misplaced(&moved, expected),
                Vec::<String>::new(),
                "{name}, 5.1"
            );
        }
        // A sound copied from an output may start up to a frame late, after
        // a picture between two places: one 30 ms later is not seen there.
        let copied = *name == "window in an output";
        for desync in [-0.0586, 0.0586, -0.03, 0.03] {
            if copied && desync > 0.0 && desync < 0.05 {
                continue;
            }
            let moved = shifted(window, 0.0, desync);
            assert!(
                !misplaced(&moved, expected).is_empty(),
                "{name}, sound moved by {desync} s"
            );
        }
        for whole in [-0.06, 0.06] {
            let moved = shifted(window, whole, whole);
            assert!(
                !misplaced(&moved, expected).is_empty(),
                "{name}, moved by {whole} s"
            );
        }
    }
    let on_time = expected(0.0, 0.0, 234, true, false);
    let window = placed([0.04, 3.68], [-0.081_333, 3.690_7]);
    assert_eq!(
        misplaced(&window, &on_time),
        [
            "`soun` starts at -0.0813 s, not within -0.0447..0.0020 s",
            "the sound starts -0.1213 s after the picture, not within -0.0653..-0.0173 s"
        ]
    );
    let silent = vec![(
        "vide".to_string(),
        Span {
            start: 0.04,
            end: 3.68,
        },
    )];
    assert_eq!(misplaced(&silent, &on_time), ["no `soun` packet"]);
}

/// Why the dates of a window are not checked against its source, if they are
/// not: with the sound apart in a file that does not start with the file of
/// the picture. The server counts each file of `OutputInputs::Split` from its
/// own start, and seeks the sound of a window entered at a keyframe from its
/// own start too (`build_fragmented_args` in `lc_media::fragmented` gives
/// ffmpeg two inputs without a common clock), so a sound or a picture that
/// starts late in its own file comes out on time. A known defect, whose fix
/// checks these windows too; until then their form and their tracks are
/// checked, and no date of theirs is taken for right. Files that start
/// together are read right: their windows are checked. The real test pins
/// which windows go unchecked.
fn why_undated(apart: Option<(f64, f64)>) -> Option<&'static str> {
    apart
        .filter(|(picture, sound)| (picture - sound).abs() > SAME_START_SEC)
        .map(|_| "the sound apart in a file that does not start with the picture's")
}

/// The entry of a window in `windows.json`, as the overlay's check reads it
/// (`readEntry`): its file, its name, and where its tracks may be (`expected`)
/// or why its dates are not checked (`undated`).
fn manifest_entry(file: &str, window: &str, dates: Result<Expected, &str>) -> serde_json::Value {
    match dates {
        Ok(expected) => serde_json::json!({
            "file": file,
            "window": window,
            "expected": expected_json(&expected),
        }),
        Err(reason) => serde_json::json!({ "file": file, "window": window, "undated": reason }),
    }
}

/// The entries of [`manifest_entry`], as the tests of the overlay's check read
/// them (`check-server-windows.test.mjs`): changing the keys on one side fails
/// the tests of the other.
const MANIFEST_FIXTURE: &str =
    include_str!("../../../apps/lc-overlay/dev/tests/fixtures/server-windows.json");

#[test]
fn the_manifest_has_the_keys_the_overlay_check_reads() {
    let bounds = |low, high| Bounds { low, high };
    let expected = Expected {
        picture: [bounds(-0.01, 0.01), bounds(0.0, 10.0)],
        sound: [bounds(0.89, 0.91), bounds(0.0, 10.0)],
        gap: bounds(0.89, 0.91),
    };
    let written = serde_json::json!({
        "windows": [
            manifest_entry("window.mp4", "dated", Ok(expected)),
            manifest_entry("window.mp4", "undated", Err("a reason")),
        ],
    });
    let fixture: serde_json::Value = serde_json::from_str(MANIFEST_FIXTURE).expect("fixture");
    assert_eq!(written, fixture);
}

/// `expected` as the overlay's check reads it: `[low, high]` for each edge of
/// each track, and for how long after its picture the sound starts (`gap`).
fn expected_json(expected: &Expected) -> serde_json::Value {
    let pair = |bounds: Bounds| serde_json::json!([bounds.low, bounds.high]);
    let edges =
        |[start, end]: [Bounds; 2]| serde_json::json!({ "start": pair(start), "end": pair(end) });
    serde_json::json!({
        "vide": edges(expected.picture),
        "soun": edges(expected.sound),
        "gap": pair(expected.gap),
    })
}

/// Whether `bytes` begin as an MP3: an ID3 tag or a frame.
fn is_mp3(bytes: &[u8]) -> bool {
    bytes.starts_with(b"ID3") || matches!(bytes, [0xff, second, ..] if second & 0xe0 == 0xe0)
}

#[test]
fn an_mp3_begins_with_its_tag_or_a_frame() {
    assert!(is_mp3(b"ID3\x04\x00"));
    assert!(is_mp3(&[0xff, 0xfb, 0x90]));
    assert!(!is_mp3(&sound_late_window()));
    assert!(!is_mp3(&[0xff, 0x1b]));
    assert!(!is_mp3(&[]));
}

/// Every window the server writes, from every input it reads, on sources whose
/// picture or sound starts late, has a form the overlay can place, a picture
/// and a sound, each where the source has it.
///
/// The windows that NVENC encodes in production are encoded here by libx264
/// without B-frames, as NVENC is set.
#[tokio::test]
#[ignore = "nécessite ffmpeg/ffprobe installés"]
async fn windows_have_the_form_the_overlay_aligns() {
    let config = MediaConfig::default();
    let dir = tempfile::tempdir().expect("tempdir");
    let level = AudioLevel::Gain {
        gain_db: 3.0,
        limit: 0.89,
    };
    let card = tweet_card(&config, dir.path());
    // The overlay's own readers play the windows written there: see
    // `apps/lc-overlay/dev/check-server-windows.mjs`.
    let forms_dir = std::env::var_os(FORMS_DIR_VAR).map(PathBuf::from);
    if let Some(dir) = &forms_dir {
        std::fs::create_dir_all(dir).expect("windows folder");
    }
    let mut played = Vec::new();
    let mut refused = Vec::new();
    let mut late = Vec::new();
    let mut undated = Vec::new();
    for (index, (source_name, picture_late, sound_late)) in [
        ("on time", 0.0, 0.0),
        ("sound late", 0.0, 1.0),
        ("picture late", 1.0, 0.0),
    ]
    .into_iter()
    .enumerate()
    {
        let path = |what: &str| dir.path().join(format!("{index}-{what}"));
        let source = path("source.mp4");
        make_source(&config, &source, picture_late, sound_late).await;
        // The same source as it may be downloaded: its picture and its sound
        // apart, or fragmented as YouTube's DASH, whose edit lists ffmpeg's
        // DASH muxer keeps.
        let (video, sound) = (path("video.mp4"), path("sound.m4a"));
        copy(&config, &source, "0:v", "+faststart", &video).await;
        copy(&config, &source, "0:a", "+faststart", &sound).await;
        let (dash, video_dash) = (path("dash.mp4"), path("video-dash.mp4"));
        let fragmented = "dash+frag_keyframe+empty_moov+default_base_moof+global_sidx";
        let edited = "dash+frag_keyframe+empty_moov+delay_moov+default_base_moof+global_sidx";
        copy(&config, &source, "0", edited, &dash).await;
        copy(&config, &source, "0:v", fragmented, &video_dash).await;

        let file = |path: &Path| InputFeed::File(path.to_path_buf());
        let apart = |video: InputFeed| OutputInputs::Split {
            video,
            audio: sound.clone(),
        };
        let with_card = |mut written: FragmentedJob| {
            written.card = Some(Arc::clone(&card));
            written
        };
        let first = job(
            single(file(&source)),
            0,
            VideoTreatment::Copy,
            level.clone(),
        );
        let (first, first_output) = write(&config, path("first.mp4"), first).await;
        let mut reader = std::fs::File::open(first_output.path()).expect("first output");
        let received = first_output.received();
        let cut = match CutSearch::new(WINDOW_CS, 0).advance(&mut reader, received, true) {
            CutState::Found(cut) => cut,
            other => panic!("{source_name}: the first output cannot be entered: {other:?}"),
        };
        let window = |inputs| job(inputs, WINDOW_CS, window_encode(), level.clone());
        // The sound apart is read right when its file starts with the picture's.
        let starts = (
            start_of(&config, &video).await,
            start_of(&config, &sound).await,
        );
        println!(
            "{source_name}: picture file from {} s, sound file from {} s",
            starts.0, starts.1
        );
        let jobs = vec![
            (
                "first output, encoded",
                job(single(file(&source)), 0, first_encode(), level.clone()),
            ),
            ("window in the whole file", window(single(file(&source)))),
            (
                "window decoded from the start of a pipe",
                window(single(InputFeed::Stdin(
                    spooled(&source, path("spool.mp4")).await,
                ))),
            ),
            (
                "window in a pipe with its index",
                window(single(InputFeed::Indexed(
                    spooled(&source, path("indexed.mp4")).await,
                ))),
            ),
            (
                "window in a fragmented source",
                window(single(
                    entered_source(&config, &dash, path("dash-spool.mp4")).await,
                )),
            ),
            // As the server, a window in an output keeps the level of the output.
            (
                "window in the first output",
                job(
                    OutputInputs::Normalized {
                        output: first_output.clone(),
                        cut,
                    },
                    WINDOW_CS,
                    cut_video_treatment(window_encode()),
                    AudioLevel::Keep,
                ),
            ),
            (
                "first output, sound apart",
                job(apart(file(&video)), 0, VideoTreatment::Copy, level.clone()),
            ),
            (
                "window in the whole file, sound apart",
                window(apart(file(&video))),
            ),
            (
                "window decoded from the start of a pipe, sound apart",
                window(apart(InputFeed::Stdin(
                    spooled(&video, path("video-spool.mp4")).await,
                ))),
            ),
            (
                "window in a fragmented source, sound apart",
                window(apart(
                    entered_source(&config, &video_dash, path("video-dash-spool.mp4")).await,
                )),
            ),
            (
                "first output with a card",
                with_card(job(single(file(&source)), 0, first_encode(), level.clone())),
            ),
            (
                "window with a card",
                with_card(window(single(file(&source)))),
            ),
        ];
        let mut windows = vec![Window {
            case: "first output, copied",
            path: first_output.path().to_path_buf(),
            bytes: first,
            start_cs: 0,
            encoded: false,
            sound_copied: false,
            undated: None,
        }];
        for (number, (case, written)) in jobs.into_iter().enumerate() {
            let output = path(&format!("window-{number}.mp4"));
            let start_cs = written.start_cs;
            let encoded = matches!(written.video, VideoTreatment::Encode { .. });
            let sound_copied = matches!(written.inputs, OutputInputs::Normalized { .. });
            let apart = matches!(written.inputs, OutputInputs::Split { .. });
            let undated = why_undated(apart.then_some(starts));
            let (bytes, output) = write(&config, output, written).await;
            windows.push(Window {
                case,
                path: output.path().to_path_buf(),
                bytes,
                start_cs,
                encoded,
                sound_copied,
                undated,
            });
        }
        // A sound alone is an MP3, outside the contract.
        for start_cs in [0, WINDOW_CS] {
            let sound_only = job(
                single(file(&source)),
                start_cs,
                VideoTreatment::NoVideo,
                level.clone(),
            );
            let output = path(&format!("sound-{start_cs}.mp3"));
            let (bytes, _) = write(&config, output, sound_only).await;
            if !is_mp3(&bytes) {
                let start = &bytes[..bytes.len().min(8)];
                refused.push(format!(
                    "{source_name}, sound alone from {start_cs} cs: not an MP3, begins with {start:?}"
                ));
            }
        }

        for window in windows {
            let name = format!("{source_name}, {}", window.case);
            match read_window(&window.bytes) {
                Ok(tracks) => {
                    println!("{name}: {tracks:?}");
                    let handlers: Vec<&str> =
                        tracks.iter().map(|track| track.handler.as_str()).collect();
                    if handlers.len() != 2
                        || !handlers.contains(&"vide")
                        || !handlers.contains(&"soun")
                    {
                        refused.push(format!(
                            "{name}: tracks {handlers:?}, not a picture and a sound"
                        ));
                    }
                    for track in tracks {
                        if matches!(track.form, EditForm::Late { .. }) {
                            late.push((source_name, track.handler));
                        }
                    }
                }
                Err(error) => refused.push(format!("{name}: {error}")),
            }
            let measured = spans(&config, &window.path).await;
            println!("{name}: {measured:?}");
            let dates = match window.undated {
                None => Ok(expected(
                    picture_late,
                    sound_late,
                    window.start_cs,
                    window.encoded,
                    window.sound_copied,
                )),
                Some(reason) => {
                    undated.push(name.clone());
                    Err(reason)
                }
            };
            if let Ok(expected) = &dates {
                for wrong in misplaced(&measured, expected) {
                    refused.push(format!("{name}: {wrong}"));
                }
            }
            if let Some(dir) = &forms_dir {
                let file = format!("{index}-{}.mp4", played.len());
                std::fs::copy(&window.path, dir.join(&file)).expect("copy the window");
                played.push(manifest_entry(&file, &name, dates));
            }
        }
    }
    if let Some(dir) = &forms_dir {
        let manifest = serde_json::json!({ "windows": played });
        let text = serde_json::to_string_pretty(&manifest).expect("manifest");
        std::fs::write(dir.join("windows.json"), text).expect("write the manifest");
    }
    assert!(
        refused.is_empty(),
        "windows that the overlay cannot place, or not where their source has them:\n{}",
        refused.join("\n")
    );
    // Only the windows of a sound apart in a file that does not start with the
    // picture's go without their dates: a wider exclusion fails here.
    let apart = [
        "first output, sound apart",
        "window in the whole file, sound apart",
        "window decoded from the start of a pipe, sound apart",
        "window in a fragmented source, sound apart",
    ];
    let pinned: Vec<String> = ["sound late", "picture late"]
        .iter()
        .flat_map(|source| apart.map(|case| format!("{source}, {case}")))
        .collect();
    assert_eq!(undated, pinned, "the windows whose dates are not checked");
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
