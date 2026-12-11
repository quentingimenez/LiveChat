//! Black borders of a video, found with ffmpeg's `cropdetect`.
//!
//! The players hide the borders at display (see [`VideoCrop`]): the file is
//! never cropped, so a copied stream stays copied and the progressive play
//! keeps its speed. Two readings:
//!
//! - [`CropDetector`]: the first seconds of a source still being downloaded,
//!   piped into ffmpeg next to the loudness meter, so the first `play` of a
//!   link already carries its crop;
//! - [`detect_in_file`]: the keyframes of a finished file, spread over the
//!   whole media (the cached asset).
//!
//! For each frame, `cropdetect` logs the first and last rows and columns that
//! are not black. A frame that is all black logs an inverted box, which is
//! ignored. The crop then keeps two promises:
//!
//! - **majority**: a band is hidden when at least [`MAJORITY_PERCENT`] of the
//!   frames with a picture leave it black (every frame, up to four). A dark
//!   frame or a fade from black never hides what most frames show, and a
//!   video that changes its layout for a short part (a full-frame ending
//!   after a letterboxed film) is judged on most of its length;
//! - **letterbox only**: an axis hides two bands only when they are about
//!   as thick (a letterbox, or a pillarbox); otherwise each end hides the
//!   smaller of the two. A caption written in a black band, or one dark side
//!   of a scene, is never cut.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use lc_domain::VideoCrop;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

use crate::config::MediaConfig;
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::growing::GrowingFile;
use crate::loudness_live::feed;
use crate::process;

/// The filter, one box per frame (`reset=1`) from the first frame (`skip=0`).
///
/// `limit` below 1 is a part of the largest sample value: 24/255 at any bit
/// depth (an integer would be a raw value, much darker on a 10-bit video).
pub const CROPDETECT_FILTER: &str = "cropdetect=limit=0.0941:round=2:reset=1:skip=0";

/// Seconds of a growing source read before deciding.
pub const GROWING_SECONDS: f64 = 3.0;

/// Most keyframes read in a finished file: a long video is judged on its
/// first minutes rather than decoded to its end.
pub const FILE_MAX_FRAMES: &str = "120";

/// Longest reading of a finished file.
const FILE_TIMEOUT: Duration = Duration::from_secs(60);

/// Fewest frames with some picture needed to decide.
pub const MIN_FRAMES: usize = 2;

/// Share of the frames with a picture, in percent, that a hidden band must
/// leave black (rounded up: up to four frames, all of them).
pub const MAJORITY_PERCENT: usize = 80;

/// Smallest border worth hiding, in ten-thousandths of the side (1.5 %): below
/// it, a band is noise of the encoder or a frame of the shot.
pub const MIN_BORDER: u16 = 150;

/// Largest difference between the two bands of a letterbox, in ten-thousandths
/// of the side (1 %): the encoder blurs the edges of the picture by a few
/// rows, not more.
pub const BAND_SLACK: u16 = 100;

/// Smallest picture left on an axis, in ten-thousandths of the side (15 %).
/// A wide film inside a vertical frame keeps 24 % of its height; less than
/// this is a mostly black video with a small bright spot, not a letterbox.
pub const MIN_KEPT: u16 = 1_500;

/// Largest log kept from one reading.
const MAX_LOG_BYTES: usize = 1024 * 1024;

/// Rows and columns of a frame that are not black, as `cropdetect` logs them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameBox {
    /// First column that is not black.
    pub x1: i64,
    /// Last column that is not black.
    pub x2: i64,
    /// First row that is not black.
    pub y1: i64,
    /// Last row that is not black.
    pub y2: i64,
}

/// What a reading concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CropVerdict {
    /// Too few frames with a picture, or no frame size: nothing is known.
    Undecided,
    /// The whole picture is shown.
    Uncropped,
    /// These borders are hidden.
    Cropped(VideoCrop),
}

impl CropVerdict {
    /// The crop to show, `None` when nothing is hidden or nothing is known.
    pub fn crop(self) -> Option<VideoCrop> {
        match self {
            Self::Cropped(crop) => Some(crop),
            Self::Undecided | Self::Uncropped => None,
        }
    }
}

