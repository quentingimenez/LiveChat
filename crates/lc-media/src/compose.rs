//! Multi-clip montage rendered with ffmpeg: a video track and an audio track
//! whose clips point at stored media.
//!
//! A [`ComposeRecipe`] only describes the montage: source index, track, start
//! on the timeline and the kept range inside the source. [`ComposeRecipe::plan`]
//! validates it against the probed sources and returns a [`ComposePlan`], the
//! only input of the pure graph builder [`build_filter_graph`].
//!
//! ## Picture
//!
//! The canvas is a black `color` source lasting the whole montage; every clip of
//! the video track is trimmed, rescaled to fit the canvas, letterboxed and
//! overlaid at its timeline position. The plan refuses overlapping clips on one
//! track, so a clip never hides another one by accident.
//!
//! ## Sound
//!
//! Every audible clip (video or audio track) is trimmed, sped up with `atempo`,
//! gained, delayed to its timeline position and mixed with `amix`; the mix is
//! then padded to the exact montage length. A montage with no audible clip is
//! rendered without an audio stream, like a video edit without sound.
//!
//! Speed is applied to both picture (`setpts`) and sound (`atempo`), so a clip
//! keeps its synchronization.

use std::path::{Path, PathBuf};

use lc_domain::MediaKind;
use serde::{Deserialize, Serialize};

use crate::config::{MediaConfig, VideoEncoder};
use crate::edit::EditRecipe;
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::process;
use crate::transcode::{has_nvenc, resolve_video_encoder, AUDIO_BITRATE};

/// Most clips accepted in one montage.
pub const MAX_CLIPS: usize = 50;
/// Most layers accepted inside one track family (V1…V8, A1…A8).
pub const MAX_LAYERS: u32 = 8;
/// Shortest clip accepted, in source seconds.
pub const MIN_CLIP_SEC: f64 = 0.05;
/// Shortest montage accepted, in output seconds.
pub const MIN_PROJECT_SEC: f64 = 0.05;
/// Longest montage accepted, in output seconds.
pub const MAX_PROJECT_SEC: f64 = 3600.0;
/// Smallest canvas side, in pixels.
pub const MIN_CANVAS_SIDE: u32 = 16;
/// Largest canvas side, in pixels.
pub const MAX_CANVAS_SIDE: u32 = 3840;
/// Slowest accepted clip speed.
pub const MIN_SPEED: f64 = 0.25;
/// Fastest accepted clip speed.
pub const MAX_SPEED: f64 = 4.0;
/// Largest accepted linear gain of a clip.
pub const MAX_VOLUME: f64 = 3.0;
/// A range may end this many seconds after the known duration (the stored
/// duration is rounded up to a second); it is clamped to the duration.
const DURATION_TOLERANCE_SEC: f64 = 0.5;
/// Frame rate of the rendered montage.
const FPS: u32 = 30;
/// Sample rate of the mixed sound.
const SAMPLE_RATE: u32 = 48_000;
/// Two clips closer than this are considered adjacent, not overlapping.
const OVERLAP_EPSILON_SEC: f64 = 1e-3;

/// Track a montage clip belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ComposeTrack {
    /// Picture track; the clip may also carry its own sound.
    #[default]
    Video,
    /// Sound-only track, mixed under the video track.
    Audio,
}

/// One clip of a montage, as sent by the board.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ComposeClip {
    /// Index of the source in [`ComposeRecipe`]'s source list.
    pub source: usize,
    /// Track the clip is placed on.
    pub track: ComposeTrack,
    /// Layer inside the track family: 0 is the bottom picture (V1), or the
    /// first sound lane (A1). Upper video layers are drawn over lower ones.
    pub layer: u32,
    /// Hides the clip's picture without silencing its sound.
    pub hidden: bool,
    /// Position of the clip on the timeline, in output seconds.
    pub start_sec: f64,
    /// First kept second inside the source.
    pub in_sec: f64,
    /// End of the kept range inside the source (exclusive).
    pub out_sec: f64,
    /// Playback speed of the clip.
    pub speed: f64,
    /// Linear gain applied to the clip's sound.
    pub volume: f64,
    /// Silences the clip without removing it.
    pub muted: bool,
    /// Edit recipe applied to the source before the montage, when present.
    ///
    /// The caller renders the edited file first, then points the clip at it:
    /// `in_sec` and `out_sec` (source seconds) are projected through the
    /// edit's kept ranges, `volume` becomes neutral since the edit applied its
    /// own, and `speed` stays as sent because the rendered file is already real
    /// time (see `project_clip_onto_render` in [`crate::edit`]).
    #[serde(default)]
    pub edit: Option<EditRecipe>,
}

impl Default for ComposeClip {
    fn default() -> Self {
        Self {
            source: 0,
            track: ComposeTrack::Video,
            layer: 0,
            hidden: false,
            start_sec: 0.0,
            in_sec: 0.0,
            out_sec: 0.0,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            edit: None,
        }
    }
}

/// A montage project: its clips. The canvas is derived from the sources when
/// the recipe is planned.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ComposeRecipe {
    /// Clips of both tracks.
    pub clips: Vec<ComposeClip>,
}

/// A stored media used by a montage. Built by the caller after probing the
/// file: the plan validates the clips against these real facts.
#[derive(Debug, Clone)]
pub struct ComposeSource {
    /// Path of the normalized file.
    pub path: PathBuf,
    /// Kind of the media.
    pub kind: MediaKind,
    /// Real duration of the file, in seconds.
    pub duration_sec: f64,
    /// Coded width, when known.
    pub width: Option<u32>,
    /// Coded height, when known.
    pub height: Option<u32>,
    /// `true` when the file has an audio stream.
    pub has_audio: bool,
}

