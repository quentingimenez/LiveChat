//! Sonde `ffprobe` : extraction des caractéristiques techniques d'un média.
//!
//! Les métadonnées produites servent à décider d'un transcodage, à calculer le
//! budget de durée et à renseigner `NormalizedMedia`. La commande et le parseur
//! sont séparés pour rester testables hors ligne.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::process;

/// Délai par défaut d'une sonde ffprobe.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Caractéristiques d'un média détectées par ffprobe.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProbeInfo {
    /// Durée en secondes (absente pour une image).
    pub duration_sec: Option<f64>,
    /// Largeur en pixels du premier flux vidéo.
    pub width: Option<u32>,
    /// Hauteur en pixels du premier flux vidéo.
    pub height: Option<u32>,
    /// Nom du conteneur (`mov,mp4,m4a,3gp,3g2,mj2`, `mp3`, `image2`, …).
    pub format_name: Option<String>,
    /// Codec du premier flux vidéo (`h264`, `vp9`, `png`, …).
    pub video_codec: Option<String>,
    /// Codec du premier flux audio (`aac`, `mp3`, …).
    pub audio_codec: Option<String>,
    /// Format de pixels du premier flux vidéo.
    pub pixel_format: Option<String>,
    /// Date of the first sample of the file, in seconds: it may be negative.
    pub start_sec: Option<f64>,
    /// Date of the first picture of the first video stream, in seconds.
    pub video_start_sec: Option<f64>,
    /// `true` si au moins un flux vidéo (ou image) existe.
    pub has_video: bool,
    /// `true` si au moins un flux audio existe.
    pub has_audio: bool,
    /// Embedded cover (`attached_pic` stream, e.g. an MP3's album art). Such
    /// a stream is a still picture, never a video track: it does not count in
    /// `has_video`.
    pub cover: Option<ProbeCover>,
}

/// Embedded cover picture of an audio file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeCover {
    /// Picture codec (`mjpeg`, `png`, …).
    pub codec: String,
    /// Width in pixels.
    pub width: Option<u32>,
    /// Height in pixels.
    pub height: Option<u32>,
}

impl ProbeInfo {
    /// `true` si la vidéo est plus haute que large.
    pub fn is_vertical(&self) -> bool {
        match (self.width, self.height) {
            (Some(width), Some(height)) => width > 0 && height > width,
            _ => false,
        }
    }

    /// Durée exacte en centièmes de seconde, arrondie au centième le plus proche.
    ///
    /// `None` sans durée exploitable (image, flux sans durée, valeur non
    /// finie) : l'appelant décide alors de l'affichage, rien n'est inventé. Une
    /// durée positive mais inférieure au centième vaut un centième, jamais
    /// zéro : la colonne `duration_cs` interdit `0` et la valeur sert de
    /// référence de lecture.
    pub fn duration_cs(&self) -> Option<i64> {
        self.duration_sec
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .map(|duration| (duration * 100.0).round().max(1.0) as i64)
    }

    /// Durée arrondie au supérieur en secondes, dérivée de [`Self::duration_cs`].
    ///
    /// L'affichage (`duration_sec`) et la lecture (`duration_cs`) restent
    /// cohérents : `duration_sec == ceil(duration_cs / 100)` par construction.
    pub fn duration_ceil_sec(&self) -> Option<i64> {
        self.duration_cs().map(seconds_from_cs)
    }
}

/// Secondes affichées pour une durée en centièmes : arrondi au supérieur.
///
/// `i64::div_ceil` n'est pas stable sur la toolchain du dépôt : la division
/// entière explicite garde le même résultat sans dépendre d'une feature.
pub fn seconds_from_cs(duration_cs: i64) -> i64 {
    let remainder = duration_cs % 100;
    duration_cs / 100 + if remainder == 0 { 0 } else { 1 }
}