/// The box of one `cropdetect` line (`… x1:0 x2:719 y1:436 y2:839 w:… crop=…`).
pub fn parse_frame_box(line: &str) -> Option<FrameBox> {
    let value = |name: &str| {
        line.split_whitespace()
            .find_map(|token| token.strip_prefix(name))
            .and_then(|value| value.parse::<i64>().ok())
    };
    Some(FrameBox {
        x1: value("x1:")?,
        x2: value("x2:")?,
        y1: value("y1:")?,
        y2: value("y2:")?,
    })
}

/// Size of the frames `cropdetect` read, from the output stream ffmpeg
/// describes (`Stream #0:0: Video: wrapped_avframe, yuv420p, 720x1280 …`).
///
/// It is the size after rotation, as the players show it: the probed size of
/// the file is not, for a video recorded sideways.
pub fn parse_frame_size(log: &str) -> Option<(u32, u32)> {
    let line = log
        .lines()
        .find(|line| line.contains("Video: wrapped_avframe"))?;
    line.split(|c: char| c.is_whitespace() || c == ',')
        .find_map(|token| {
            let (width, height) = token.split_once('x')?;
            let digits = |part: &str| {
                !part.is_empty()
                    && !part.starts_with('0')
                    && part.bytes().all(|b| b.is_ascii_digit())
            };
            if !digits(width) || !digits(height) {
                return None;
            }
            Some((width.parse().ok()?, height.parse().ok()?))
        })
}

/// Decides the crop of a `width` × `height` picture from the boxes of its
/// frames (see the module for the two promises it keeps).
pub fn decide_crop(width: u32, height: u32, boxes: &[FrameBox]) -> CropVerdict {
    // A frame of no width has no box inside it: it decides nothing.
    let (width, height) = (i64::from(width), i64::from(height));
    let inside = |first: i64, last: i64, side: i64| 0 <= first && first <= last && last < side;
    let pictured: Vec<&FrameBox> = boxes
        .iter()
        .filter(|frame| inside(frame.x1, frame.x2, width) && inside(frame.y1, frame.y2, height))
        .collect();
    if pictured.len() < MIN_FRAMES {
        return CropVerdict::Undecided;
    }
    // The thickest band, in pixels, that the majority of the frames leave black.
    let majority = (pictured.len() * MAJORITY_PERCENT).div_ceil(100);
    let band = |black: &dyn Fn(&FrameBox) -> i64| {
        let mut bands: Vec<i64> = pictured.iter().map(|frame| black(frame)).collect();
        bands.sort_unstable();
        bands[bands.len() - majority]
    };
    let (left, right) = borders(
        band(&|frame| frame.x1),
        band(&|frame| width - 1 - frame.x2),
        width,
    );
    let (top, bottom) = borders(
        band(&|frame| frame.y1),
        band(&|frame| height - 1 - frame.y2),
        height,
    );
    match VideoCrop::new(top, right, bottom, left) {
        Some(crop) if left > 0 || top > 0 => CropVerdict::Cropped(crop),
        _ => CropVerdict::Uncropped,
    }
}

/// Ten-thousandths of `side` hidden at each end of an axis whose black bands
/// are `first` and `second` pixels thick, each rounded down (never more than
/// its band).
///
/// Two bands within [`BAND_SLACK`] of each other are a letterbox: each is
/// hidden whole, so no thin black line is left by an encoder that blurred one
/// edge more. Otherwise each end hides the smaller band. Nothing is hidden when
/// that is too thin to matter or would leave too little picture.
fn borders(first: i64, second: i64, side: i64) -> (u16, u16) {
    let whole = i64::from(VideoCrop::WHOLE);
    let part = |pixels: i64| pixels.saturating_mul(whole) / side;
    let (first, second) = (part(first), part(second));
    let (first, second) = if (first - second).abs() <= i64::from(BAND_SLACK) {
        (first, second)
    } else {
        (first.min(second), first.min(second))
    };
    let kept = whole - first - second;
    if first.min(second) < i64::from(MIN_BORDER) || kept < i64::from(MIN_KEPT) {
        return (0, 0);
    }
    (
        u16::try_from(first).unwrap_or(0),
        u16::try_from(second).unwrap_or(0),
    )
}