/// A clip validated against its source and placed on the timeline.
#[derive(Debug, Clone)]
pub struct ComposePlanClip {
    /// Index of the clip in the plan (also its ffmpeg input index).
    pub input: usize,
    /// Index of the source in [`ComposeSource`] list.
    pub source: usize,
    /// Track the clip belongs to.
    pub track: ComposeTrack,
    /// Layer inside the track family (V1 = 0, V2 = 1, …).
    pub layer: u32,
    /// Position on the timeline, in output seconds.
    pub start_sec: f64,
    /// First kept second inside the source.
    pub in_sec: f64,
    /// End of the kept range inside the source.
    pub out_sec: f64,
    /// Playback speed.
    pub speed: f64,
    /// Linear gain of the clip's sound.
    pub volume: f64,
    /// `true` when the clip is placed on the video track.
    pub contributes_video: bool,
    /// `true` when the clip adds sound to the mix.
    pub contributes_audio: bool,
}

impl ComposePlanClip {
    /// End of the clip on the timeline, in output seconds.
    pub fn end_sec(&self) -> f64 {
        self.start_sec + (self.out_sec - self.in_sec) / self.speed
    }
}

/// A validated montage, ready for [`build_filter_graph`].
#[derive(Debug, Clone)]
pub struct ComposePlan {
    /// Kind of the rendered file (`Video` or `Audio`).
    pub output: MediaKind,
    /// Width of the rendered canvas, in pixels (even).
    pub width: u32,
    /// Height of the rendered canvas, in pixels (even).
    pub height: u32,
    /// Exact duration of the montage, in output seconds.
    pub duration_sec: f64,
    /// Clips, in the order of their ffmpeg inputs.
    pub clips: Vec<ComposePlanClip>,
    /// `true` when the montage has a picture.
    pub has_video: bool,
    /// `true` when at least one clip is audible.
    pub has_audio: bool,
}

impl ComposePlan {
    /// Kind of the output file.
    pub fn output_kind(&self) -> MediaKind {
        self.output
    }

    /// Extension of the output file.
    pub fn output_extension(&self) -> &'static str {
        match self.output {
            MediaKind::Audio => "mp3",
            _ => "mp4",
        }
    }

    /// MIME type of the output file.
    pub fn output_mime(&self) -> &'static str {
        match self.output {
            MediaKind::Audio => "audio/mpeg",
            _ => "video/mp4",
        }
    }
}

impl ComposeRecipe {
    /// Validates the recipe against the probed sources.
    ///
    /// The canvas is the probed size of the first visible clip of the video
    /// track (smallest `start_sec`, then lowest `layer`, then lowest index), or
    /// 1280x720 when there is none or its size is unknown. It is then clamped to
    /// `max_height` (the configured maximum height of a stored video), keeping
    /// its aspect ratio. The error is the message shown to the user in the
    /// `400 invalid_payload` response.
    pub fn plan(&self, sources: &[ComposeSource], max_height: u32) -> Result<ComposePlan, String> {
        if sources.is_empty() {
            return Err("Aucun média source pour le montage.".to_owned());
        }
        if self.clips.is_empty() {
            return Err("Le montage ne contient aucun clip.".to_owned());
        }
        if self.clips.len() > MAX_CLIPS {
            return Err(format!(
                "Un montage ne peut pas contenir plus de {MAX_CLIPS} clips."
            ));
        }

        let (reference_width, reference_height) = reference_canvas(&self.clips, sources);
        let (width, height) = canvas_size(reference_width, reference_height, max_height);
        let mut clips: Vec<ComposePlanClip> = Vec::with_capacity(self.clips.len());
        let mut has_video = false;

        for (input, clip) in self.clips.iter().enumerate() {
            let source = sources
                .get(clip.source)
                .ok_or_else(|| "Un clip référence une source qui n’existe pas.".to_owned())?;
            if !clip.start_sec.is_finite()
                || !clip.in_sec.is_finite()
                || !clip.out_sec.is_finite()
                || !clip.speed.is_finite()
                || !clip.volume.is_finite()
            {
                return Err("Les valeurs d’un clip sont invalides.".to_owned());
            }
            if clip.start_sec < 0.0 {
                return Err("Un clip ne peut pas commencer avant zéro.".to_owned());
            }
            if clip.layer >= MAX_LAYERS {
                return Err(format!(
                    "Une piste ne peut pas avoir plus de {MAX_LAYERS} calques."
                ));
            }
            if clip.in_sec < 0.0 {
                return Err("Le début d’un clip ne peut pas être négatif.".to_owned());
            }
            if !(MIN_SPEED..=MAX_SPEED).contains(&clip.speed) {
                return Err(format!(
                    "La vitesse d’un clip doit être comprise entre {MIN_SPEED} et {MAX_SPEED}."
                ));
            }
            if !(0.0..=MAX_VOLUME).contains(&clip.volume) {
                return Err(format!(
                    "Le volume d’un clip doit être compris entre 0 et {MAX_VOLUME}."
                ));
            }
            if source.duration_sec <= 0.0 {
                return Err("La durée d’un média source est inconnue.".to_owned());
            }
            if clip.out_sec <= clip.in_sec {
                return Err("La fin d’un clip doit venir après son début.".to_owned());
            }
            let out_sec = clip
                .out_sec
                .min(source.duration_sec + DURATION_TOLERANCE_SEC);
            let out_sec = out_sec.min(source.duration_sec.max(clip.in_sec));
            if out_sec - clip.in_sec < MIN_CLIP_SEC {
                return Err(format!(
                    "Un clip doit durer au moins {MIN_CLIP_SEC} seconde dans sa source."
                ));
            }

            let contributes_video = match clip.track {
                ComposeTrack::Video => {
                    if source.kind != MediaKind::Video {
                        return Err(
                            "La piste vidéo n’accepte que des vidéos (une image ou un audio n’a pas de flux vidéo)."
                                .to_owned(),
                        );
                    }
                    if source.width.is_none() || source.height.is_none() {
                        return Err("Ce média n’a pas de flux vidéo.".to_owned());
                    }
                    !clip.hidden
                }
                ComposeTrack::Audio => {
                    if source.kind == MediaKind::Video && !source.has_audio {
                        return Err(
                            "Ce média n’a pas de son : il ne peut pas être posé sur la piste audio."
                                .to_owned(),
                        );
                    }
                    if source.kind != MediaKind::Video && source.kind != MediaKind::Audio {
                        return Err(
                            "La piste audio n’accepte que des vidéos avec son ou des audios."
                                .to_owned(),
                        );
                    }
                    false
                }
            };
            let contributes_audio = source.has_audio && !clip.muted && clip.volume > f64::EPSILON;
            let planned = ComposePlanClip {
                input,
                source: clip.source,
                track: clip.track,
                layer: clip.layer,
                start_sec: clip.start_sec,
                in_sec: clip.in_sec,
                out_sec,
                speed: clip.speed,
                volume: clip.volume,
                contributes_video,
                contributes_audio,
            };
            if planned.end_sec() > MAX_PROJECT_SEC {
                return Err(format!(
                    "Un montage ne peut pas dépasser {MAX_PROJECT_SEC} secondes."
                ));
            }
            has_video |= contributes_video;
            clips.push(planned);
        }

        // One lane holds at most one clip at a given instant. Different layers
        // of the same track may overlap: V2 is drawn over V1, and audio layers
        // are mixed together.
        for track in [ComposeTrack::Video, ComposeTrack::Audio] {
            for layer in 0..MAX_LAYERS {
                let mut ranges: Vec<(f64, f64)> = clips
                    .iter()
                    .filter(|clip| clip.track == track && clip.layer == layer)
                    .map(|clip| (clip.start_sec, clip.end_sec()))
                    .collect();
                ranges.sort_by(|left, right| left.0.total_cmp(&right.0));
                for pair in ranges.windows(2) {
                    if pair[1].0 < pair[0].1 - OVERLAP_EPSILON_SEC {
                        return Err(
                            "Deux clips se chevauchent sur la même piste : ils doivent être décalés ou raccourcis."
                                .to_owned(),
                        );
                    }
                }
            }
        }

        let duration_sec = clips
            .iter()
            .map(ComposePlanClip::end_sec)
            .fold(0.0_f64, f64::max);
        if duration_sec < MIN_PROJECT_SEC {
            return Err("Le montage est vide.".to_owned());
        }
        let has_audio = clips.iter().any(|clip| clip.contributes_audio);
        Ok(ComposePlan {
            output: if has_video {
                MediaKind::Video
            } else {
                MediaKind::Audio
            },
            width,
            height,
            duration_sec,
            clips,
            has_video,
            has_audio,
        })
    }
}