#[derive(Debug, Deserialize)]
struct RawProbe {
    #[serde(default)]
    streams: Vec<RawStream>,
    format: Option<RawFormat>,
}

#[derive(Debug, Deserialize)]
struct RawStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    pix_fmt: Option<String>,
    start_time: Option<String>,
    duration: Option<String>,
    #[serde(default)]
    disposition: RawDisposition,
}

impl RawStream {
    fn is_attached_picture(&self) -> bool {
        self.disposition.attached_pic == 1
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawDisposition {
    #[serde(default)]
    attached_pic: u8,
}

#[derive(Debug, Deserialize)]
struct RawFormat {
    start_time: Option<String>,
    duration: Option<String>,
    format_name: Option<String>,
}

/// Arguments ffprobe pour une sonde JSON.
///
/// Le chemin est fourni via `-i` (option d'entrée) plutôt qu'en argument
/// positionnel : un chemin local commençant par `-` ne peut alors plus être
/// interprété comme une option ffprobe (AUD-A4-012).
pub fn probe_args(path: &Path) -> Vec<String> {
    vec![
        "-v".to_string(),
        "error".to_string(),
        "-show_entries".to_string(),
        "stream=codec_type,codec_name,width,height,pix_fmt,start_time,duration:stream_disposition=attached_pic:format=start_time,duration,format_name"
            .to_string(),
        "-of".to_string(),
        "json".to_string(),
        "-i".to_string(),
        path.display().to_string(),
    ]
}

/// Exécute ffprobe sur un fichier local.
pub async fn probe(ffprobe: &Path, path: &Path, timeout: Duration) -> MediaResult<ProbeInfo> {
    let output = process::run_command(
        ffprobe,
        &probe_args(path),
        timeout,
        MediaErrorCode::InvalidMedia,
    )
    .await?;
    parse_probe_json(&output.stdout)
}

/// Parse la sortie JSON de ffprobe.
pub fn parse_probe_json(json: &str) -> MediaResult<ProbeInfo> {
    let raw: RawProbe = serde_json::from_str(json).map_err(|error| {
        MediaError::with_raw(
            MediaErrorCode::InvalidMedia,
            "réponse ffprobe illisible",
            error.to_string(),
        )
    })?;
    let mut info = ProbeInfo {
        format_name: raw
            .format
            .as_ref()
            .and_then(|format| format.format_name.clone()),
        ..ProbeInfo::default()
    };
    if let Some(format) = &raw.format {
        info.duration_sec = format.duration.as_deref().and_then(parse_seconds);
        info.start_sec = format.start_time.as_deref().and_then(parse_date);
    }
    info.cover = raw
        .streams
        .iter()
        .find(|stream| {
            stream.codec_type.as_deref() == Some("video") && stream.is_attached_picture()
        })
        .and_then(|stream| {
            let codec = stream.codec_name.clone().filter(|codec| codec != "none")?;
            Some(ProbeCover {
                codec,
                width: stream.width.filter(|width| *width > 0),
                height: stream.height.filter(|height| *height > 0),
            })
        });
    if let Some(stream) = raw.streams.iter().find(|stream| {
        stream.codec_type.as_deref() == Some("video") && !stream.is_attached_picture()
    }) {
        info.has_video = true;
        info.video_codec = stream.codec_name.clone().filter(|codec| codec != "none");
        info.width = stream.width.filter(|width| *width > 0);
        info.height = stream.height.filter(|height| *height > 0);
        info.pixel_format = stream.pix_fmt.clone();
        info.video_start_sec = stream.start_time.as_deref().and_then(parse_date);
        if info.duration_sec.is_none() {
            info.duration_sec = stream.duration.as_deref().and_then(parse_seconds);
        }
    }
    if let Some(stream) = raw
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("audio"))
    {
        info.has_audio = true;
        info.audio_codec = stream.codec_name.clone().filter(|codec| codec != "none");
        if info.duration_sec.is_none() {
            info.duration_sec = stream.duration.as_deref().and_then(parse_seconds);
        }
    }
    Ok(info)
}

/// A date in seconds; `N/A` is none.
fn parse_date(raw: &str) -> Option<f64> {
    raw.trim()
        .parse()
        .ok()
        .filter(|date: &f64| date.is_finite())
}

fn parse_seconds(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "N/A" {
        return None;
    }
    let parsed = if trimmed.contains(':') {
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() != 3 {
            return None;
        }
        let hours = parts[0].parse::<f64>().ok()?;
        let minutes = parts[1].parse::<f64>().ok()?;
        let seconds = parts[2].parse::<f64>().ok()?;
        hours * 3600.0 + minutes * 60.0 + seconds
    } else {
        trimmed.parse::<f64>().ok()?
    };
    (parsed.is_finite() && parsed > 0.0).then_some(parsed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    const VIDEO_JSON: &str = r#"{
        "streams": [
            {"codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080,
             "pix_fmt": "yuv420p", "duration": "12.345000"},
            {"codec_type": "audio", "codec_name": "aac", "duration": "12.345000"}
        ],
        "format": {"duration": "12.5", "format_name": "mov,mp4,m4a,3gp,3g2,mj2"}
    }"#;

    #[test]
    fn parses_video_probe() {
        let info = parse_probe_json(VIDEO_JSON).unwrap();
        assert_eq!(info.width, Some(1920));
        assert_eq!(info.height, Some(1080));
        assert_eq!(info.video_codec.as_deref(), Some("h264"));
        assert_eq!(info.audio_codec.as_deref(), Some("aac"));
        assert_eq!(info.pixel_format.as_deref(), Some("yuv420p"));
        assert!(info.has_video && info.has_audio);
        assert_eq!(info.duration_cs(), Some(1250));
        assert_eq!(info.duration_ceil_sec(), Some(13));
        assert!(!info.is_vertical());
    }

    #[test]
    fn reads_when_the_file_and_its_pictures_start() {
        let dates = |file: &str, video: &str| {
            let info = parse_probe_json(&format!(
                r#"{{"streams": [
                    {{"codec_type": "audio", "start_time": "7.0"}},
                    {{"codec_type": "video", "start_time": "8.0",
                      "disposition": {{"attached_pic": 1}}}},
                    {{"codec_type": "video"{video}}}
                ], "format": {{{file}}}}}"#
            ))
            .unwrap();
            (info.start_sec, info.video_start_sec)
        };
        assert_eq!(
            dates(
                r#""start_time": "-0.021333""#,
                r#", "start_time": "0.080000""#
            ),
            (Some(-0.021_333), Some(0.08))
        );
        let zero = (
            r#""start_time": "0.000000""#,
            r#", "start_time": "0.000000""#,
        );
        assert_eq!(dates(zero.0, zero.1), (Some(0.0), Some(0.0)));
        let unknown = (r#""start_time": "N/A""#, r#", "start_time": "inf""#);
        assert_eq!(dates(unknown.0, unknown.1), (None, None));
        assert_eq!(dates("", ""), (None, None));
        let args = probe_args(Path::new("a.mp4"));
        let entries = args.iter().find(|arg| arg.starts_with("stream=")).unwrap();
        assert_eq!(entries.matches("start_time").count(), 2, "{entries}");
    }

    // Ce que protège ce test : la durée exacte garde les centièmes de
    // ffprobe (plus de perte à l'arrondi supérieur en secondes) tout en
    // laissant `duration_sec` à `ceil(cs / 100)` pour l'affichage.
    #[test]
    fn duration_cs_keeps_the_hundredths_of_a_probed_duration() {
        let info = ProbeInfo {
            duration_sec: Some(6.008),
            ..ProbeInfo::default()
        };
        assert_eq!(info.duration_cs(), Some(601));
        assert_eq!(info.duration_ceil_sec(), Some(7));
    }

    #[test]
    fn duration_cs_never_returns_zero_for_a_positive_duration() {
        let info = ProbeInfo {
            duration_sec: Some(0.004),
            ..ProbeInfo::default()
        };
        assert_eq!(info.duration_cs(), Some(1));
        assert_eq!(info.duration_ceil_sec(), Some(1));
    }

    #[test]
    fn duration_cs_is_absent_without_a_usable_duration() {
        for duration_sec in [
            None,
            Some(0.0),
            Some(-1.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
        ] {
            let info = ProbeInfo {
                duration_sec,
                ..ProbeInfo::default()
            };
            assert_eq!(info.duration_cs(), None, "duration_sec = {duration_sec:?}");
            assert_eq!(info.duration_ceil_sec(), None);
        }
    }

    #[test]
    fn parses_audio_only_and_image_probes() {
        let audio = parse_probe_json(
            r#"{"streams":[{"codec_type":"audio","codec_name":"mp3"}],"format":{"duration":"7.5","format_name":"mp3"}}"#,
        )
        .unwrap();
        assert!(audio.has_audio && !audio.has_video);
        assert_eq!(audio.duration_cs(), Some(750));
        assert_eq!(audio.duration_ceil_sec(), Some(8));
        let image = parse_probe_json(
            r#"{"streams":[{"codec_type":"video","codec_name":"png","width":300,"height":600}],"format":{"format_name":"png_pipe"}}"#,
        )
        .unwrap();
        assert!(image.has_video && !image.has_audio);
        assert!(image.is_vertical());
        assert_eq!(image.duration_cs(), None);
        assert_eq!(image.duration_ceil_sec(), None);
    }

    #[test]
    fn an_embedded_cover_is_not_a_video_track() {
        // MP3 with album art: ffprobe reports the cover as an `attached_pic`
        // mjpeg "video" stream.
        let info = parse_probe_json(
            r#"{"streams":[
                {"codec_type":"audio","codec_name":"mp3","disposition":{"attached_pic":0}},
                {"codec_type":"video","codec_name":"mjpeg","width":480,"height":360,"disposition":{"attached_pic":1}}
            ],"format":{"duration":"233.17","format_name":"mp3"}}"#,
        )
        .unwrap();
        assert!(info.has_audio);
        assert!(!info.has_video);
        let cover = info.cover.as_ref().expect("pochette détectée");
        assert_eq!(cover.codec, "mjpeg");
        assert_eq!((cover.width, cover.height), (Some(480), Some(360)));
        assert_eq!(info.width, None);
        assert_eq!(info.duration_cs(), Some(23317));
        assert_eq!(info.duration_ceil_sec(), Some(234));
    }

    #[test]
    fn parses_colon_and_unknown_durations() {
        assert_eq!(parse_seconds("01:02:03.5"), Some(3723.5));
        assert_eq!(parse_seconds("N/A"), None);
        assert_eq!(parse_seconds(""), None);
        assert_eq!(parse_seconds("-1"), None);
        assert_eq!(parse_seconds("0"), None);
    }

    #[test]
    fn rejects_invalid_json() {
        let error = parse_probe_json("pas du json").unwrap_err();
        assert!(error.is(MediaErrorCode::InvalidMedia));
    }

    #[test]
    fn probe_args_are_stable() {
        let args = probe_args(Path::new("C:\\media\\clip.mp4"));
        assert_eq!(args[0], "-v");
        assert_eq!(args[1], "error");
        assert_eq!(args[3].split(':').count(), 3);
        assert_eq!(args[args.len() - 2], "-i");
        assert_eq!(args.last().unwrap(), "C:\\media\\clip.mp4");
    }

    #[test]
    fn probe_args_protect_option_like_paths() {
        let args = probe_args(Path::new("-version"));
        let input_index = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(input_index, args.len() - 2);
        assert_eq!(args.last().unwrap(), "-version");
    }
}
