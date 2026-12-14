//! `GET`/`HEAD /overlay/media-board/media/{assetId}/audio` — the sound alone of
//! a board media, for the soundboard.
//!
//! The soundboard plays each sound as an HTTP stream when its shortcut is
//! pressed, without keeping a copy. Reading a video's own URL would also bring
//! its whole picture; this route sends only its sound, as it comes, and stores
//! nothing.
//!
//! Authentication and access are those of `GET …/media/{assetId}`
//! ([`super::media_board::authorize_board_media`]): the same signed URL
//! (`clientId`, `exp`, `sig` over `board:{assetId}`), so the `sig` of an
//! asset's media URL is valid here for the same client and expiry. Then:
//!
//! - **audio** (the pipeline stores MP3): the file as it is, exactly like the
//!   media route (`Range` → `206`, `HEAD`, `Accept-Ranges: bytes`, kept by the
//!   client until the URL expires);
//! - **video** with a sound (`media_assets.has_audio = 1`): its audio track as
//!   ADTS, written by ffmpeg while it reads the file. `Content-Type:
//!   audio/aac`, `Accept-Ranges: none`, `Cache-Control: no-store`, no
//!   `Content-Length`; `Range` is ignored (always a `200` from the start).
//!   `HEAD` answers these headers without running ffmpeg;
//! - a video without sound (or not probed yet), a picture, a live:
//!   `404 media_not_found`, like a missing media.
//!
//! ## The ffmpeg command
//!
//! Every video the pipeline makes READY carries AAC (`lc_media::transcode::
//! plan_video`: a copied file or track must already be AAC, anything else is
//! encoded to AAC; the progressive pipeline and the editor encode AAC too), so
//! the track is copied, not encoded ([`AudioTrack::Copy`]):
//!
//! ```text
//! ffmpeg -hide_banner -nostdin -loglevel error -i <file> -map 0:a:0 -vn -sn -dn -c:a copy -f adts pipe:1
//! ```
//!
//! The server stores no audio codec per asset, and probing each file first
//! would delay every press. A file that breaks the rule (stored by an older
//! pipeline, an AAC profile ADTS cannot carry) makes the ADTS muxer refuse it
//! before it writes a byte, so the response waits for ffmpeg's first bytes:
//! when the copy ends without any, the track is encoded instead
//! ([`AudioTrack::Encode`], `-c:a aac -b:a 192k`), and only then.
//!
//! The process, its output and its error drain live in the response body: a
//! client that disconnects (the user's Stop) drops the body, which kills ffmpeg
//! (`kill_on_drop`). Like the windows of a ready media
//! (`super::media::serve_ready_window`), the run takes no slot: copying a track
//! or encoding audio needs no NVENC, the only limited resource.
//!
//! `crate::app` exempts the path from the request timeout and from gzip (prefix
//! `/overlay/media-board/media/`, type `audio/*`), and the rate limiter counts
//! it in the media bucket.

use std::path::Path as FsPath;
use std::process::Stdio;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use lc_domain::MediaKind;
use lc_media::transcode::AUDIO_BITRATE;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, ChildStdout};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::app::AppState;
use crate::media::settings::media_config_for_state;

use super::media::{media_not_found, read_ready_window_stderr};
use super::media_board::{authorize_board_media, serve_board_file, BoardMediaQuery};
use super::{db, db_failure, internal_error};

/// MIME type of the ADTS stream.
pub(crate) const ADTS_MIME: &str = "audio/aac";

/// Bytes read from ffmpeg at a time.
const CHUNK_BYTES: usize = 64 * 1024;

/// How ffmpeg writes the audio track as ADTS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioTrack {
    /// The AAC track as it is, no decoding.
    Copy,
    /// The track encoded to AAC at [`AUDIO_BITRATE`].
    Encode,
}

/// Arguments of the ffmpeg run that writes the first audio track of `file`
/// as ADTS on its standard output.
pub(crate) fn audio_track_args(file: &FsPath, track: AudioTrack) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-i"]
        .map(str::to_owned)
        .to_vec();
    args.push(file.display().to_string());
    args.extend(["-map", "0:a:0", "-vn", "-sn", "-dn"].map(str::to_owned));
    match track {
        AudioTrack::Copy => args.extend(["-c:a", "copy"].map(str::to_owned)),
        AudioTrack::Encode => {
            args.extend(["-c:a", "aac", "-b:a", AUDIO_BITRATE].map(str::to_owned));
        }
    }
    args.extend(["-f", "adts", "pipe:1"].map(str::to_owned));
    args
}

