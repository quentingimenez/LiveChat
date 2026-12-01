//! Rendu réel d'un montage multi-clips avec ffmpeg.
//!
//! Ignoré par défaut (nécessite `ffmpeg` et `ffprobe` sur le PATH) :
//! `cargo test -p lc-media --test compose_ffmpeg -- --ignored --nocapture`.
//!
//! Les tests unitaires de `compose.rs` vérifient le plan et le graphe ; ce test
//! vérifie que le graphe est réellement accepté par ffmpeg et que le fichier
//! produit a la bonne durée, la bonne taille et une piste audio.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use lc_media::compose::{apply_compose, ComposeClip, ComposeRecipe, ComposeSource, ComposeTrack};
use lc_media::edit::{CropRect, EditRecipe};
use lc_media::probe::probe;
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
