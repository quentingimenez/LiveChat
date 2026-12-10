//! Rendu réel d'un montage multi-clips avec ffmpeg.
//!
//! Ignoré par défaut (nécessite `ffmpeg` et `ffprobe` sur le PATH) :
//! `cargo test -p lc-media --test compose_ffmpeg -- --ignored --nocapture`.
//!
//! Les tests unitaires de `compose.rs` vérifient le plan et le graphe ; ces tests
//! vérifient que le graphe est réellement accepté par ffmpeg et que les fichiers
//! produits ont la bonne durée, la bonne taille, les bonnes couleurs, les bonnes
//! couches et la bonne longueur de son.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use lc_media::compose::{apply_compose, ComposeClip, ComposeRecipe, ComposeSource, ComposeTrack};
use lc_media::edit::{CropRect, EditRecipe};
use lc_media::probe::probe;
use lc_media::transcode::{loudness_args, parse_loudness, Loudness};
use lc_media::{MediaConfig, MediaKind, MediaPipeline, VideoEncoder};

fn config(directory: &Path) -> MediaConfig {
    let mut config = MediaConfig::default();
    config.storage.directory = directory.join("media");
    config.video.encoder = VideoEncoder::LibX264;
    config.video.max_height = 1080;
    config
}

fn clip(
    source: usize,
    track: ComposeTrack,
    start_sec: f64,
    in_sec: f64,
    out_sec: f64,
) -> ComposeClip {
    ComposeClip {
        source,
        track,
        start_sec,
        in_sec,
        out_sec,
        ..ComposeClip::default()
    }
}

fn sample(config: &MediaConfig, directory: &Path, name: &str, duration: u32) -> PathBuf {
    let path = directory.join(format!("{name}.mp4"));
    let status = std::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=duration={duration}:size=320x240:rate=30"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:duration={duration}"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&path)
        .status()
        .expect("ffmpeg démarré");
    assert!(status.success(), "génération de {name} impossible");
    path
}

fn color_sample(
    config: &MediaConfig,
    directory: &Path,
    name: &str,
    color: &str,
    width: u32,
    height: u32,
    duration: u32,
) -> PathBuf {
    let path = directory.join(format!("{name}.mp4"));
    let status = std::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={color}:s={width}x{height}:r=30:d={duration}"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&path)
        .status()
        .expect("ffmpeg démarré");
    assert!(status.success(), "génération de {name} impossible");
    path
}

/// A video whose sound outlasts its picture (no `-shortest`): the container
/// and the probed duration follow the sound, while the video stream reaches EOF
/// earlier.
fn color_with_longer_sound(
    config: &MediaConfig,
    directory: &Path,
    name: &str,
    color: &str,
    width: u32,
    height: u32,
    picture_duration: u32,
    sound_duration: u32,
) -> PathBuf {
    let path = directory.join(format!("{name}.mp4"));
    let status = std::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={color}:s={width}x{height}:r=30:d={picture_duration}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:duration={sound_duration}"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
        ])
        .arg(&path)
        .status()
        .expect("ffmpeg démarré");
    assert!(status.success(), "génération de {name} impossible");
    path
}

fn gray_frame(config: &MediaConfig, path: &Path, at_sec: f64, width: u32, height: u32) -> Vec<u8> {
    let output = std::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-ss",
            &format!("{at_sec}"),
            "-i",
        ])
        .arg(path)
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "-"])
        .output()
        .expect("ffmpeg démarré");
    assert!(
        output.status.success(),
        "décodage d'une image impossible : {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout.len(),
        (width * height) as usize,
        "taille d'image inattendue"
    );
    output.stdout
}