/// Canvas requested by the montage before it is clamped: the probed size of its
/// first visible clip of the video track (smallest start, then lowest layer,
/// then lowest index), or 1280x720 when there is none or its size is unknown.
fn reference_canvas(clips: &[ComposeClip], sources: &[ComposeSource]) -> (u32, u32) {
    const DEFAULT: (u32, u32) = (1280, 720);
    clips
        .iter()
        .enumerate()
        .filter(|(_, clip)| clip.track == ComposeTrack::Video && !clip.hidden)
        .min_by(|(left_index, left), (right_index, right)| {
            left.start_sec
                .total_cmp(&right.start_sec)
                .then_with(|| left.layer.cmp(&right.layer))
                .then_with(|| left_index.cmp(right_index))
        })
        .and_then(|(_, clip)| sources.get(clip.source))
        .and_then(|source| source.width.zip(source.height))
        .unwrap_or(DEFAULT)
}

/// Even canvas size fitting `max_height`, keeping the requested aspect ratio.
fn canvas_size(width: u32, height: u32, max_height: u32) -> (u32, u32) {
    let mut width = width.clamp(MIN_CANVAS_SIDE, MAX_CANVAS_SIDE);
    let mut height = height.clamp(MIN_CANVAS_SIDE, MAX_CANVAS_SIDE);
    let max_height = max_height.max(MIN_CANVAS_SIDE);
    if height > max_height {
        let ratio = f64::from(max_height) / f64::from(height);
        width = (f64::from(width) * ratio)
            .round()
            .max(f64::from(MIN_CANVAS_SIDE)) as u32;
        height = max_height;
    }
    (even(width), even(height))
}

/// Rounds down to the nearest even value, at least [`MIN_CANVAS_SIDE`].
fn even(value: u32) -> u32 {
    (value & !1).max(MIN_CANVAS_SIDE)
}