/// Handler `GET`/`HEAD /overlay/media-board/media/{assetId}/audio`.
pub async fn get_media_audio(
    State(state): State<AppState>,
    Path(asset_id_raw): Path<String>,
    Query(query): Query<BoardMediaQuery>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let media = match authorize_board_media(&state, &asset_id_raw, query).await {
        Ok(media) => media,
        Err(response) => return response,
    };
    match media.asset.kind {
        MediaKind::Audio => serve_board_file(&media, method, &headers).await,
        MediaKind::Video => {
            let db = match db(&state) {
                Ok(db) => db,
                Err(response) => return response,
            };
            match db.media_assets().has_audio(media.asset.id).await {
                Ok(Some(true)) => {}
                Ok(has_audio) => {
                    warn!(
                        asset_id = %media.asset.id.to_canonical(),
                        ?has_audio,
                        "son demandé d'une vidéo sans son connu : refus"
                    );
                    return media_not_found();
                }
                Err(db_error) => return db_failure("overlay_media_audio.has_audio", &db_error),
            }
            if method == Method::HEAD {
                // A body of unknown size: an empty one would make the router
                // announce `Content-Length: 0`, an empty sound.
                let unknown_size = futures_util::stream::empty::<Result<Bytes, std::io::Error>>();
                return adts_response(Body::from_stream(unknown_size));
            }
            stream_audio_track(&state, &media.file_path).await
        }
        MediaKind::Image | MediaKind::Live => {
            warn!(
                asset_id = %media.asset.id.to_canonical(),
                kind = ?media.asset.kind,
                "son demandé d'un média sans son : refus"
            );
            media_not_found()
        }
    }
}

/// A `200` ADTS response around `body`.
fn adts_response(body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ADTS_MIME));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Streams the audio track of `file`: copied, or encoded when the copy fails
/// before its first byte.
async fn stream_audio_track(state: &AppState, file: &FsPath) -> Response {
    let ffmpeg = media_config_for_state(state).tools.ffmpeg;
    let extraction = match start_extraction(&ffmpeg, file, AudioTrack::Copy).await {
        Ok(extraction) => extraction,
        Err(StartFailure::Spawn(error)) => {
            warn!(path = %file.display(), %error, "ffmpeg introuvable pour le son d'une vidéo");
            return internal_error();
        }
        Err(StartFailure::NoOutput { status, stderr }) => {
            info!(
                path = %file.display(),
                status = ?status,
                stderr = %stderr,
                "piste audio non copiable en ADTS : réencodage AAC"
            );
            match start_extraction(&ffmpeg, file, AudioTrack::Encode).await {
                Ok(extraction) => extraction,
                Err(failure) => {
                    warn!(
                        path = %file.display(),
                        failure = ?failure,
                        "son d'une vidéo impossible à extraire"
                    );
                    return internal_error();
                }
            }
        }
    };
    adts_response(extraction.into_body(file.display().to_string()))
}

/// Why an ffmpeg run gave no audio.
#[derive(Debug)]
enum StartFailure {
    /// ffmpeg could not be started.
    Spawn(std::io::Error),
    /// ffmpeg ended without writing anything.
    NoOutput {
        status: Option<std::process::ExitStatus>,
        stderr: String,
    },
}

/// An ffmpeg run that already wrote its first bytes.
struct Extraction {
    child: Child,
    stdout: ChildStdout,
    stderr_tail: JoinHandle<String>,
    first: Bytes,
}