/// Mean luma of the rectangle `[left, right) x [top, bottom)`.
fn mean_luma(frame: &[u8], width: u32, left: u32, top: u32, right: u32, bottom: u32) -> f64 {
    let stride = width as usize;
    let mut sum = 0_u64;
    let mut count = 0_u64;
    for y in top..bottom {
        for x in left..right {
            sum += u64::from(frame[y as usize * stride + x as usize]);
            count += 1;
        }
    }
    assert!(count > 0, "zone de mesure vide");
    sum as f64 / count as f64
}

async fn source(config: &MediaConfig, path: &Path, kind: MediaKind) -> ComposeSource {
    let probed = probe(&config.tools.ffprobe, path, Duration::from_secs(30))
        .await
        .expect("sonde");
    ComposeSource {
        path: path.to_path_buf(),
        kind,
        duration_sec: probed.duration_sec.expect("durée"),
        width: probed.width,
        height: probed.height,
        has_audio: probed.has_audio,
    }
}

/// Mean volume of the audio window `[at_sec, at_sec + window_sec)`, in dB.
/// `None` when the file has no audio samples in that window (no `apad`, a cut
/// too short, …), which is different from digital silence (`-inf`/about -91 dB).
fn mean_volume_db(config: &MediaConfig, path: &Path, at_sec: f64, window_sec: f64) -> Option<f64> {
    let output = std::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-hide_banner",
            "-nostats",
            "-v",
            "info",
            "-ss",
            &format!("{at_sec}"),
            "-t",
            &format!("{window_sec}"),
            "-i",
        ])
        .arg(path)
        .args(["-vn", "-af", "volumedetect", "-f", "null", "-"])
        .output()
        .expect("ffmpeg démarré");
    assert!(
        output.status.success(),
        "mesure du volume impossible : {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr.lines().find(|line| line.contains("mean_volume:"))?;
    let value = line
        .split("mean_volume:")
        .nth(1)?
        .trim()
        .strip_suffix(" dB")?;
    if value == "-inf" {
        Some(f64::NEG_INFINITY)
    } else {
        value.parse().ok()
    }
}