/// The `-filter_complex` graph of a montage. Its outputs are `[v]` when the
/// plan has a picture and `[a]` when it has sound.
pub fn build_filter_graph(plan: &ComposePlan) -> String {
    let mut graph: Vec<String> = Vec::new();
    let duration = num(plan.duration_sec);
    let mut video_base: Option<String> = None;
    let mut audio_inputs: Vec<String> = Vec::new();

    if plan.has_video {
        graph.push(format!(
            "color=c=black:s={}x{}:r={FPS}:d={duration}[bg]",
            plan.width, plan.height
        ));
        video_base = Some("bg".to_owned());
    }

    let mut video_clips: Vec<&ComposePlanClip> = plan
        .clips
        .iter()
        .filter(|clip| clip.contributes_video)
        .collect();
    // Lower layers first: each overlay is painted over the previous picture, so
    // V2 covers V1 at the same instant.
    video_clips.sort_by_key(|clip| (clip.layer, clip.input));

    for clip in video_clips {
        let input = clip.input;
        let filters = [
            format!("trim=duration={}", num(clip.out_sec - clip.in_sec)),
            format!(
                "setpts=(PTS-STARTPTS)/{}+{}/TB",
                num(clip.speed),
                num(clip.start_sec)
            ),
            format!(
                "scale={}:{}:force_original_aspect_ratio=decrease:force_divisible_by=2",
                plan.width, plan.height
            ),
            "setsar=1".to_owned(),
            format!("fps={FPS}"),
            "format=yuv420p".to_owned(),
        ];
        // One statement per clip input, in pipeline order.
        graph.push(format!("[{input}:v:0]{}[vc{input}]", filters.join(",")));
        let base = video_base.take().unwrap_or_else(|| "bg".to_owned());
        graph.push(format!(
            "[{base}][vc{input}]overlay=x=(W-w)/2:y=(H-h)/2:eof_action=pass:enable='between(t,{},{})'[vo{input}]",
            num(clip.start_sec),
            num(clip.end_sec())
        ));
        video_base = Some(format!("vo{input}"));
    }

    for clip in &plan.clips {
        if !clip.contributes_audio {
            continue;
        }
        let input = clip.input;
        let mut filters = vec![
            format!("atrim=duration={}", num(clip.out_sec - clip.in_sec)),
            "asetpts=PTS-STARTPTS".to_owned(),
        ];
        for factor in atempo_factors(clip.speed) {
            filters.push(format!("atempo={}", num(factor)));
        }
        filters.push(format!("volume={}", num(clip.volume)));
        filters.push(format!(
            "aformat=sample_rates={SAMPLE_RATE}:channel_layouts=stereo"
        ));
        filters.push(format!(
            "adelay={}:all=1",
            (clip.start_sec * 1000.0).round() as u64
        ));
        graph.push(format!("[{input}:a:0]{}[ac{input}]", filters.join(",")));
        audio_inputs.push(format!("ac{input}"));
    }

    if let Some(video) = video_base {
        graph.push(format!("[{video}]format=yuv420p[v]"));
    }
    if !audio_inputs.is_empty() {
        let (head, separator) = if audio_inputs.len() == 1 {
            (format!("[{}]", audio_inputs[0]), "")
        } else {
            let inputs: String = audio_inputs
                .iter()
                .map(|name| format!("[{name}]"))
                .collect();
            (
                format!(
                    "{inputs}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0",
                    audio_inputs.len()
                ),
                ",",
            )
        };
        graph.push(format!(
            "{head}{separator}apad=whole_dur={duration},atrim=0:{duration},aformat=sample_rates={SAMPLE_RATE}:channel_layouts=stereo[a]"
        ));
    }
    graph.join(";")
}

/// `atempo` factors multiplying to `speed` (each one in ffmpeg's usual range).
fn atempo_factors(speed: f64) -> Vec<f64> {
    let mut factors = Vec::new();
    let mut remaining = speed;
    while remaining > 2.0 + 1e-9 {
        factors.push(2.0);
        remaining /= 2.0;
    }
    while remaining < 0.5 - 1e-9 {
        factors.push(0.5);
        remaining /= 0.5;
    }
    factors.push(remaining);
    factors
}

/// ffmpeg arguments rendering `plan` from `sources` into `output`.
///
/// Every clip input is seeked to its own range (`-ss <in> -t <out - in>` before
/// `-i`), so ffmpeg jumps to the clip instead of decoding the source from its
/// start. The graph then trims that already-seeked input from zero.
///
/// `encoder` and `preset` are only used by a video montage (see
/// [`resolve_video_encoder`]).
pub fn build_compose_args(
    sources: &[ComposeSource],
    output: &Path,
    plan: &ComposePlan,
    encoder: &str,
    preset: &str,
) -> Vec<String> {
    let mut args: Vec<String> = ["-y", "-hide_banner", "-v", "error"]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
    for clip in &plan.clips {
        let source = &sources[clip.source];
        args.extend([
            "-ss".to_string(),
            num(clip.in_sec),
            "-t".to_string(),
            num(clip.out_sec - clip.in_sec),
            "-i".to_string(),
            source.path.display().to_string(),
        ]);
    }
    args.extend([
        "-filter_complex".to_string(),
        build_filter_graph(plan),
        "-t".to_string(),
        num(plan.duration_sec),
    ]);
    if plan.has_video {
        args.extend(["-map", "[v]"].map(str::to_string));
    }
    if plan.has_audio {
        args.extend(["-map", "[a]"].map(str::to_string));
    } else {
        args.push("-an".to_string());
    }
    match plan.output_kind() {
        MediaKind::Video => {
            args.extend(["-c:v", encoder, "-preset", preset].map(str::to_string));
            if encoder == crate::transcode::NVENC_ENCODER {
                args.extend(crate::transcode::nvenc_quality_args());
            }
            args.extend(["-pix_fmt", "yuv420p"].map(str::to_string));
            if plan.has_audio {
                args.extend(["-c:a", "aac", "-b:a", AUDIO_BITRATE].map(str::to_string));
            }
            args.extend(["-movflags", "+faststart"].map(str::to_string));
        }
        MediaKind::Audio => {
            args.extend(["-vn", "-c:a", "libmp3lame", "-b:a", AUDIO_BITRATE].map(str::to_string));
        }
        MediaKind::Image | MediaKind::Live => {}
    }
    args.push(output.display().to_string());
    args
}