/// Verdict of a whole `cropdetect` log.
pub fn verdict_from_log(log: &str) -> CropVerdict {
    let Some((width, height)) = parse_frame_size(log) else {
        return CropVerdict::Undecided;
    };
    let boxes: Vec<FrameBox> = log
        .lines()
        .filter(|line| line.contains("cropdetect"))
        .filter_map(parse_frame_box)
        .collect();
    decide_crop(width, height, &boxes)
}

/// ffmpeg arguments reading the video piped on stdin. The reading has no end
/// of its own: the detector stops it after [`GROWING_SECONDS`] (see
/// [`GrowingWindow`]).
pub fn growing_args() -> Vec<String> {
    [
        "-hide_banner",
        "-nostats",
        "-i",
        "pipe:0",
        "-map",
        "0:V:0",
        "-an",
        "-sn",
        "-vf",
        CROPDETECT_FILTER,
        "-f",
        "null",
        "-",
    ]
    .map(String::from)
    .to_vec()
}

/// ffmpeg arguments reading the keyframes of a finished file: only they are
/// decoded, so the whole media is sampled for a fraction of its decoding.
pub fn file_args(input: &Path) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostats", "-skip_frame", "nokey", "-i"]
        .map(String::from)
        .to_vec();
    args.push(input.display().to_string());
    args.extend(
        [
            "-map",
            "0:V:0",
            "-an",
            "-sn",
            "-frames:v",
            FILE_MAX_FRAMES,
            "-vf",
            CROPDETECT_FILTER,
            "-f",
            "null",
            "-",
        ]
        .map(String::from),
    );
    args
}

/// Reads the black borders of a finished video file.
pub async fn detect_in_file(config: &MediaConfig, input: &Path) -> MediaResult<CropVerdict> {
    let output = process::run_command(
        &config.tools.ffmpeg,
        &file_args(input),
        FILE_TIMEOUT,
        MediaErrorCode::TranscodeFailed,
    )
    .await?;
    Ok(verdict_from_log(&output.stderr))
}

/// A running reading of the first seconds of a [`GrowingFile`].
///
/// Dropping it stops ffmpeg, like [`CropDetector::abort`].
pub struct CropDetector {
    verdict: watch::Receiver<Option<CropVerdict>>,
    stop: watch::Sender<bool>,
}