/// Starts ffmpeg on `file` and waits for its first bytes.
///
/// A client that disconnects meanwhile drops this future, and with it the
/// child, which `kill_on_drop` stops.
async fn start_extraction(
    ffmpeg: &FsPath,
    file: &FsPath,
    track: AudioTrack,
) -> Result<Extraction, StartFailure> {
    let mut child = tokio::process::Command::new(ffmpeg)
        .args(audio_track_args(file, track))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(StartFailure::Spawn)?;
    let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(StartFailure::Spawn(std::io::Error::other(
            "sorties ffmpeg indisponibles",
        )));
    };
    let stderr_tail = tokio::spawn(read_ready_window_stderr(stderr));
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let read = stdout.read(&mut buffer).await.unwrap_or(0);
    if read == 0 {
        let status = child.wait().await.ok();
        let stderr = stderr_tail.await.unwrap_or_default();
        return Err(StartFailure::NoOutput { status, stderr });
    }
    buffer.truncate(read);
    Ok(Extraction {
        child,
        stdout,
        stderr_tail,
        first: Bytes::from(buffer),
    })
}

impl Extraction {
    /// The response body: the first bytes, then the rest as ffmpeg writes it.
    ///
    /// The child lives in the body state: dropping the body kills it.
    fn into_body(self, display_path: String) -> Body {
        let Self {
            child,
            stdout,
            stderr_tail,
            first,
        } = self;
        let rest = futures_util::stream::unfold(
            (child, stdout, stderr_tail),
            move |(mut child, mut stdout, stderr_tail)| {
                let display_path = display_path.clone();
                async move {
                    let mut buffer = vec![0u8; CHUNK_BYTES];
                    match stdout.read(&mut buffer).await {
                        Ok(0) => {
                            let status = child.wait().await;
                            let tail = stderr_tail.await.unwrap_or_default();
                            if !status.as_ref().is_ok_and(|status| status.success()) {
                                warn!(
                                    path = %display_path,
                                    status = ?status,
                                    stderr = %tail,
                                    "ffmpeg a terminé le son d'une vidéo en échec"
                                );
                            }
                            None
                        }
                        Ok(read) => {
                            buffer.truncate(read);
                            Some((
                                Ok::<_, std::io::Error>(Bytes::from(buffer)),
                                (child, stdout, stderr_tail),
                            ))
                        }
                        Err(error) => {
                            warn!(%error, "lecture du son d'une vidéo en échec");
                            None
                        }
                    }
                }
            },
        );
        let first = futures_util::stream::once(async move { Ok::<_, std::io::Error>(first) });
        Body::from_stream(futures_util::StreamExt::chain(first, rest))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// Value following `flag` in `args`.
    fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|arg| arg == flag)
            .and_then(|index| args.get(index + 1))
            .map(String::as_str)
    }

    #[test]
    fn the_copy_takes_the_first_audio_track_only_and_writes_adts_on_stdout() {
        let args = audio_track_args(FsPath::new("/media/clip.mp4"), AudioTrack::Copy);
        assert_eq!(value_of(&args, "-i"), Some("/media/clip.mp4"));
        assert_eq!(value_of(&args, "-map"), Some("0:a:0"));
        for dropped in ["-vn", "-sn", "-dn", "-nostdin"] {
            assert!(args.iter().any(|arg| arg == dropped), "{dropped}: {args:?}");
        }
        assert_eq!(value_of(&args, "-c:a"), Some("copy"));
        // Nothing is decoded: no bitrate, no filter.
        for absent in ["-b:a", "-af", "-c:v"] {
            assert!(!args.iter().any(|arg| arg == absent), "{absent}: {args:?}");
        }
        assert_eq!(value_of(&args, "-f"), Some("adts"));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    }

    #[test]
    fn the_encode_writes_aac_at_the_pipeline_bitrate() {
        let args = audio_track_args(FsPath::new("clip.mp4"), AudioTrack::Encode);
        assert_eq!(value_of(&args, "-c:a"), Some("aac"));
        assert_eq!(value_of(&args, "-b:a"), Some("192k"));
        assert_eq!(value_of(&args, "-map"), Some("0:a:0"));
        assert!(args.iter().any(|arg| arg == "-vn"));
        assert_eq!(value_of(&args, "-f"), Some("adts"));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    }

    #[tokio::test]
    async fn a_missing_ffmpeg_is_a_spawn_failure_not_a_hang() {
        let failure = start_extraction(
            FsPath::new("lc-ffmpeg-absent-for-this-test"),
            FsPath::new("clip.mp4"),
            AudioTrack::Copy,
        )
        .await;
        assert!(
            matches!(failure, Err(StartFailure::Spawn(_))),
            "{:?}",
            failure.err()
        );
    }
}