/// Renders the montage into `output`, retrying a failed NVENC encode with
/// libx264 like the normalizer and the editor.
pub async fn apply_compose(
    sources: &[ComposeSource],
    output: &Path,
    plan: &ComposePlan,
    config: &MediaConfig,
) -> MediaResult<()> {
    let timeout = config.download.timeout;
    let nvenc_available = plan.output_kind() == MediaKind::Video
        && match config.video.encoder {
            VideoEncoder::LibX264 => false,
            VideoEncoder::H264Nvenc | VideoEncoder::Auto => {
                has_nvenc(&config.tools.ffmpeg, timeout).await
            }
        };
    let (encoder, preset) = resolve_video_encoder(&config.video, nvenc_available);
    let args = build_compose_args(sources, output, plan, &encoder, &preset);
    let first = process::run_command(
        &config.tools.ffmpeg,
        &args,
        timeout,
        MediaErrorCode::TranscodeFailed,
    )
    .await;
    let Err(error) = first else {
        return Ok(());
    };
    if encoder != crate::transcode::NVENC_ENCODER {
        return Err(error);
    }
    tracing::warn!(%error, "échec NVENC pendant un montage, nouvelle tentative en libx264");
    let (encoder, preset) = resolve_video_encoder(&config.video, false);
    let args = build_compose_args(sources, output, plan, &encoder, &preset);
    process::run_command(
        &config.tools.ffmpeg,
        &args,
        timeout,
        MediaErrorCode::TranscodeFailed,
    )
    .await
    .map(|_| ())
}

/// Media error for a montage refused once the sources have been probed.
pub fn recipe_error(message: impl Into<String>) -> MediaError {
    MediaError::new(MediaErrorCode::InvalidMedia, message.into())
}