impl CropDetector {
    /// Starts reading `input` from its first byte. Needs a tokio runtime.
    pub fn spawn(config: &MediaConfig, input: GrowingFile) -> MediaResult<Self> {
        let program = config.tools.ffmpeg.display().to_string();
        let failure = |message: String| MediaError::new(MediaErrorCode::TranscodeFailed, message);
        let mut child = Command::new(&config.tools.ffmpeg)
            .args(growing_args())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| failure(format!("impossible de lancer {program} : {error}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| failure(format!("entrée de {program} indisponible")))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| failure(format!("sortie d'erreur de {program} indisponible")))?;

        let (verdict_tx, verdict) = watch::channel(None);
        let (stop, mut stopped) = watch::channel(false);
        tokio::spawn(async move {
            let feeder = tokio::spawn(feed(input.reader(0), stdin));
            let read = async {
                let log = read_growing_log(stderr).await;
                // Past its window, ffmpeg would wait for the end of the source.
                let _killed = child.start_kill();
                let _exited = child.wait().await;
                verdict_from_log(&log)
            };
            let verdict = tokio::select! {
                verdict = read => verdict,
                // A dropped detector closes the channel: stop in that case too.
                _ = stopped.wait_for(|stop| *stop) => CropVerdict::Undecided,
            };
            // The reading is over: the rest of the source is not its business.
            feeder.abort();
            verdict_tx.send_replace(Some(verdict));
        });
        Ok(Self { verdict, stop })
    }

    /// Waits for the reading to end.
    pub async fn verdict(&self) -> CropVerdict {
        let mut verdict = self.verdict.clone();
        let decided = verdict.wait_for(Option::is_some).await;
        decided
            .ok()
            .and_then(|state| *state)
            .unwrap_or(CropVerdict::Undecided)
    }

    /// Stops ffmpeg; the verdict becomes [`CropVerdict::Undecided`].
    pub fn abort(&self) {
        self.stop.send_replace(true);
    }
}

/// Time of the frame of one `cropdetect` line (`… pts:3003 t:0.033367 …`),
/// seconds.
fn parse_frame_time(line: &str) -> Option<f64> {
    line.split_whitespace()
        .find_map(|token| token.strip_prefix("t:"))
        .and_then(|value| value.parse::<f64>().ok())
}

/// The first [`GROWING_SECONDS`] of a growing reading, from its first frame.
///
/// ffmpeg's own `-t` cannot end this reading: since ffmpeg 7, a thread reads
/// the input and waits for more of an input that stays open, and ffmpeg only
/// exits once that thread returns, at the end of the download.
#[derive(Default)]
struct GrowingWindow {
    first: Option<f64>,
}

impl GrowingWindow {
    /// Whether `line` is a frame past the window: the reading is over.
    fn is_past(&mut self, line: &str) -> bool {
        if !line.contains("cropdetect") {
            return false;
        }
        let Some(time) = parse_frame_time(line) else {
            return false;
        };
        let first = *self.first.get_or_insert(time);
        time - first >= GROWING_SECONDS
    }
}

/// ffmpeg's log up to the end of its [`GrowingWindow`], at most
/// [`MAX_LOG_BYTES`]: it returns at the first frame past the window, or at
/// the end of the log when the source is shorter.
async fn read_growing_log(stderr: impl AsyncRead + Unpin) -> String {
    let mut log = BufReader::new(stderr);
    let mut window = GrowingWindow::default();
    let mut kept = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        match log.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) if window.is_past(&String::from_utf8_lossy(&line)) => break,
            Ok(read) => {
                let room = MAX_LOG_BYTES.saturating_sub(kept.len());
                kept.extend_from_slice(&line[..read.min(room)]);
            }
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn frame(x1: i64, x2: i64, y1: i64, y2: i64) -> FrameBox {
        FrameBox { x1, x2, y1, y2 }
    }

    /// A 720×1280 frame whose picture fills rows 436 to 839 (a 16:9 film in a
    /// vertical frame).
    const LETTERBOX: FrameBox = FrameBox {
        x1: 0,
        x2: 719,
        y1: 436,
        y2: 839,
    };

    #[test]
    fn reads_the_box_of_a_cropdetect_line() {
        let line = "[Parsed_cropdetect_0 @ 0x55d1c0] x1:0 x2:719 y1:436 y2:839 w:720 h:404 \
                    x:0 y:436 pts:3003 t:0.033367 crop=720:404:0:436";
        assert_eq!(parse_frame_box(line), Some(LETTERBOX));
        let black = "[Parsed_cropdetect_0 @ 0x1] x1:719 x2:0 y1:1279 y2:0 w:-718 h:-1278 \
                     x:718 y:1278 pts:0 t:0.000000 crop=-718:-1278:718:1278";
        assert_eq!(parse_frame_box(black), Some(frame(719, 0, 1279, 0)));
        assert_eq!(parse_frame_box("frame=  90 fps=0.0 q=-0.0 size=N/A"), None);
        assert_eq!(parse_frame_box("x1:0 x2:719 y1:436"), None);
        assert_eq!(parse_frame_box("x1:zero x2:719 y1:436 y2:839"), None);
    }

    #[test]
    fn reads_the_frame_size_of_the_output_stream() {
        let log = "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'pipe:0':\n\
                   \x20 Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), \
                   yuv420p(progressive), 1280x720, 1180 kb/s, 30 fps\n\
                   Output #0, null, to 'pipe:':\n\
                   \x20 Stream #0:0(und): Video: wrapped_avframe, yuv420p(progressive), \
                   720x1280 [SAR 1:1 DAR 9:16], q=2-31, 200 kb/s, 30 fps\n";
        // The output (rotated) size, not the input's.
        assert_eq!(parse_frame_size(log), Some((720, 1280)));
        assert_eq!(
            parse_frame_size("Stream #0:0: Video: h264, 720x1280\n"),
            None
        );
        // An address, a size padded, signed or cut short is not a size.
        for token in [
            "0x55d1",
            "0x1280",
            "0720x1280",
            "+720x1280",
            "x1280",
            "720x",
        ] {
            let line = format!("Stream #0:0: Video: wrapped_avframe, yuv420p, {token}\n");
            assert_eq!(parse_frame_size(&line), None, "{token}");
        }
    }

    #[test]
    fn a_letterbox_hides_its_two_equal_bands() {
        let verdict = decide_crop(720, 1280, &[LETTERBOX, LETTERBOX, LETTERBOX]);
        // 436 rows at the top and 440 at the bottom, of 1280, rounded down:
        // each band goes whole, no black line is left.
        assert_eq!(
            verdict,
            CropVerdict::Cropped(VideoCrop::new(3_406, 0, 3_437, 0).unwrap())
        );
    }

    #[test]
    fn a_full_picture_hides_nothing() {
        let full = frame(0, 719, 0, 1279);
        assert_eq!(
            decide_crop(720, 1280, &[full, full]),
            CropVerdict::Uncropped
        );
    }

    #[test]
    fn a_frame_all_black_is_ignored_and_a_brighter_frame_widens_the_picture() {
        let black = frame(719, 0, 1279, 0);
        let fading = frame(120, 719, 436, 839);
        let verdict = decide_crop(720, 1280, &[black, black, fading, LETTERBOX]);
        assert_eq!(verdict.crop(), VideoCrop::new(3_406, 0, 3_437, 0));
    }

    #[test]
    fn too_few_frames_with_a_picture_decide_nothing() {
        let black = frame(719, 0, 1279, 0);
        assert_eq!(decide_crop(720, 1280, &[]), CropVerdict::Undecided);
        assert_eq!(decide_crop(720, 1280, &[LETTERBOX]), CropVerdict::Undecided);
        assert_eq!(
            decide_crop(720, 1280, &[LETTERBOX, black, black]),
            CropVerdict::Undecided
        );
        assert_eq!(
            decide_crop(0, 1280, &[LETTERBOX, LETTERBOX]),
            CropVerdict::Undecided
        );
    }

    #[test]
    fn a_caption_in_one_band_keeps_the_same_height_on_the_other_side() {
        // White text from row 250 in the top band; the bottom band starts at 840.
        let caption = frame(0, 719, 250, 839);
        let verdict = decide_crop(720, 1280, &[caption, caption]);
        // Each end hides the smaller band: 250 rows, not 440.
        assert_eq!(verdict.crop(), VideoCrop::new(1_953, 0, 1_953, 0));
    }

    #[test]
    fn bands_one_percent_apart_go_whole_and_further_apart_go_at_the_smaller() {
        // 1 % of 1000 rows is 10: 200 and 210 rows are one letterbox.
        let close = frame(0, 719, 200, 789);
        assert_eq!(
            decide_crop(720, 1000, &[close, close]).crop(),
            VideoCrop::new(2_000, 0, 2_100, 0)
        );
        // 200 and 211 rows are not: each end hides 200.
        let apart = frame(0, 719, 200, 788);
        assert_eq!(
            decide_crop(720, 1000, &[apart, apart]).crop(),
            VideoCrop::new(2_000, 0, 2_000, 0)
        );
    }

    #[test]
    fn a_band_used_by_a_fifth_of_the_frames_is_still_hidden() {
        // A full-frame ending, as on a TikTok whose last seconds are filmed
        // upright: one frame of five does not keep the bands.
        let full = frame(0, 719, 0, 1279);
        let mostly = [LETTERBOX, LETTERBOX, full, LETTERBOX, LETTERBOX];
        assert_eq!(
            decide_crop(720, 1280, &mostly).crop(),
            VideoCrop::new(3_406, 0, 3_437, 0)
        );
        // Two of five do: the letterbox is not 80 % of the video.
        let half = [LETTERBOX, full, LETTERBOX, full, LETTERBOX];
        assert_eq!(decide_crop(720, 1280, &half), CropVerdict::Uncropped);
        // With four frames or fewer, every frame counts.
        let few = [LETTERBOX, full, LETTERBOX, LETTERBOX];
        assert_eq!(decide_crop(720, 1280, &few), CropVerdict::Uncropped);
    }

    #[test]
    fn a_dark_side_of_a_scene_is_not_a_border() {
        let dark_left = frame(120, 719, 0, 1279);
        assert_eq!(
            decide_crop(720, 1280, &[dark_left, dark_left]),
            CropVerdict::Uncropped
        );
    }

    #[test]
    fn a_thin_band_or_a_tiny_picture_is_left_alone() {
        // 15 rows of 1280 is 1.17 %: noise.
        let thin = frame(0, 719, 15, 1264);
        assert_eq!(
            decide_crop(720, 1280, &[thin, thin]),
            CropVerdict::Uncropped
        );
        // Exactly 1.5 % (12 rows of 800) is hidden.
        let edge = frame(0, 719, 12, 787);
        assert_eq!(
            decide_crop(720, 800, &[edge, edge]).crop(),
            VideoCrop::new(MIN_BORDER, 0, MIN_BORDER, 0)
        );
        // Exactly 15 % of the height left (4250 rows of 10000 each side) is
        // still a picture.
        let narrow = frame(0, 719, 4_250, 5_749);
        assert_eq!(
            decide_crop(720, 10_000, &[narrow, narrow]).crop(),
            VideoCrop::new(4_250, 0, 4_250, 0)
        );
        // A bright spot in the middle of a black video is not a letterbox.
        let spot = frame(330, 389, 600, 679);
        assert_eq!(
            decide_crop(720, 1280, &[spot, spot]),
            CropVerdict::Uncropped
        );
    }

    #[test]
    fn a_box_outside_the_frame_does_not_count() {
        let wider = frame(0, 1919, 436, 839);
        assert_eq!(
            decide_crop(720, 1280, &[wider, wider]),
            CropVerdict::Undecided
        );
        // One column past the last one is already outside.
        let one_past = frame(0, 720, 436, 839);
        assert_eq!(
            decide_crop(720, 1280, &[one_past, one_past]),
            CropVerdict::Undecided
        );
    }

    #[test]
    fn a_pillarbox_hides_its_side_bands() {
        // A vertical video inside a landscape frame: picture in columns 656 to 1263.
        let pillar = frame(656, 1263, 0, 1079);
        assert_eq!(
            decide_crop(1920, 1080, &[pillar, pillar]).crop(),
            VideoCrop::new(0, 3_416, 0, 3_416)
        );
    }

    #[test]
    fn a_whole_log_gives_its_verdict() {
        let mut log = String::from(
            "Output #0, null, to 'pipe:':\n  Stream #0:0: Video: wrapped_avframe, yuv420p, 720x1280\n",
        );
        for _ in 0..3 {
            log.push_str(
                "[Parsed_cropdetect_0 @ 0x1] x1:0 x2:719 y1:436 y2:839 w:720 h:404 x:0 y:436 \
                 pts:1 t:0.1 crop=720:404:0:436\n",
            );
        }
        assert_eq!(
            verdict_from_log(&log).crop(),
            VideoCrop::new(3_406, 0, 3_437, 0)
        );
        // Without the frame size, nothing is known.
        let headless = log.lines().skip(2).collect::<Vec<_>>().join("\n");
        assert_eq!(verdict_from_log(&headless), CropVerdict::Undecided);
    }

    /// A cropdetect line of the letterbox at `time` seconds.
    fn letterbox_line(time: f64) -> String {
        format!(
            "[Parsed_cropdetect_0 @ 0x1] x1:0 x2:719 y1:436 y2:839 w:720 h:404 x:0 y:436 \
             pts:1 t:{time:.6} crop=720:404:0:436\n"
        )
    }

    const OUTPUT_HEAD: &str =
        "Output #0, null, to 'pipe:':\n  Stream #0:0: Video: wrapped_avframe, yuv420p, 720x1280\n";

    #[test]
    fn reads_the_time_of_a_cropdetect_line() {
        let line = "[Parsed_cropdetect_0 @ 0x55d1c0] x1:0 x2:719 y1:436 y2:839 w:720 h:404 \
                    x:0 y:436 pts:3003 t:0.033367 limit:0.094100 crop=720:404:0:436";
        assert_eq!(parse_frame_time(line), Some(0.033_367));
        assert_eq!(parse_frame_time("x1:0 pts:-1 t:-1.000000"), Some(-1.0));
        // `pts:` is not a time, and a time must be a number.
        assert_eq!(parse_frame_time("x1:0 pts:3003 crop=720:404:0:436"), None);
        assert_eq!(parse_frame_time("x1:0 t:soon"), None);
    }

    /// The reading keeps the frames of its first seconds, counted from its
    /// first frame, and ends at the first frame past them.
    #[test]
    fn a_growing_window_ends_at_its_seconds_after_the_first_frame() {
        let mut window = GrowingWindow::default();
        assert!(!window.is_past(&letterbox_line(0.5)));
        assert!(!window.is_past(&letterbox_line(3.466_667)));
        assert!(window.is_past(&letterbox_line(3.5)));

        let mut window = GrowingWindow::default();
        assert!(!window.is_past(&letterbox_line(0.0)));
        assert!(!window.is_past(&letterbox_line(2.966_667)));
        assert!(window.is_past(&letterbox_line(GROWING_SECONDS)));
        // Another line, even with a late time, is not a frame.
        assert!(!window.is_past(OUTPUT_HEAD));
        assert!(!window.is_past("[out#0/null @ 0x1] t:9.000000\n"));
    }

    /// Since ffmpeg 7, the thread reading the input waits for more of an
    /// input still open, so ffmpeg itself does not exit before the end of
    /// the download: the reading ends at its last second all the same.
    #[tokio::test]
    async fn a_growing_reading_ends_after_its_seconds_on_an_input_still_open() {
        use tokio::io::AsyncWriteExt;
        let (mut stderr, log) = tokio::io::duplex(1 << 20);
        let mut written = String::from(OUTPUT_HEAD);
        for frame in 0..=95 {
            written.push_str(&letterbox_line(f64::from(frame) / 30.0));
        }
        stderr.write_all(written.as_bytes()).await.unwrap();

        let read = tokio::time::timeout(Duration::from_secs(5), read_growing_log(log))
            .await
            .expect("the reading waited for the end of the log");
        let frames: Vec<&str> = read
            .lines()
            .filter(|line| line.contains("cropdetect"))
            .collect();
        assert_eq!(frames.len(), 90, "{read}");
        assert!(frames[89].contains("t:2.966667"), "{}", frames[89]);
        assert_eq!(
            verdict_from_log(&read).crop(),
            VideoCrop::new(3_406, 0, 3_437, 0)
        );
        drop(stderr);
    }

    /// A source shorter than the window is read to the end of its log.
    #[tokio::test]
    async fn a_growing_reading_of_a_short_source_keeps_its_whole_log() {
        let mut written = String::from(OUTPUT_HEAD);
        for frame in 0..45 {
            written.push_str(&letterbox_line(f64::from(frame) / 30.0));
        }
        written.push_str("[out#0/null @ 0x1] video:39KiB audio:0KiB\n");
        let read = read_growing_log(written.as_bytes()).await;
        assert_eq!(read, written);
    }

    #[test]
    fn the_readings_decode_only_the_video_they_need() {
        let growing = growing_args();
        let window = |args: &[String], pair: [&str; 2]| {
            args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1])
        };
        assert!(window(&growing, ["-i", "pipe:0"]));
        // The reading ends on the Rust side (see `GrowingWindow`): ffmpeg's own
        // `-t` would never end it on an input still open.
        assert!(!growing.iter().any(|arg| arg == "-t"), "{growing:?}");
        assert!(window(&growing, ["-vf", CROPDETECT_FILTER]));
        let file = file_args(Path::new("/media/clip.mp4"));
        // Only keyframes, asked before the input.
        let skip = file.iter().position(|arg| arg == "-skip_frame").unwrap();
        let input = file.iter().position(|arg| arg == "-i").unwrap();
        assert!(skip < input && file[skip + 1] == "nokey");
        assert!(window(&file, ["-i", "/media/clip.mp4"]));
        assert!(window(&file, ["-frames:v", FILE_MAX_FRAMES]));
        assert!(window(&file, ["-map", "0:V:0"]));
    }
}