/// Duration of the first audio stream, in seconds.
fn audio_duration_sec(config: &MediaConfig, path: &Path) -> f64 {
    let output = std::process::Command::new(&config.tools.ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .expect("ffprobe démarré");
    assert!(
        output.status.success(),
        "sonde de la piste audio impossible : {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("durée de la piste audio")
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn renders_a_two_clip_montage_with_its_sound_mix() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let first = sample(&config, temp.path(), "premier", 2);
    let second = sample(&config, temp.path(), "second", 3);
    let sources = [
        source(&config, &first, MediaKind::Video).await,
        source(&config, &second, MediaKind::Video).await,
    ];

    let recipe = ComposeRecipe {
        clips: vec![
            clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0),
            clip(1, ComposeTrack::Video, 2.0, 0.0, 3.0),
            // The second source also feeds A1, one second after the picture ends.
            clip(1, ComposeTrack::Audio, 3.0, 0.0, 2.0),
        ],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");

    let output = temp.path().join("montage.mp4");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu du montage");
    assert!(output.exists(), "fichier de sortie absent");

    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    // The canvas is the size of the first visible video clip's source.
    assert_eq!((probed.width, probed.height), (Some(320), Some(240)));
    assert!(probed.has_video, "le montage doit garder une image");
    assert_eq!(probed.video_codec.as_deref(), Some("h264"));
    assert!(probed.has_audio, "le mixage doit produire une piste audio");
    assert_eq!(probed.audio_codec.as_deref(), Some("aac"));
    let duration = probed.duration_sec.expect("durée");
    assert!(
        (duration - 5.0).abs() < 0.25,
        "durée inattendue : {duration}"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn seeks_a_late_clip_on_its_input() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let long = sample(&config, temp.path(), "long", 60);
    let sources = [source(&config, &long, MediaKind::Video).await];

    // One clip taken at 50 s of a 60 s source, then one clip from its start:
    // the first input must be seeked instead of decoded from second 0.
    let recipe = ComposeRecipe {
        clips: vec![
            clip(0, ComposeTrack::Video, 0.0, 50.0, 52.0),
            clip(0, ComposeTrack::Video, 2.0, 0.0, 1.0),
        ],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");

    let output = temp.path().join("montage-seek.mp4");
    let started = std::time::Instant::now();
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu du montage");
    eprintln!(
        "render of the 60 s source montage took {:.3} s",
        started.elapsed().as_secs_f64()
    );
    assert!(output.exists(), "fichier de sortie absent");

    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert!((probed.width, probed.height) == (Some(320), Some(240)));
    assert!(probed.has_video, "le montage doit garder une image");
    assert!(probed.has_audio, "le montage doit garder une piste audio");
    let duration = probed.duration_sec.expect("durée");
    assert!(
        (duration - 3.0).abs() < 0.15,
        "durée inattendue : {duration}"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn renders_stacked_video_layers() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let lower = sample(&config, temp.path(), "fond", 2);
    let upper = sample(&config, temp.path(), "calque", 2);
    let sources = [
        source(&config, &lower, MediaKind::Video).await,
        source(&config, &upper, MediaKind::Video).await,
    ];

    let mut top = clip(1, ComposeTrack::Video, 0.0, 0.0, 2.0);
    top.layer = 1;
    let recipe = ComposeRecipe {
        clips: vec![clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0), top],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");

    let output = temp.path().join("calques.mp4");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu des calques");
    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert_eq!((probed.width, probed.height), (Some(320), Some(240)));
    assert!(
        probed.has_video,
        "les deux calques doivent produire une image"
    );
    let duration = probed.duration_sec.expect("durée");
    assert!(
        (duration - 2.0).abs() < 0.25,
        "durée inattendue : {duration}"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn renders_an_audio_only_montage() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let sound = sample(&config, temp.path(), "son", 2);
    let sources = [source(&config, &sound, MediaKind::Audio).await];
    let recipe = ComposeRecipe {
        clips: vec![clip(0, ComposeTrack::Audio, 0.0, 0.0, 2.0)],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");

    let output = temp.path().join("montage.mp3");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu audio");
    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert!(!probed.has_video);
    assert!(probed.has_audio);
    assert_eq!(probed.audio_codec.as_deref(), Some("mp3"));
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn a_render_larger_than_the_size_limit_is_refused() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = config(temp.path());
    let sound = sample(&config, temp.path(), "son", 2);
    let inputs = [(sound, MediaKind::Audio)];
    let recipe = ComposeRecipe {
        clips: vec![clip(0, ComposeTrack::Audio, 0.0, 0.0, 2.0)],
        ..ComposeRecipe::default()
    };
    let render = |config: &MediaConfig| {
        let pipeline = MediaPipeline::new(config.clone()).expect("pipeline");
        let recipe = recipe.clone();
        let inputs = inputs.clone();
        async move { pipeline.render_compose(&inputs, &recipe).await }
    };

    let rendered = render(&config).await.expect("rendu sans limite");
    let size = std::fs::metadata(&rendered.path).expect("taille").len();
    drop(rendered);

    // The limit is inclusive: a file of exactly the limit is kept.
    config.download.max_size_bytes = size;
    assert!(
        render(&config).await.is_ok(),
        "un fichier de {size} octets tient"
    );
    config.download.max_size_bytes = size - 1;
    let Err(error) = render(&config).await else {
        panic!(
            "un fichier de {size} octets dépasse la limite de {} octets",
            size - 1
        );
    };
    assert_eq!(error.code(), lc_media::MediaErrorCode::FileTooLarge);
}

/// A montage that would pass the size limit (`MEDIA_MAX_SIZE_MB`): the
/// encoder's peak bitrate keeps the whole output under it, and the montage
/// is accepted with all its length. Without the cap the same montage weighs
/// several times the limit.
#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn a_montage_is_capped_to_fit_the_size_limit() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = config(temp.path());
    // 20 s of 640×360 noise with a sine track: x264 cannot squeeze it.
    let noisy = temp.path().join("bruit.mp4");
    let status = std::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=20:size=640x360:rate=30,noise=alls=40:allf=t",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=20",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "18",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&noisy)
        .status()
        .expect("ffmpeg démarré");
    assert!(status.success());
    let inputs = [(noisy, MediaKind::Video)];
    let recipe = ComposeRecipe {
        clips: vec![clip(0, ComposeTrack::Video, 0.0, 0.0, 20.0)],
        ..ComposeRecipe::default()
    };
    let render = |config: &MediaConfig| {
        let pipeline = MediaPipeline::new(config.clone()).expect("pipeline");
        let recipe = recipe.clone();
        let inputs = inputs.clone();
        async move { pipeline.render_compose(&inputs, &recipe).await }
    };
    let limit: u64 = 4 * 1024 * 1024;

    let rendered = render(&config).await.expect("rendu sans limite basse");
    let uncapped = std::fs::metadata(&rendered.path).expect("taille").len();
    drop(rendered);
    assert!(
        uncapped > 3 * limit,
        "sans plafond, le montage pèse {uncapped} octets : la limite ne serait pas éprouvée"
    );

    config.download.max_size_bytes = limit;
    let rendered = render(&config).await.expect("rendu plafonné");
    let size = std::fs::metadata(&rendered.path).expect("taille").len();
    assert!(size <= limit, "{size} octets pour une limite de {limit}");
    let probed = probe(
        &config.tools.ffprobe,
        &rendered.path,
        Duration::from_secs(30),
    )
    .await
    .expect("sonde de sortie");
    let duration = probed.duration_sec.expect("durée");
    assert!((duration - 20.0).abs() < 0.35, "{duration} s au lieu de 20");
    assert!(probed.has_video && probed.has_audio);
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn renders_a_two_clip_montage_whose_second_clip_is_edited() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let plain = sample(&config, temp.path(), "brut", 2);
    let source_video = sample(&config, temp.path(), "edite", 3);

    // Second clip: top-left quarter, twice as fast. The service pre-renders it
    // and rewires the clip at neutral speed/volume on the whole rendered file;
    // this test follows the same steps before composing.
    let mut edited = clip(0, ComposeTrack::Video, 2.0, 0.0, 3.0);
    edited.edit = Some(EditRecipe {
        crop: Some(CropRect {
            x: 0.0,
            y: 0.0,
            width: 0.5,
            height: 0.5,
        }),
        speed: 2.0,
        ..EditRecipe::default()
    });
    let edit = edited.edit.take().expect("édition du clip");
    let pipeline = MediaPipeline::new(config.clone()).expect("pipeline");
    let rendered_edit = pipeline
        .render_edit(&source_video, MediaKind::Video, &edit)
        .await
        .expect("édition du clip");
    assert!(rendered_edit.path.exists(), "clip édité absent");
    let edited_probe = probe(
        &config.tools.ffprobe,
        &rendered_edit.path,
        Duration::from_secs(30),
    )
    .await
    .expect("sonde du clip édité");
    assert!(edited_probe.has_video, "le clip édité garde une image");
    assert!(edited_probe.has_audio, "le clip édité garde son son");
    let edited_duration = edited_probe.duration_sec.expect("durée du clip édité");
    assert!(
        (edited_duration - 1.5).abs() < 0.15,
        "durée du clip édité inattendue : {edited_duration}"
    );
    edited.source = 1;
    edited.in_sec = 0.0;
    edited.out_sec = rendered_edit.plan.output_duration_sec;
    edited.speed = 1.0;
    edited.volume = 1.0;

    let sources = [
        source(&config, &plain, MediaKind::Video).await,
        source(
            &config,
            &rendered_edit.path,
            rendered_edit.plan.output_kind(),
        )
        .await,
    ];
    let recipe = ComposeRecipe {
        clips: vec![clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0), edited],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");

    let output = temp.path().join("montage-edite.mp4");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu du montage édité");
    assert!(output.exists(), "fichier de sortie absent");

    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert_eq!((probed.width, probed.height), (Some(320), Some(240)));
    assert!(probed.has_video, "le montage édité doit garder une image");
    assert_eq!(probed.video_codec.as_deref(), Some("h264"));
    assert!(
        probed.has_audio,
        "le montage édité doit garder une piste audio"
    );
    assert_eq!(probed.audio_codec.as_deref(), Some("aac"));
    let duration = probed.duration_sec.expect("durée");
    let expected = 2.0 + rendered_edit.plan.output_duration_sec;
    assert!(
        (duration - expected).abs() < 0.25,
        "durée inattendue : {duration} (attendu {expected})"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn centres_a_smaller_clip_on_the_canvas() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let first = color_sample(&config, temp.path(), "noir", "black", 640, 360, 2);
    let second = color_sample(&config, temp.path(), "blanc", "white", 320, 240, 2);
    let sources = [
        source(&config, &first, MediaKind::Video).await,
        source(&config, &second, MediaKind::Video).await,
    ];

    let recipe = ComposeRecipe {
        clips: vec![
            clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0),
            clip(1, ComposeTrack::Video, 2.0, 0.0, 2.0),
        ],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");
    // The first visible video clip drives the canvas.
    assert_eq!((plan.width, plan.height), (640, 360));

    let output = temp.path().join("centre.mp4");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu du montage");
    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert_eq!((probed.width, probed.height), (Some(640), Some(360)));

    // The white 320x240 clip is scaled to 480x360 and centred: 80 black
    // columns on each side, so the leftmost 40 are black and the centre is
    // white during the second clip.
    let frame = gray_frame(&config, &output, 3.0, 640, 360);
    let left_band = mean_luma(&frame, 640, 0, 0, 40, 360);
    assert!(
        left_band < 30.0,
        "la marge gauche devrait être noire : luma {left_band}"
    );
    let centre = mean_luma(&frame, 640, 300, 160, 340, 200);
    assert!(
        centre > 200.0,
        "le centre devrait être blanc : luma {centre}"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn a_lone_vertical_clip_keeps_its_own_canvas() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let vertical = color_sample(&config, temp.path(), "vertical", "white", 360, 640, 2);
    let sources = [source(&config, &vertical, MediaKind::Video).await];

    let recipe = ComposeRecipe {
        clips: vec![clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0)],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");
    assert_eq!((plan.width, plan.height), (360, 640));

    let output = temp.path().join("vertical-montage.mp4");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu du montage vertical");
    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert_eq!((probed.width, probed.height), (Some(360), Some(640)));
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn a_gap_between_video_clips_is_black() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let white = color_sample(&config, temp.path(), "blanc", "white", 320, 240, 2);
    let red = color_sample(&config, temp.path(), "rouge", "red", 320, 240, 2);
    let sources = [
        source(&config, &white, MediaKind::Video).await,
        source(&config, &red, MediaKind::Video).await,
    ];

    // A one second hole between the two clips: the black canvas must show
    // through it instead of the first clip freezing until the second starts.
    let recipe = ComposeRecipe {
        clips: vec![
            clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0),
            clip(1, ComposeTrack::Video, 3.0, 0.0, 2.0),
        ],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");
    assert_eq!(plan.duration_sec, 5.0);

    let output = temp.path().join("trou.mp4");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu du montage");
    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert_eq!((probed.width, probed.height), (Some(320), Some(240)));
    let duration = probed.duration_sec.expect("durée");
    assert!(
        (duration - 5.0).abs() < 0.1,
        "durée inattendue : {duration}"
    );

    let inside_first = mean_luma(
        &gray_frame(&config, &output, 1.0, 320, 240),
        320,
        0,
        0,
        320,
        240,
    );
    let gap = mean_luma(
        &gray_frame(&config, &output, 2.5, 320, 240),
        320,
        0,
        0,
        320,
        240,
    );
    let inside_second = mean_luma(
        &gray_frame(&config, &output, 4.0, 320, 240),
        320,
        0,
        0,
        320,
        240,
    );
    assert!(
        inside_first > 180.0,
        "le premier clip devrait être blanc : luma {inside_first}"
    );
    assert!(
        gap < 30.0,
        "le trou entre les clips devrait être noir : luma {gap}"
    );
    assert!(
        (50.0..=130.0).contains(&inside_second),
        "le second clip devrait être rouge : luma {inside_second}"
    );
    assert!(
        inside_first > inside_second + 80.0,
        "les deux clips ne sont pas distincts : luma {inside_first} / {inside_second}"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn the_lower_layer_shows_after_the_upper_stream_ends() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let lower = color_sample(&config, temp.path(), "fond", "white", 320, 240, 4);
    // One second of picture, two seconds of sound: the stored duration is 2 s,
    // so the overlay window stays open after the upper picture stream ends.
    // `eof_action=pass` must then show the lower clip instead of freezing the
    // upper clip's last frame.
    let upper = color_with_longer_sound(&config, temp.path(), "calque", "red", 320, 240, 1, 2);
    let sources = [
        source(&config, &lower, MediaKind::Video).await,
        source(&config, &upper, MediaKind::Video).await,
    ];
    assert!(sources[1].duration_sec >= 1.9);

    let lower_clip = clip(0, ComposeTrack::Video, 0.0, 0.0, 4.0);
    let mut top = clip(1, ComposeTrack::Video, 0.0, 0.0, 2.0);
    top.layer = 1;
    let recipe = ComposeRecipe {
        clips: vec![lower_clip, top],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");
    assert_eq!(plan.duration_sec, 4.0);

    let output = temp.path().join("calques-eof.mp4");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu des calques");
    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert_eq!((probed.width, probed.height), (Some(320), Some(240)));

    let overlapping = mean_luma(
        &gray_frame(&config, &output, 0.5, 320, 240),
        320,
        0,
        0,
        320,
        240,
    );
    let after_eof = mean_luma(
        &gray_frame(&config, &output, 1.25, 320, 240),
        320,
        0,
        0,
        320,
        240,
    );
    assert!(
        (50.0..=130.0).contains(&overlapping),
        "le calque supérieur devrait être rouge pendant le chevauchement : luma {overlapping}"
    );
    assert!(
        after_eof > 180.0,
        "le calque inférieur devrait réapparaître après la fin du flux supérieur : luma {after_eof}"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn a_short_sound_is_padded_silent_to_the_project_end() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let video = color_sample(&config, temp.path(), "image", "white", 320, 240, 3);
    let sound = sample(&config, temp.path(), "son-court", 1);
    let sources = [
        source(&config, &video, MediaKind::Video).await,
        source(&config, &sound, MediaKind::Audio).await,
    ];

    let recipe = ComposeRecipe {
        clips: vec![
            clip(0, ComposeTrack::Video, 0.0, 0.0, 3.0),
            clip(1, ComposeTrack::Audio, 0.0, 0.0, 1.0),
        ],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");
    assert_eq!(plan.duration_sec, 3.0);

    let output = temp.path().join("montage-son-court.mp4");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu du montage");
    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert!(probed.has_audio, "le montage doit garder une piste audio");
    let duration = probed.duration_sec.expect("durée");
    assert!(
        (duration - 3.0).abs() < 0.1,
        "durée inattendue : {duration}"
    );
    let audio_duration = audio_duration_sec(&config, &output);
    assert!(
        (audio_duration - 3.0).abs() < 0.1,
        "la piste audio devrait durer 3 s : {audio_duration}"
    );

    let voice = mean_volume_db(&config, &output, 0.2, 0.4)
        .expect("le clip audio devrait être audible au début");
    assert!(voice > -40.0, "le début devrait être audible : {voice} dB");
    let tail = mean_volume_db(&config, &output, 2.0, 0.5)
        .expect("apad doit prolonger la piste audio jusqu’à la fin du projet");
    assert!(
        tail < -60.0,
        "la fin devrait être silencieuse après le clip : {tail} dB"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn a_sound_longer_than_the_video_is_cut_at_the_project_end() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let video = color_sample(&config, temp.path(), "image", "white", 320, 240, 3);
    let sound = sample(&config, temp.path(), "son-long", 6);
    let sound_source = source(&config, &sound, MediaKind::Audio).await;
    assert!(
        sound_source.duration_sec > 3.0,
        "la source sonore doit dépasser le projet : {} s",
        sound_source.duration_sec
    );
    let sources = [
        source(&config, &video, MediaKind::Video).await,
        sound_source,
    ];

    // The 6 s source is trimmed to the 3 s project: both the container and the
    // audio stream must stop at the project end, not follow the source.
    let recipe = ComposeRecipe {
        clips: vec![
            clip(0, ComposeTrack::Video, 0.0, 0.0, 3.0),
            clip(1, ComposeTrack::Audio, 0.0, 0.0, 3.0),
        ],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");
    assert_eq!(plan.duration_sec, 3.0);

    let output = temp.path().join("montage-son-long.mp4");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu du montage");
    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert!(probed.has_audio, "le montage doit garder une piste audio");
    let duration = probed.duration_sec.expect("durée");
    assert!(
        (duration - 3.0).abs() < 0.1,
        "durée inattendue : {duration}"
    );
    let audio_duration = audio_duration_sec(&config, &output);
    assert!(
        (audio_duration - 3.0).abs() < 0.1,
        "la piste audio devrait être coupée à 3 s : {audio_duration}"
    );

    let end = mean_volume_db(&config, &output, 2.7, 0.2)
        .expect("le son doit encore être présent juste avant la fin");
    assert!(
        end > -40.0,
        "le son ne doit pas être coupé avant la fin du projet : {end} dB"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn the_higher_video_layer_is_the_visible_one() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    let lower = color_sample(&config, temp.path(), "fond", "white", 320, 240, 2);
    let upper = color_sample(&config, temp.path(), "calque", "red", 320, 240, 2);
    let sources = [
        source(&config, &lower, MediaKind::Video).await,
        source(&config, &upper, MediaKind::Video).await,
    ];

    // The upper clip comes first in the recipe: only its layer must decide who
    // is visible while the two full-canvas clips overlap.
    // `renders_stacked_video_layers` only probes the size and duration of such
    // a montage; it never reads the pixels, so this test is not redundant.
    let mut top = clip(1, ComposeTrack::Video, 0.5, 0.0, 1.5);
    top.layer = 1;
    let recipe = ComposeRecipe {
        clips: vec![top, clip(0, ComposeTrack::Video, 0.0, 0.0, 2.0)],
        ..ComposeRecipe::default()
    };
    let plan = recipe
        .plan(&sources, config.video.max_height)
        .expect("plan");
    assert_eq!(plan.duration_sec, 2.0);

    let output = temp.path().join("ordre-calques.mp4");
    apply_compose(&sources, &output, &plan, &config)
        .await
        .expect("rendu des calques");
    let probed = probe(&config.tools.ffprobe, &output, Duration::from_secs(30))
        .await
        .expect("sonde de sortie");
    assert_eq!((probed.width, probed.height), (Some(320), Some(240)));

    let before = mean_luma(
        &gray_frame(&config, &output, 0.2, 320, 240),
        320,
        0,
        0,
        320,
        240,
    );
    let overlap = mean_luma(
        &gray_frame(&config, &output, 1.0, 320, 240),
        320,
        0,
        0,
        320,
        240,
    );
    assert!(
        before > 180.0,
        "le calque inférieur devrait être blanc avant le chevauchement : luma {before}"
    );
    assert!(
        (50.0..=130.0).contains(&overlap),
        "le calque supérieur devrait couvrir le calque inférieur : luma {overlap}"
    );
}

/// A tone of `duration` seconds at `amplitude` (linear), as an MP3: one sound
/// lane of a recording.
fn tone(
    config: &MediaConfig,
    directory: &Path,
    name: &str,
    frequency: u32,
    amplitude: f64,
    duration: u32,
) -> PathBuf {
    let path = directory.join(format!("{name}.mp3"));
    let status = std::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={frequency}:duration={duration}"),
            "-af",
            &format!("volume={amplitude}"),
            "-c:a",
            "libmp3lame",
        ])
        .arg(&path)
        .status()
        .expect("ffmpeg démarré");
    assert!(status.success(), "génération de {name} impossible");
    path
}

/// Integrated loudness and true peak of a rendered file, measured like the
/// normalizer measures a source.
fn loudness(config: &MediaConfig, path: &Path) -> Loudness {
    let output = std::process::Command::new(&config.tools.ffmpeg)
        .args(loudness_args(path))
        .output()
        .expect("ffmpeg démarré");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "mesure impossible : {stderr}");
    parse_loudness(&stderr).unwrap_or_else(|| panic!("résumé ebur128 absent : {stderr}"))
}

#[tokio::test]
#[ignore = "nécessite ffmpeg installé"]
async fn a_normalized_recording_mix_reaches_the_target_loudness() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = config(temp.path());
    // Three lanes of a recording, all far too quiet: voice, call and game.
    let mut sources = Vec::new();
    for (name, frequency, amplitude) in [
        ("micro", 220, 0.02),
        ("discord", 330, 0.03),
        ("jeu", 550, 0.01),
    ] {
        let path = tone(&config, temp.path(), name, frequency, amplitude, 4);
        sources.push(source(&config, &path, MediaKind::Audio).await);
    }
    let clips: Vec<ComposeClip> = (0..3)
        .map(|lane| ComposeClip {
            layer: u32::try_from(lane).unwrap(),
            ..clip(lane, ComposeTrack::Audio, 0.0, 0.0, 4.0)
        })
        .collect();
    let render = |normalize: bool, name: &'static str| {
        let plan = ComposeRecipe {
            clips: clips.clone(),
            normalize,
        }
        .plan(&sources, config.video.max_height)
        .expect("plan");
        let output = temp.path().join(name);
        let sources = &sources;
        let config = &config;
        async move {
            apply_compose(sources, &output, &plan, config)
                .await
                .expect("rendu du mixage");
            output
        }
    };

    let raw = loudness(&config, &render(false, "brut.mp3").await);
    let normalized_path = render(true, "normalise.mp3").await;
    let normalized = loudness(&config, &normalized_path);
    let targets = config.video.loudnorm;
    assert!(
        raw.integrated_lufs < targets.integrated_lufs - 6.0,
        "sans normalize, le mixage reste à son niveau : {raw:?}"
    );
    assert!(
        (normalized.integrated_lufs - targets.integrated_lufs).abs() <= 1.0,
        "le mixage normalisé devrait être à {} LUFS : {normalized:?}",
        targets.integrated_lufs
    );
    assert!(
        normalized.true_peak_dbtp <= targets.true_peak_dbtp,
        "le pic du mixage normalisé dépasse {} dBTP : {normalized:?}",
        targets.true_peak_dbtp
    );
    let duration = audio_duration_sec(&config, &normalized_path);
    assert!(
        (duration - 4.0).abs() < 0.1,
        "le mixage normalisé devrait durer 4 s : {duration}"
    );
}