/// Formats a number for an ffmpeg argument: three decimals, no trailing zeros.
fn num(value: f64) -> String {
    let text = format!("{value:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-0" {
        "0".to_owned()
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn source(kind: MediaKind, duration: f64, has_audio: bool) -> ComposeSource {
        ComposeSource {
            path: PathBuf::from(format!("source-{duration}.mp4")),
            kind,
            duration_sec: duration,
            width: Some(1920),
            height: Some(1080),
            has_audio,
        }
    }

    fn clip(
        source: usize,
        track: ComposeTrack,
        start: f64,
        in_sec: f64,
        out_sec: f64,
    ) -> ComposeClip {
        ComposeClip {
            source,
            track,
            start_sec: start,
            in_sec,
            out_sec,
            ..ComposeClip::default()
        }
    }

    fn plan(clips: Vec<ComposeClip>, sources: &[ComposeSource]) -> Result<ComposePlan, String> {
        ComposeRecipe { clips }.plan(sources, 1080)
    }

    fn source_sized(width: u32, height: u32) -> ComposeSource {
        ComposeSource {
            path: PathBuf::from(format!("source-{width}x{height}.mp4")),
            kind: MediaKind::Video,
            duration_sec: 10.0,
            width: Some(width),
            height: Some(height),
            has_audio: true,
        }
    }

    #[test]
    fn a_two_clip_montage_is_planned_in_order() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let planned = plan(
            vec![
                clip(0, ComposeTrack::Video, 0.0, 0.0, 4.0),
                clip(0, ComposeTrack::Video, 4.0, 6.0, 9.0),
            ],
            &sources,
        )
        .expect("plan");
        assert!(planned.has_video);
        assert!(planned.has_audio);
        assert_eq!(planned.duration_sec, 7.0);
        assert_eq!(planned.output_kind(), MediaKind::Video);
        assert_eq!(planned.width % 2, 0);
        assert_eq!(planned.height % 2, 0);
    }

    #[test]
    fn the_clip_count_is_capped_at_the_maximum() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let clips = |count: usize| {
            (0..count)
                .map(|index| clip(0, ComposeTrack::Video, index as f64, 0.0, 1.0))
                .collect::<Vec<_>>()
        };
        assert!(plan(clips(MAX_CLIPS), &sources).is_ok());
        let error = plan(clips(MAX_CLIPS + 1), &sources).expect_err("too many clips");
        assert!(error.contains("plus de 50 clips"), "{error}");
    }

    #[test]
    fn each_non_finite_clip_value_is_refused_on_its_own() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        type SetField = fn(&mut ComposeClip, f64);
        let fields: [(&str, SetField); 5] = [
            ("start", |clip, value| clip.start_sec = value),
            ("in", |clip, value| clip.in_sec = value),
            ("out", |clip, value| clip.out_sec = value),
            ("speed", |clip, value| clip.speed = value),
            ("volume", |clip, value| clip.volume = value),
        ];
        for (name, set) in fields {
            for value in [f64::NAN, f64::INFINITY] {
                let mut bad = clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0);
                set(&mut bad, value);
                let error = plan(vec![bad], &sources).expect_err(name);
                assert!(error.contains("invalides"), "{name}={value}: {error}");
            }
        }
    }

    #[test]
    fn only_nvenc_receives_the_nvenc_quality_options() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let planned =
            plan(vec![clip(0, ComposeTrack::Video, 0.0, 0.0, 3.0)], &sources).expect("plan");
        let quality = crate::transcode::nvenc_quality_args();
        let args_for = |encoder: &str| {
            build_compose_args(&sources, Path::new("sortie.mp4"), &planned, encoder, "p4")
        };
        let has_quality =
            |args: &[String]| args.windows(quality.len()).any(|window| window == quality);
        assert!(has_quality(&args_for(crate::transcode::NVENC_ENCODER)));
        assert!(!has_quality(&args_for("libx264")));
    }

    #[test]
    fn a_clip_of_exactly_the_minimum_length_is_kept() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let planned = plan(
            vec![clip(0, ComposeTrack::Video, 0.0, 0.0, MIN_CLIP_SEC)],
            &sources,
        )
        .expect("minimum length");
        assert_eq!(planned.duration_sec, MIN_CLIP_SEC);
    }

    #[test]
    fn a_montage_may_end_exactly_at_the_project_limit_but_not_after() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let at_limit = clip(0, ComposeTrack::Video, MAX_PROJECT_SEC - 2.0, 0.0, 2.0);
        let planned = plan(vec![at_limit.clone()], &sources).expect("ends at the limit");
        assert_eq!(planned.duration_sec, MAX_PROJECT_SEC);

        let mut past = at_limit;
        past.start_sec += 1.0;
        let error = plan(vec![past], &sources).expect_err("past the limit");
        assert!(error.contains("dépasser"), "{error}");
    }

    #[test]
    fn a_montage_shorter_than_the_minimum_is_empty_even_at_full_speed() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        // 0.1 s of source at 4× lasts 0.025 s on the timeline.
        let mut short = clip(0, ComposeTrack::Video, 0.0, 0.0, 0.1);
        short.speed = MAX_SPEED;
        let error = plan(vec![short.clone()], &sources).expect_err("too short");
        assert!(error.contains("vide"), "{error}");

        // 0.2 s at 4× lasts exactly the minimum.
        short.out_sec = 0.2;
        let planned = plan(vec![short], &sources).expect("exactly the minimum");
        assert_eq!(planned.duration_sec, MIN_PROJECT_SEC);
    }

    #[test]
    fn a_clip_overlapping_by_exactly_the_tolerance_is_accepted() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let first = clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0);
        let second = clip(0, ComposeTrack::Video, 2.0 - OVERLAP_EPSILON_SEC, 0.0, 2.0);
        assert!(plan(vec![first, second], &sources).is_ok());
    }

    #[test]
    fn a_volume_of_epsilon_adds_no_sound() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let mut quiet = clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0);
        quiet.volume = f64::EPSILON;
        let planned = plan(vec![quiet], &sources).expect("plan");
        assert!(!planned.clips[0].contributes_audio);
        assert!(!planned.has_audio);
    }

    #[test]
    fn overlapping_clips_on_one_track_are_refused() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let error = plan(
            vec![
                clip(0, ComposeTrack::Video, 0.0, 0.0, 5.0),
                clip(0, ComposeTrack::Video, 3.0, 0.0, 2.0),
            ],
            &sources,
        )
        .expect_err("overlap");
        assert!(error.contains("chevauchent"));
    }

    #[test]
    fn a_gap_between_clips_is_allowed() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let planned = plan(
            vec![
                clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0),
                clip(0, ComposeTrack::Video, 5.0, 0.0, 2.0),
            ],
            &sources,
        )
        .expect("plan");
        assert_eq!(planned.duration_sec, 7.0);
    }

    #[test]
    fn audio_track_requires_a_sound_source() {
        let sources = [source(MediaKind::Video, 10.0, false)];
        let error = plan(vec![clip(0, ComposeTrack::Audio, 0.0, 0.0, 2.0)], &sources)
            .expect_err("no sound");
        assert!(error.contains("pas de son"));
    }

    #[test]
    fn an_audio_only_montage_outputs_mp3() {
        let sources = [source(MediaKind::Audio, 20.0, true)];
        let planned =
            plan(vec![clip(0, ComposeTrack::Audio, 0.0, 0.0, 5.0)], &sources).expect("plan");
        assert!(!planned.has_video);
        assert_eq!(planned.output_kind(), MediaKind::Audio);
        assert_eq!(planned.output_extension(), "mp3");
        assert_eq!(planned.output_mime(), "audio/mpeg");
    }

    #[test]
    fn the_canvas_is_capped_to_the_configured_height() {
        let mut source = source(MediaKind::Video, 10.0, true);
        source.width = Some(3840);
        source.height = Some(2160);
        let plan = ComposeRecipe {
            clips: vec![clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0)],
        }
        .plan(&[source], 1080)
        .expect("plan");
        assert_eq!((plan.width, plan.height), (1920, 1080));
    }

    #[test]
    fn the_canvas_comes_from_the_first_visible_video_clip() {
        let sources = [source_sized(720, 1280), source_sized(1920, 1080)];
        let planned =
            plan(vec![clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0)], &sources).expect("plan");
        // 720x1280 requested, 1080 max: 720 * 1080 / 1280 = 607.5, rounded to
        // 608 by `canvas_size`, then kept even at 608.
        assert_eq!((planned.width, planned.height), (608, 1080));
    }

    #[test]
    fn the_canvas_reference_skips_hidden_clips_and_prefers_the_lower_layer() {
        let sources = [source_sized(1920, 1080), source_sized(720, 1280)];

        // A hidden clip at the start does not drive the canvas: the first
        // visible one does, even if it starts later.
        let mut hidden = clip(1, ComposeTrack::Video, 0.0, 0.0, 1.0);
        hidden.hidden = true;
        let later = clip(0, ComposeTrack::Video, 1.0, 0.0, 2.0);
        let planned = plan(vec![hidden, later], &sources).expect("plan");
        assert_eq!((planned.width, planned.height), (1920, 1080));

        // At the same start second, the lower layer is the reference, whatever
        // the order of the inputs.
        let mut upper = clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0);
        upper.layer = 1;
        let lower = clip(1, ComposeTrack::Video, 0.0, 0.0, 2.0);
        let planned = plan(vec![upper, lower], &sources).expect("plan");
        assert_eq!((planned.width, planned.height), (608, 1080));
    }

    #[test]
    fn a_montage_without_a_visible_video_clip_uses_the_default_canvas() {
        let sources = [source(MediaKind::Audio, 20.0, true)];
        let planned =
            plan(vec![clip(0, ComposeTrack::Audio, 0.0, 0.0, 2.0)], &sources).expect("plan");
        assert_eq!((planned.width, planned.height), (1280, 720));

        // The default 1280x720 is clamped by the configured maximum height.
        let recipe = ComposeRecipe {
            clips: vec![clip(0, ComposeTrack::Audio, 0.0, 0.0, 2.0)],
        };
        let clamped = recipe.plan(&sources, 480).expect("plan");
        assert_eq!((clamped.width, clamped.height), (852, 480));
    }

    #[test]
    fn a_video_clip_without_a_video_stream_is_refused() {
        // Either missing dimension is enough to refuse: the canvas and the
        // scale filter need both.
        for (width, height) in [(None, None), (None, Some(720)), (Some(1280), None)] {
            let mut audio_only = source(MediaKind::Video, 10.0, true);
            audio_only.width = width;
            audio_only.height = height;
            let error = plan(
                vec![clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0)],
                &[audio_only],
            )
            .expect_err("no video stream");
            assert_eq!(
                error, "Ce média n’a pas de flux vidéo.",
                "{width:?}×{height:?}"
            );
        }
    }

    #[test]
    fn out_of_source_range_is_clamped_then_refused_when_empty() {
        let sources = [source(MediaKind::Video, 5.0, true)];
        let planned =
            plan(vec![clip(0, ComposeTrack::Video, 0.0, 4.0, 9.0)], &sources).expect("clamped");
        assert_eq!(planned.clips[0].out_sec, 5.0);
        let error = plan(vec![clip(0, ComposeTrack::Video, 0.0, 4.98, 9.0)], &sources)
            .expect_err("too short after clamp");
        assert!(error.contains("au moins"));
    }

    #[test]
    fn speed_shortens_the_timeline_and_builds_atempo() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let mut fast = clip(0, ComposeTrack::Video, 0.0, 0.0, 4.0);
        fast.speed = 2.0;
        let planned = plan(vec![fast], &sources).expect("plan");
        assert_eq!(planned.duration_sec, 2.0);
        assert_eq!(atempo_factors(2.0), vec![2.0]);
        assert_eq!(atempo_factors(4.0), vec![2.0, 2.0]);
        assert_eq!(atempo_factors(0.25), vec![0.5, 0.5]);
    }

    #[test]
    fn the_graph_overlays_video_and_mixes_sound() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let planned = plan(
            vec![
                clip(0, ComposeTrack::Video, 0.0, 0.0, 3.0),
                clip(0, ComposeTrack::Audio, 1.0, 4.0, 6.0),
            ],
            &sources,
        )
        .expect("plan");
        let graph = build_filter_graph(&planned);
        assert!(graph.contains("color=c=black:s=1920x1080"));
        assert!(graph.contains("setpts=(PTS-STARTPTS)/1+0/TB"));
        assert!(
            graph.contains("overlay=x=(W-w)/2:y=(H-h)/2:eof_action=pass:enable='between(t,0,3)'")
        );
        assert!(!graph.contains("overlay=x=0:y=0"));
        assert!(graph.contains("amix=inputs=2"));
        // `amix` is a filter chain: `apad` must follow it after a comma.
        assert!(graph.contains("normalize=0,apad=whole_dur=3"));
        assert!(graph.contains("apad=whole_dur=3"));
        assert!(graph.contains("[a]"));
        assert!(graph.contains("[v]"));
    }

    #[test]
    fn the_graph_centres_every_video_clip() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let planned = plan(
            vec![
                clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0),
                clip(0, ComposeTrack::Video, 2.0, 0.0, 2.0),
            ],
            &sources,
        )
        .expect("plan");
        let graph = build_filter_graph(&planned);
        assert_eq!(
            graph.matches("overlay=x=(W-w)/2:y=(H-h)/2").count(),
            2,
            "{graph}"
        );
        assert!(!graph.contains("overlay=x=0:y=0"), "{graph}");
    }

    #[test]
    fn a_muted_montage_has_no_audio_output() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let mut silent = clip(0, ComposeTrack::Video, 0.0, 0.0, 3.0);
        silent.muted = true;
        let planned = plan(vec![silent], &sources).expect("plan");
        assert!(!planned.has_audio);
        let graph = build_filter_graph(&planned);
        assert!(!graph.contains("[a]"));
        assert!(!graph.contains("amix"));
    }

    #[test]
    fn args_map_the_graph_and_cap_the_duration() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let planned =
            plan(vec![clip(0, ComposeTrack::Video, 0.0, 0.0, 3.0)], &sources).expect("plan");
        let args = build_compose_args(
            &sources,
            Path::new("sortie.mp4"),
            &planned,
            "libx264",
            "ultrafast",
        );
        assert_eq!(args.iter().filter(|arg| *arg == "-i").count(), 1);
        assert!(args.windows(2).any(|pair| pair == ["-map", "[v]"]));
        assert!(args.windows(2).any(|pair| pair == ["-map", "[a]"]));
        assert!(args.windows(2).any(|pair| pair == ["-t", "3"]));
        assert_eq!(args.last().map(String::as_str), Some("sortie.mp4"));
    }

    #[test]
    fn each_clip_seeks_its_input_before_the_path() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let planned = plan(
            vec![
                clip(0, ComposeTrack::Video, 0.0, 0.0, 1.0),
                clip(0, ComposeTrack::Video, 1.0, 2.0, 5.0),
            ],
            &sources,
        )
        .expect("plan");
        let args = build_compose_args(
            &sources,
            Path::new("sortie.mp4"),
            &planned,
            "libx264",
            "ultrafast",
        );
        let path = sources[0].path.display().to_string();
        let inputs: Vec<usize> = args
            .iter()
            .enumerate()
            .filter(|(_, arg)| arg.as_str() == "-i")
            .map(|(index, _)| index)
            .collect();
        assert_eq!(inputs.len(), 2, "one input per clip: {args:?}");
        for (index, (seek, length)) in inputs.iter().copied().zip([("0", "1"), ("2", "3")]) {
            assert_eq!(
                args[index - 4..index].to_vec(),
                vec![
                    "-ss".to_owned(),
                    seek.to_owned(),
                    "-t".to_owned(),
                    length.to_owned()
                ],
                "input at {index}: {args:?}"
            );
            assert_eq!(args[index + 1], path, "input at {index}: {args:?}");
        }
    }

    #[test]
    fn the_graph_trims_each_seeked_input_by_duration() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let planned = plan(
            vec![
                clip(0, ComposeTrack::Video, 0.0, 2.0, 5.0),
                clip(0, ComposeTrack::Audio, 2.0, 2.0, 5.0),
            ],
            &sources,
        )
        .expect("plan");
        let graph = build_filter_graph(&planned);
        assert!(!graph.contains("trim=start="), "{graph}");
        assert!(!graph.contains("atrim=start="), "{graph}");
        assert!(graph.contains("trim=duration=3,"), "{graph}");
        assert!(graph.contains("atrim=duration=3,"), "{graph}");
        assert!(graph.contains("setpts=(PTS-STARTPTS)/1+0/TB"), "{graph}");
        assert!(graph.contains("asetpts=PTS-STARTPTS"), "{graph}");
    }

    #[test]
    fn a_clip_referencing_a_missing_source_is_refused() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let error = plan(vec![clip(3, ComposeTrack::Video, 0.0, 0.0, 2.0)], &sources)
            .expect_err("missing source");
        assert!(error.contains("n’existe pas"));
    }

    #[test]
    fn clips_may_overlap_across_layers_but_not_inside_one() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let mut lower = clip(0, ComposeTrack::Video, 0.0, 0.0, 5.0);
        lower.layer = 0;
        let mut upper = clip(0, ComposeTrack::Video, 0.0, 0.0, 5.0);
        upper.layer = 1;
        let planned = plan(vec![lower.clone(), upper], &sources).expect("plan");
        assert_eq!(planned.clips.len(), 2);
        assert_eq!(planned.duration_sec, 5.0);

        let mut clash = lower.clone();
        clash.start_sec = 1.0;
        let error = plan(vec![lower, clash], &sources).expect_err("same layer");
        assert!(error.contains("chevauchent"));
    }

    #[test]
    fn a_higher_layer_is_painted_over_the_lower_one() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let mut upper = clip(0, ComposeTrack::Video, 0.0, 0.0, 3.0);
        upper.layer = 1;
        let lower = clip(0, ComposeTrack::Video, 0.0, 2.0, 5.0);
        // Input order puts V2 first: the graph must still paint V1, then V2.
        let planned = plan(vec![upper, lower], &sources).expect("plan");
        let graph = build_filter_graph(&planned);
        let first = graph.find("[bg][vc1]").expect("V1 overlay");
        let second = graph.find("[vo1][vc0]").expect("V2 overlay");
        assert!(first < second, "graph paints V2 before V1: {graph}");
    }

    #[test]
    fn hiding_a_video_clip_keeps_its_sound_only() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let mut hidden = clip(0, ComposeTrack::Video, 0.0, 0.0, 3.0);
        hidden.hidden = true;
        let planned = plan(vec![hidden], &sources).expect("plan");
        assert!(!planned.has_video);
        assert!(planned.has_audio);
        assert_eq!(planned.output_kind(), MediaKind::Audio);
        assert!(!planned.clips[0].contributes_video);
        assert!(planned.clips[0].contributes_audio);
        let graph = build_filter_graph(&planned);
        assert!(!graph.contains("[v]"));
        assert!(graph.contains("[a]"));
    }

    #[test]
    fn a_layer_above_the_supported_maximum_is_refused() {
        let sources = [source(MediaKind::Video, 10.0, true)];
        let mut deep = clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0);
        deep.layer = MAX_LAYERS;
        let error = plan(vec![deep], &sources).expect_err("layer");
        assert!(error.contains("calques"));
    }

    #[test]
    fn a_recipe_from_the_editor_ignores_the_removed_canvas_fields() {
        let recipe: ComposeRecipe = serde_json::from_value(serde_json::json!({
            "canvasWidth": 640,
            "canvasHeight": 360,
            "clips": [{"source": 0, "outSec": 2}]
        }))
        .expect("recette");
        let sources = [source_sized(1920, 1080)];
        let planned = recipe.plan(&sources, 1080).expect("plan");
        assert_eq!((planned.width, planned.height), (1920, 1080));
    }

    #[test]
    fn a_clip_carries_an_optional_edit_recipe() {
        let recipe: ComposeRecipe = serde_json::from_value(serde_json::json!({
            "clips": [
                {
                    "source": 0,
                    "outSec": 2,
                    "edit": {
                        "speed": 2.0,
                        "volume": 0.5,
                        "crop": {"x": 0.1, "y": 0.2, "width": 0.5, "height": 0.25}
                    }
                },
                {"source": 1, "outSec": 3}
            ]
        }))
        .expect("recette");

        let edited = recipe.clips[0]
            .edit
            .as_ref()
            .expect("édition du premier clip");
        assert_eq!(edited.speed, 2.0);
        assert_eq!(edited.volume, 0.5);
        let crop = edited.crop.expect("recadrage");
        assert_eq!(
            (crop.x, crop.y, crop.width, crop.height),
            (0.1, 0.2, 0.5, 0.25)
        );
        assert!(recipe.clips[1].edit.is_none(), "champ absent : None");

        // The recipe round-trips through JSON: `ComposeClip` stays serializable
        // now that its clips can carry an edit.
        let value = serde_json::to_value(&recipe).expect("sérialisation");
        assert_eq!(value["clips"][0]["edit"]["speed"].as_f64(), Some(2.0));
        assert_eq!(
            value["clips"][0]["edit"]["crop"]["width"].as_f64(),
            Some(0.5)
        );
    }
}
