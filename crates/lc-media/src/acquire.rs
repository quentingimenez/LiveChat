//! Acquisition d'une source dans des fichiers en croissance.
//!
//! The progressive play feature reads a media while it is still being
//! downloaded. This module only acquires the source bytes: it plans how a
//! source is fetched (HTTP, one `yt-dlp` stream, or two `yt-dlp` streams for a
//! YouTube video and its audio) and fills [`GrowingFile`] spools that readers
//! can consume before the download ends. Handing those files to ffmpeg is a
//! later step; nothing here transcodes or probes.

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use lc_domain::MediaKind;
use reqwest::header::CONTENT_LENGTH;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};

use crate::config::MediaConfig;
use crate::download::{add_source_cookie_args, ytdlp_common_args, YtdlpOptions};
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::growing::{growing_file, GrowingFile, GrowingWriter};
use crate::http;
use crate::resolve::tiktok::{self, TikTokPage};
use crate::resolve::twitter;
use crate::resolve::ResolvedMedia;
use crate::source::{
    is_tiktok_music_url, kind_from_url, tiktok_post_kind, tweet_status_id, MediaSource, SourceKind,
    TikTokPostKind,
};
use crate::web;

/// Taille d'un bloc lu dans la sortie d'un processus `yt-dlp`.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Nombre de dernières lignes de `stderr` conservées pour un échec.
const STDERR_TAIL_LINES: usize = 8;

/// Longueur maximale d'une ligne de `stderr` conservée en mémoire.
const STDERR_LINE_MAX_BYTES: usize = 8 * 1024;

/// Compteur des acquisitions : chaque acquisition a ses propres spools.
static ACQUISITION_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Plan d'acquisition d'une source, décidé sans télécharger le média.
pub enum AcquirePlan {
    /// YouTube : deux `yt-dlp` simultanés, vidéo et audio.
    Split {
        /// URL canonique YouTube.
        url: String,
    },
    /// Fichier HTTP direct, avec les en-têtes exigés par le CDN.
    Http {
        /// URL du fichier.
        url: String,
        /// En-têtes HTTP à envoyer.
        headers: Vec<(String, String)>,
    },
    /// Source non YouTube confiée à un seul `yt-dlp`.
    YtdlpSingle {
        /// URL canonique de la source.
        url: String,
    },
    /// Fichier en croissance déjà fourni par l'appelant.
    Growing(GrowingFile),
}

/// Construit les arguments de `yt-dlp` qui écrivent le média sur la sortie
/// standard.
///
/// La sortie ne contient que le média : aucun `--print`, aucun
/// `--merge-output-format`. Les quatre derniers arguments sont `-o`, `-`,
/// `--`, puis l'URL.
pub fn build_ytdlp_stream_args(config: &MediaConfig, url: &str, format: &str) -> Vec<String> {
    let mut args = ytdlp_common_args(config, format, &YtdlpOptions::default());
    args.push("-o".to_string());
    args.push("-".to_string());
    args.push("--".to_string());
    args.push(url.to_string());
    args
}

/// Sélecteurs `yt-dlp` des deux pistes d'une acquisition YouTube.
pub(crate) fn split_formats(config: &MediaConfig) -> (&str, &str) {
    (
        &config.tools.ytdlp_progressive_video_format,
        &config.tools.ytdlp_progressive_audio_format,
    )
}

/// Planifie l'acquisition d'une page TikTok déjà lue.
///
/// Une page musique, un carrousel photo ou une page sans candidat vidéo ne
/// peut pas être lu en flux progressif.
pub(crate) fn plan_tiktok_page(
    source: &MediaSource,
    page: &TikTokPage,
    config: &MediaConfig,
) -> MediaResult<AcquirePlan> {
    if is_tiktok_music_url(&source.canonical_url) {
        return Err(unsupported(
            "les pages musique TikTok ne sont pas lues en flux progressif",
        ));
    }
    if page.should_build_carousel() {
        return Err(unsupported(
            "les carrousels TikTok ne sont pas lus en flux progressif",
        ));
    }
    let Some(first) = page.video_candidates.first() else {
        return Err(unsupported(
            "cette publication TikTok n'expose aucune vidéo lisible",
        ));
    };
    Ok(AcquirePlan::Http {
        url: first.url.clone(),
        headers: tiktok::media_headers(config, page, first),
    })
}

/// Planifie l'acquisition de la vidéo d'un payload de syndication X.
///
/// Seules les variantes MP4 sont retenues ; un tweet sans MP4 (HLS seul ou
/// photos) n'est pas lisible en flux progressif.
pub(crate) fn plan_tweet_payload(payload: &serde_json::Value) -> MediaResult<AcquirePlan> {
    let variants: Vec<twitter::VideoVariant> = twitter::tweet_video_variants(payload)
        .into_iter()
        .filter(|variant| variant.content_type.contains("mp4"))
        .collect();
    let Some(best) = twitter::pick_variant(&variants) else {
        return Err(unsupported(
            "ce tweet n'expose aucune vidéo MP4 lisible en flux progressif",
        ));
    };
    Ok(AcquirePlan::Http {
        url: best.url.clone(),
        headers: Vec::new(),
    })
}

/// Décide comment acquérir une source, sans télécharger son média.
///
/// YouTube part en deux pistes ; TikTok, X et un fichier direct passent par
/// HTTP ; une source inconnue connue de `yt-dlp` passe par un seul processus.
pub async fn plan_acquisition(
    source: &MediaSource,
    resolved: Option<&ResolvedMedia>,
    config: &MediaConfig,
) -> MediaResult<AcquirePlan> {
    match source.source_kind {
        SourceKind::YouTube => Ok(AcquirePlan::Split {
            url: source.canonical_url.clone(),
        }),
        SourceKind::TikTok => {
            if matches!(
                tiktok_post_kind(&source.canonical_url),
                Some(TikTokPostKind::Photo)
            ) {
                return Err(unsupported(
                    "les publications photo TikTok ne sont pas lues en flux progressif",
                ));
            }
            let page = tiktok::fetch_tiktok_page(config, &source.canonical_url).await?;
            plan_tiktok_page(source, &page, config)
        }
        SourceKind::Twitter => {
            let payload = match resolved.and_then(|resolved| resolved.syndication.clone()) {
                Some(value) => Some(value),
                None => match tweet_status_id(&source.canonical_url) {
                    Some(status_id) => twitter::fetch_syndication_payload(config, &status_id).await,
                    None => None,
                },
            };
            match payload {
                Some(payload) => plan_tweet_payload(&payload),
                None => Err(unsupported(
                    "ce tweet ne fournit aucune vidéo lisible en flux progressif",
                )),
            }
        }
        SourceKind::DirectMedia => {
            if kind_from_url(&source.canonical_url) == Some(MediaKind::Image) {
                return Err(unsupported(
                    "les images ne sont pas lues en flux progressif",
                ));
            }
            Ok(AcquirePlan::Http {
                url: source.canonical_url.clone(),
                headers: Vec::new(),
            })
        }
        SourceKind::Unknown => {
            if web::allows_ytdlp_fallback(&source.canonical_url) {
                Ok(AcquirePlan::YtdlpSingle {
                    url: source.canonical_url.clone(),
                })
            } else {
                Err(unsupported(
                    "cette source n'est pas prise en charge en flux progressif",
                ))
            }
        }
        SourceKind::Tenor | SourceKind::LocalFile | SourceKind::Gtts => Err(unsupported(
            "cette source n'est pas prise en charge en flux progressif",
        )),
    }
}

/// Fichiers en croissance produits par une acquisition.
pub struct Acquired {
    /// Piste principale : vidéo, ou seul flux de la source.
    pub main: GrowingFile,
    /// Piste audio séparée d'une acquisition YouTube.
    pub audio: Option<GrowingFile>,
}

/// Démarre l'acquisition décrite par `plan`.
///
/// Crée `dir` au besoin, puis rend la main dès que les processus sont lancés
/// ou que les en-têtes HTTP sont arrivés : la fonction n'attend pas la fin du
/// téléchargement.
pub async fn start_acquisition(
    plan: AcquirePlan,
    config: &MediaConfig,
    dir: &Path,
) -> MediaResult<Acquired> {
    tokio::fs::create_dir_all(dir).await.map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "création du dossier spool progressif",
            &error,
        )
    })?;
    match plan {
        AcquirePlan::Growing(file) => Ok(Acquired {
            main: file,
            audio: None,
        }),
        AcquirePlan::Http { url, headers } => {
            let header_pairs = header_pairs(&headers);
            let (response, _final_url) = http::send_guarded(
                &config.download,
                reqwest::Method::GET,
                &url,
                config.download.timeout,
                &header_pairs,
            )
            .await?;
            let status = response.status();
            if !status.is_success() {
                return Err(http::request_error_for_status(status.as_u16(), &url));
            }
            if let Some(declared) = declared_content_length(response.headers()) {
                if declared > config.download.max_size_bytes {
                    return Err(MediaError::new(
                        MediaErrorCode::FileTooLarge,
                        format!(
                            "le média déclaré dépasse la taille maximale autorisée ({declared} > {} octets)",
                            config.download.max_size_bytes
                        ),
                    ));
                }
            }
            let sequence = next_sequence();
            let (writer, file) = growing_file(spool_path(dir, sequence, "main"))?;
            tokio::spawn(pump(response, writer, config.download.max_size_bytes));
            Ok(Acquired {
                main: file,
                audio: None,
            })
        }
        AcquirePlan::YtdlpSingle { url } => {
            let sequence = next_sequence();
            let main = spawn_ytdlp_stream(config, &url, "b", dir, sequence, "main")?;
            Ok(Acquired { main, audio: None })
        }
        AcquirePlan::Split { url } => {
            let (video_format, audio_format) = split_formats(config);
            let sequence = next_sequence();
            let main = spawn_ytdlp_stream(config, &url, video_format, dir, sequence, "main")?;
            let audio = match spawn_ytdlp_stream(config, &url, audio_format, dir, sequence, "audio")
            {
                Ok(audio) => audio,
                Err(error) => {
                    main.abort();
                    return Err(error);
                }
            };
            Ok(Acquired {
                main,
                audio: Some(audio),
            })
        }
    }
}

/// Erreur d'une source qui ne peut pas être lue en flux progressif.
fn unsupported(message: &str) -> MediaError {
    MediaError::new(MediaErrorCode::UnsupportedSource, message)
}

/// Prochain numéro d'acquisition, unique pour la durée du processus.
fn next_sequence() -> u64 {
    ACQUISITION_SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

/// Chemin d'un spool d'acquisition (`acquire-<n>-<piste>`).
fn spool_path(dir: &Path, sequence: u64, track: &str) -> PathBuf {
    dir.join(format!("acquire-{sequence}-{track}"))
}

/// Longueur annoncée par le serveur, si elle est présente.
fn declared_content_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// Emprunte des en-têtes possédés pour les helpers HTTP.
fn header_pairs(headers: &[(String, String)]) -> Vec<(&str, &str)> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

/// Lance un `yt-dlp` qui écrit son stdout dans un nouveau spool.
fn spawn_ytdlp_stream(
    config: &MediaConfig,
    url: &str,
    format: &str,
    dir: &Path,
    sequence: u64,
    track: &str,
) -> MediaResult<GrowingFile> {
    let mut args = build_ytdlp_stream_args(config, url, format);
    add_source_cookie_args(&mut args, config, url, dir, &YtdlpOptions::default())?;
    let (writer, file) = growing_file(spool_path(dir, sequence, track))?;
    let program = config.tools.ytdlp.display().to_string();
    let mut child = match Command::new(&config.tools.ytdlp)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            file.abort();
            return Err(MediaError::new(
                MediaErrorCode::DownloadFailed,
                format!("impossible de lancer {program} : {error}"),
            ));
        }
    };
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        drop(child);
        file.abort();
        return Err(MediaError::new(
            MediaErrorCode::DownloadFailed,
            format!("sorties standard de {program} indisponibles"),
        ));
    };
    let supervisor = YtdlpSupervisor {
        program,
        child,
        stdout,
        stderr,
        writer,
        file: file.clone(),
        timeout: config.download.timeout,
        max_size_bytes: config.download.max_size_bytes,
    };
    tokio::spawn(supervise_ytdlp(supervisor));
    Ok(file)
}

/// État possédé par la tâche qui surveille un `yt-dlp` de bout en bout.
struct YtdlpSupervisor {
    program: String,
    child: Child,
    stdout: ChildStdout,
    stderr: ChildStderr,
    writer: GrowingWriter,
    file: GrowingFile,
    timeout: Duration,
    max_size_bytes: u64,
}

/// Issue de l'attente du processus dans [`supervise_ytdlp`].
enum WaitOutcome {
    /// Le processus a rendu son statut de sortie.
    Exited(std::io::Result<std::process::ExitStatus>),
    /// Le fichier s'est terminé avant le processus (abandon ou échec).
    Finished,
}

/// Surveille un `yt-dlp` : pompe son stdout, draine son stderr et décide de la
/// fin du spool après le statut de sortie.
async fn supervise_ytdlp(supervisor: YtdlpSupervisor) {
    let YtdlpSupervisor {
        program,
        mut child,
        stdout,
        stderr,
        writer,
        file,
        timeout,
        max_size_bytes,
    } = supervisor;

    let mut stdout_task = tokio::spawn(async move {
        let mut source = ChildStdoutSource { stdout };
        pump_chunks(&mut source, writer, max_size_bytes).await
    });
    let mut stderr_task = tokio::spawn(drain_stderr_tail(stderr));

    let waited = tokio::time::timeout(timeout, async {
        tokio::select! {
            status = child.wait() => WaitOutcome::Exited(status),
            _ = file.wait_finished() => WaitOutcome::Finished,
        }
    })
    .await;
    // Whatever happened, close the pipes so the two readers reach EOF.
    let _killed = child.kill().await;

    let stdout_result = (&mut stdout_task).await;
    let stderr_result = (&mut stderr_task).await;
    let (end, writer) = match stdout_result {
        Ok(result) => result,
        Err(_) => (PumpEnd::Failed, None),
    };
    let stderr_tail = stderr_result.unwrap_or_default();

    let Ok(outcome) = waited else {
        if let Some(writer) = writer {
            writer.fail(MediaError::new(
                MediaErrorCode::DownloadTimeout,
                format!(
                    "yt-dlp a dépassé le délai de {:.1} s",
                    timeout.as_secs_f64()
                ),
            ));
        }
        return;
    };
    match outcome {
        // Abandon volontaire, ou échec déjà enregistré par le pompage.
        WaitOutcome::Finished => {}
        WaitOutcome::Exited(Err(error)) => {
            if let Some(writer) = writer {
                writer.fail(MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("échec de l'exécution de {program} : {error}"),
                ));
            }
        }
        WaitOutcome::Exited(Ok(status)) => {
            if end == PumpEnd::Failed {
                return;
            }
            let Some(writer) = writer else {
                return;
            };
            if writer.is_aborted() {
                return;
            }
            let tail = stderr_tail.join("\n");
            match ytdlp_outcome(status.success(), writer.received(), &tail) {
                Ok(()) => writer.complete(),
                Err(error) => writer.fail(error),
            }
        }
    }
}

/// Décide de la fin d'un spool `yt-dlp` à partir du statut et des octets reçus.
fn ytdlp_outcome(exit_ok: bool, received: u64, stderr_tail: &str) -> Result<(), MediaError> {
    if !exit_ok {
        let detail = stderr_tail.trim();
        let message = if detail.is_empty() {
            "yt-dlp a échoué (code de sortie non nul)".to_string()
        } else {
            format!("yt-dlp a échoué : {detail}")
        };
        return Err(MediaError::with_raw(
            MediaErrorCode::DownloadFailed,
            message,
            detail,
        ));
    }
    if received == 0 {
        return Err(MediaError::new(
            MediaErrorCode::DownloadFailed,
            "yt-dlp n'a produit aucune donnée",
        ));
    }
    Ok(())
}

/// Source des blocs successifs d'un téléchargement.
///
/// La boucle de pompage est générique sur cette source pour être testable
/// sans réseau : une réponse HTTP réelle, la sortie d'un enfant et un flux de
/// test s'implémentent de la même façon.
pub(crate) trait ChunkSource {
    /// Rend le prochain bloc, ou `None` quand le flux est terminé.
    fn next_chunk(&mut self) -> impl Future<Output = MediaResult<Option<Vec<u8>>>> + Send;
}

impl ChunkSource for reqwest::Response {
    async fn next_chunk(&mut self) -> MediaResult<Option<Vec<u8>>> {
        match self.chunk().await {
            Ok(Some(chunk)) => Ok(Some(chunk.to_vec())),
            Ok(None) => Ok(None),
            Err(error) => Err(http::request_error(error)),
        }
    }
}

/// Sortie standard d'un `yt-dlp`, lue par blocs de [`STREAM_CHUNK_BYTES`].
struct ChildStdoutSource {
    stdout: ChildStdout,
}

impl ChunkSource for ChildStdoutSource {
    async fn next_chunk(&mut self) -> MediaResult<Option<Vec<u8>>> {
        let mut buffer = vec![0u8; STREAM_CHUNK_BYTES];
        match self.stdout.read(&mut buffer).await {
            Ok(0) => Ok(None),
            Ok(read) => {
                buffer.truncate(read);
                Ok(Some(buffer))
            }
            Err(error) => Err(MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "lecture de la sortie de yt-dlp",
                &error,
            )),
        }
    }
}

/// Fin du pompage d'un flux.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PumpEnd {
    /// Le flux a rendu tous ses blocs.
    Eof,
    /// Le lecteur a abandonné le fichier.
    Aborted,
    /// Une erreur a été enregistrée sur le fichier.
    Failed,
}

/// Recopie des blocs dans un fichier en croissance.
///
/// Rend le writer encore vivant à la fin du flux, pour que l'appelant décide
/// de [`GrowingWriter::complete`] ou de [`GrowingWriter::fail`] : un `yt-dlp`
/// ne termine son spool qu'après avoir vérifié son statut de sortie. En cas
/// d'échec, l'erreur est déjà enregistrée sur le fichier et le writer n'est
/// pas rendu.
pub(crate) async fn pump_chunks<C>(
    chunks: &mut C,
    mut writer: GrowingWriter,
    max_size_bytes: u64,
) -> (PumpEnd, Option<GrowingWriter>)
where
    C: ChunkSource + Send,
{
    loop {
        if writer.is_aborted() {
            return (PumpEnd::Aborted, None);
        }
        match chunks.next_chunk().await {
            Ok(Some(chunk)) => {
                if writer.is_aborted() {
                    return (PumpEnd::Aborted, None);
                }
                let next = writer
                    .received()
                    .saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
                if next > max_size_bytes {
                    writer.fail(MediaError::new(
                        MediaErrorCode::FileTooLarge,
                        "le média dépasse la taille maximale autorisée pendant le flux",
                    ));
                    return (PumpEnd::Failed, None);
                }
                if let Err(error) = writer.append(&chunk).await {
                    if writer.is_aborted() {
                        return (PumpEnd::Aborted, None);
                    }
                    tracing::debug!(%error, "écriture du spool progressif interrompue");
                    return (PumpEnd::Failed, None);
                }
            }
            Ok(None) => return (PumpEnd::Eof, Some(writer)),
            Err(error) => {
                writer.fail(error);
                return (PumpEnd::Failed, None);
            }
        }
    }
}

/// Recopie un flux HTTP dans un fichier en croissance et le termine en succès.
///
/// Chaque bloc est vidé (`flush`) avant que le nouveau compte d'octets ne soit
/// publié ([`GrowingWriter::append`]) : un lecteur qui voit les octets
/// disponibles peut alors ouvrir le spool et les lire, sans tomber sur une fin
/// de fichier prématurée.
pub(crate) async fn pump<C>(mut chunks: C, writer: GrowingWriter, max_size_bytes: u64)
where
    C: ChunkSource + Send,
{
    let (end, writer) = pump_chunks(&mut chunks, writer, max_size_bytes).await;
    if end == PumpEnd::Eof {
        if let Some(writer) = writer {
            writer.complete();
        }
    }
}

/// Draine `stderr` en ne gardant que les dernières lignes utiles.
///
/// La lecture ne s'arrête jamais sur un octet UTF-8 invalide : la ligne est
/// simplement rendue avec des caractères de remplacement.
async fn drain_stderr_tail(mut stderr: ChildStderr) -> Vec<String> {
    let mut lines: VecDeque<String> = VecDeque::with_capacity(STDERR_TAIL_LINES);
    let mut line = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                for &byte in &buffer[..read] {
                    if byte == b'\n' {
                        push_stderr_line(&mut lines, &line);
                        line.clear();
                    } else if line.len() < STDERR_LINE_MAX_BYTES {
                        line.push(byte);
                    }
                }
            }
            Err(_) => break,
        }
    }
    if !line.is_empty() {
        push_stderr_line(&mut lines, &line);
    }
    lines.into_iter().collect()
}

/// Ajoute une ligne à la fenêtre des dernières lignes de `stderr`.
fn push_stderr_line(lines: &mut VecDeque<String>, bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes)
        .trim_end_matches('\r')
        .to_string();
    if text.trim().is_empty() {
        return;
    }
    if lines.len() == STDERR_TAIL_LINES {
        lines.pop_front();
    }
    lines.push_back(text);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use lc_domain::MediaKind;
    use tempfile::TempDir;
    use tokio::io::AsyncWrite;
    use tokio::sync::oneshot;

    use super::*;
    use crate::config::{
        MediaConfig, DEFAULT_YTDLP_PROGRESSIVE_AUDIO_FORMAT, DEFAULT_YTDLP_PROGRESSIVE_VIDEO_FORMAT,
    };
    use crate::growing::testing::{growing_file_with_sink, DeferredSpoolWriter};
    use crate::resolve::tiktok::{MediaCandidate, TikTokPage};
    use crate::source::{classify_source, MediaSource, SourceKind};

    fn candidate(url: &str) -> MediaCandidate {
        MediaCandidate {
            url: url.to_string(),
            kind: MediaKind::Video,
            mime: Some("video/mp4".to_string()),
            codec: Some("h264".to_string()),
            height: Some(720),
            session_cookies: vec![("tt_chain_token".to_string(), "abc".to_string())],
        }
    }

    #[tokio::test]
    async fn youtube_is_acquired_as_two_tracks() {
        let config = MediaConfig::default();
        let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let source = MediaSource::from_canonical("x", url);

        match plan_acquisition(&source, None, &config)
            .await
            .expect("plan YouTube")
        {
            AcquirePlan::Split { url: planned } => assert_eq!(planned, url),
            _ => panic!("une vidéo YouTube doit être acquise en deux pistes"),
        }

        let (video, audio) = split_formats(&config);
        assert_eq!(video, DEFAULT_YTDLP_PROGRESSIVE_VIDEO_FORMAT);
        assert_eq!(audio, DEFAULT_YTDLP_PROGRESSIVE_AUDIO_FORMAT);

        let video_args = build_ytdlp_stream_args(&config, url, video);
        assert!(
            video_args
                .windows(2)
                .any(|pair| pair[0] == "--format" && pair[1] == video),
            "piste vidéo : {video_args:?}"
        );
        let audio_args = build_ytdlp_stream_args(&config, url, audio);
        assert!(
            audio_args
                .windows(2)
                .any(|pair| pair[0] == "--format" && pair[1] == audio),
            "piste audio : {audio_args:?}"
        );
    }

    #[tokio::test]
    async fn direct_media_is_fetched_over_http() {
        let config = MediaConfig::default();
        let url = "https://cdn.example.com/clip.mp4";
        let source = MediaSource::from_canonical("x", url);
        assert_eq!(source.source_kind, SourceKind::DirectMedia);
        assert_eq!(classify_source(url), SourceKind::DirectMedia);

        match plan_acquisition(&source, None, &config)
            .await
            .expect("plan média direct")
        {
            AcquirePlan::Http {
                url: planned,
                headers,
            } => {
                assert_eq!(planned, url);
                assert!(headers.is_empty());
            }
            _ => panic!("un média direct doit être téléchargé en HTTP"),
        }
    }

    #[tokio::test]
    async fn image_media_is_not_progressive() {
        let config = MediaConfig::default();
        let source = MediaSource::from_canonical("x", "https://cdn.example.com/cat.jpg");
        match plan_acquisition(&source, None, &config).await {
            Err(error) => assert!(error.is(MediaErrorCode::UnsupportedSource)),
            Ok(_) => panic!("une image ne doit pas être lue en flux progressif"),
        }
    }

    #[tokio::test]
    async fn unknown_sources_only_use_the_ytdlp_fallback() {
        let config = MediaConfig::default();
        let fallback = MediaSource {
            source_kind: SourceKind::Unknown,
            ..MediaSource::from_canonical("x", "https://vimeo.com/76979871")
        };
        match plan_acquisition(&fallback, None, &config)
            .await
            .expect("repli yt-dlp")
        {
            AcquirePlan::YtdlpSingle { url } => assert_eq!(url, "https://vimeo.com/76979871"),
            _ => panic!("une source inconnue connue de yt-dlp passe par un processus"),
        }
        let refused = MediaSource {
            source_kind: SourceKind::Unknown,
            ..MediaSource::from_canonical("x", "https://example.com/article")
        };
        match plan_acquisition(&refused, None, &config).await {
            Err(error) => assert!(error.is(MediaErrorCode::UnsupportedSource)),
            Ok(_) => panic!("une source inconnue sans repli doit être refusée"),
        }
    }

    #[tokio::test]
    async fn tiktok_video_uses_the_first_candidate_and_its_headers() {
        let config = MediaConfig::default();
        let url = "https://www.tiktok.com/@_/video/7311111111111111111";
        let source = MediaSource::from_canonical("x", url);
        let first = candidate("https://cdn.tiktok.test/first.mp4");
        let second = candidate("https://cdn.tiktok.test/second.mp4");
        let page = TikTokPage {
            item_id: Some("7311111111111111111".to_string()),
            canonical_url: Some(url.to_string()),
            title: Some("clip".to_string()),
            author: Some("auteur".to_string()),
            video_candidates: vec![first.clone(), second],
            photo_slides: Vec::new(),
            audio_candidates: Vec::new(),
            cover: None,
            auth_required: false,
        };

        match plan_tiktok_page(&source, &page, &config).expect("plan TikTok") {
            AcquirePlan::Http {
                url: planned,
                headers,
            } => {
                assert_eq!(planned, first.url);
                assert_eq!(
                    headers,
                    crate::resolve::tiktok::media_headers(&config, &page, &first)
                );
            }
            _ => panic!("une vidéo TikTok doit être téléchargée en HTTP"),
        }
    }

    #[test]
    fn a_tweet_without_video_is_not_progressive() {
        let photos = serde_json::json!({
            "mediaDetails": [
                {
                    "type": "photo",
                    "media_url_https": "https://pbs.twimg.com/media/photo.jpg"
                }
            ]
        });
        match plan_tweet_payload(&photos) {
            Err(error) => assert!(error.is(MediaErrorCode::UnsupportedSource)),
            Ok(_) => panic!("un tweet sans vidéo ne doit pas être progressif"),
        }

        let payload = serde_json::json!({
            "mediaDetails": [
                {
                    "type": "video",
                    "video_info": {
                        "variants": [
                            {
                                "url": "https://video.twimg.com/low.mp4",
                                "content_type": "video/mp4",
                                "bitrate": 100
                            },
                            {
                                "url": "https://video.twimg.com/high.mp4",
                                "content_type": "video/mp4",
                                "bitrate": 900
                            },
                            {
                                "url": "https://video.twimg.com/master.m3u8",
                                "content_type": "application/x-mpegURL"
                            }
                        ]
                    }
                }
            ]
        });
        match plan_tweet_payload(&payload).expect("plan tweet vidéo") {
            AcquirePlan::Http { url, headers } => {
                assert_eq!(url, "https://video.twimg.com/high.mp4");
                assert!(headers.is_empty());
            }
            _ => panic!("une vidéo de tweet doit être téléchargée en HTTP"),
        }
    }

    #[test]
    fn stream_args_write_to_stdout_after_the_terminator() {
        let config = MediaConfig::default();
        let url = "https://youtu.be/abc";
        let args = build_ytdlp_stream_args(&config, url, "video-format");
        let length = args.len();
        let tail: Vec<&str> = args[length - 4..].iter().map(String::as_str).collect();
        assert_eq!(tail, vec!["-o", "-", "--", url]);
        assert!(!args
            .iter()
            .any(|argument| argument == "--merge-output-format"));
        assert!(!args.iter().any(|argument| argument == "--print"));
    }

    #[tokio::test]
    async fn http_pump_appends_every_chunk_and_completes() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (writer, file) =
            growing_file(dir.path().join("http.bin")).expect("fichier en croissance");
        tokio::spawn(pump(Chunks::new(&[b"hello", b" ", b"world"]), writer, 1024))
            .await
            .expect("tâche de pompage");

        assert_eq!(file.wait_finished().await.expect("fin du flux"), 11);
        assert_eq!(
            file.read_at(0, 11).await.expect("contenu du spool"),
            b"hello world"
        );
    }

    #[tokio::test]
    async fn http_pump_fails_past_the_size_cap() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (writer, file) =
            growing_file(dir.path().join("http.bin")).expect("fichier en croissance");
        tokio::spawn(pump(Chunks::new(&[b"abcd", b"efgh"]), writer, 6))
            .await
            .expect("tâche de pompage");

        assert_eq!(file.received(), 4);
        assert_eq!(
            file.read_at(0, 4).await.expect("octets déjà reçus"),
            b"abcd"
        );
        let error = file.wait_finished().await.expect_err("taille dépassée");
        assert!(error.is(MediaErrorCode::FileTooLarge));
    }

    #[test]
    fn ytdlp_end_rule() {
        assert!(ytdlp_outcome(true, 10, "").is_ok());
        let empty = ytdlp_outcome(true, 0, "").expect_err("aucune donnée");
        assert!(empty.is(MediaErrorCode::DownloadFailed));
        let failed = ytdlp_outcome(false, 10, "ERROR: boom").expect_err("échec");
        assert!(failed.is(MediaErrorCode::DownloadFailed));
        assert!(failed.message().contains("ERROR: boom"));
    }

    #[tokio::test]
    async fn an_existing_growing_file_is_returned_as_is() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (writer, file) = growing_file(dir.path().join("already.bin")).expect("fichier");
        let acquired = start_acquisition(
            AcquirePlan::Growing(file.clone()),
            &MediaConfig::default(),
            dir.path(),
        )
        .await
        .expect("plan Growing");
        assert_eq!(acquired.main.path(), file.path());
        assert!(acquired.audio.is_none());
        writer.complete();
    }

    #[tokio::test]
    async fn a_missing_ytdlp_binary_cleans_up_its_spool() {
        let dir = TempDir::new().expect("dossier temporaire");
        let mut config = MediaConfig::default();
        config.tools.ytdlp = std::path::PathBuf::from("lc-media-ytdlp-qui-nexiste-pas");
        let error = match start_acquisition(
            AcquirePlan::YtdlpSingle {
                url: "https://vimeo.com/76979871".to_string(),
            },
            &config,
            dir.path(),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("le binaire yt-dlp est absent"),
        };
        assert!(error.is(MediaErrorCode::DownloadFailed));
        let remaining: Vec<_> = std::fs::read_dir(dir.path())
            .expect("dossier lisible")
            .collect();
        assert!(remaining.is_empty(), "le spool doit être supprimé");
    }

    /// `pump` vide chaque bloc avant de publier son compte d'octets.
    #[tokio::test]
    async fn http_pump_flushes_each_chunk_before_publishing_it() {
        let dir = TempDir::new().expect("dossier temporaire");
        let spool = dir.path().join("pump.bin");
        let (writer, file) = growing_file_with_sink(spool.clone(), DeferredSpoolWriter::new(spool));
        let pump_task = tokio::spawn(pump(
            Chunks::new(&[b"abcd", b"efgh", b"ijkl"]),
            writer,
            1024,
        ));
        let reader = {
            let file = file.clone();
            tokio::spawn(async move {
                let expected: [&[u8]; 3] = [b"abcd", b"efgh", b"ijkl"];
                let mut offset = 0usize;
                for chunk in expected {
                    let bytes = file
                        .read_at(u64::try_from(offset).expect("offset"), chunk.len())
                        .await
                        .expect("lecture d'un bloc publié");
                    assert_eq!(bytes, chunk, "octets du bloc à l'offset {offset}");
                    offset = offset.saturating_add(chunk.len());
                }
            })
        };

        tokio::time::timeout(Duration::from_secs(5), pump_task)
            .await
            .expect("fin du pompage")
            .expect("tâche de pompage");
        tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("fin du lecteur")
            .expect("tâche de lecture");
        assert_eq!(file.wait_finished().await.expect("fin du flux"), 12);
    }

    /// Une erreur de source est rendue par la fin du fichier et par les
    /// lecteurs en attente.
    #[tokio::test]
    async fn http_pump_reports_a_source_error_to_finish_and_waiting_readers() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (writer, file) =
            growing_file(dir.path().join("pump.bin")).expect("fichier en croissance");
        let reader = {
            let file = file.clone();
            tokio::spawn(async move { file.read_at(3, 2).await })
        };
        let pump_task = tokio::spawn(pump(
            ChunksThenError::new(
                &[b"abc"],
                MediaError::new(MediaErrorCode::DownloadFailed, "réseau interrompu"),
            ),
            writer,
            1024,
        ));

        tokio::time::timeout(Duration::from_secs(5), pump_task)
            .await
            .expect("fin du pompage")
            .expect("tâche de pompage");
        let reader_error = tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("réveil du lecteur")
            .expect("tâche de lecture")
            .expect_err("échec attendu par le lecteur");
        assert!(reader_error.message().contains("réseau interrompu"));

        assert_eq!(file.read_at(0, 3).await.expect("octets reçus"), b"abc");
        let error = file.wait_finished().await.expect_err("échec du flux");
        assert!(error.is(MediaErrorCode::DownloadFailed));
        assert!(error.message().contains("réseau interrompu"));
        let failure = file.failure().expect("échec conservé");
        assert!(failure.message().contains("réseau interrompu"));
    }

    /// Une écriture de spool en échec est un échec du flux : la fin du fichier
    /// le rend et `failure()` le conserve, même sans abandon ni erreur de
    /// source.
    #[tokio::test]
    async fn http_pump_records_a_write_error_as_the_stream_failure() {
        let dir = TempDir::new().expect("dossier temporaire");
        let spool = dir.path().join("pump.bin");
        let (writer, file) = growing_file_with_sink(spool, FailingWriter);
        let pump_task = tokio::spawn(pump(Chunks::new(&[b"abcd"]), writer, 1024));

        tokio::time::timeout(Duration::from_secs(5), pump_task)
            .await
            .expect("fin du pompage")
            .expect("tâche de pompage");

        let error = file.wait_finished().await.expect_err("écriture en échec");
        assert!(error.is(MediaErrorCode::DownloadFailed));
        assert!(error
            .message()
            .contains("écriture du fichier spool progressif"));
        let failure = file.failure().expect("échec conservé");
        assert!(failure
            .message()
            .contains("écriture du fichier spool progressif"));
        assert_eq!(file.received(), 0);
    }

    /// Un abandon arrête le pompage à la fin du bloc en cours et réveille les
    /// lecteurs avec un fichier vide.
    #[tokio::test]
    async fn http_pump_stops_when_the_file_is_aborted() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (writer, file) =
            growing_file(dir.path().join("pump.bin")).expect("fichier en croissance");
        let (release, released) = oneshot::channel();
        let pump_task = tokio::spawn(pump(
            GatedChunks {
                first: Some(b"abcd".to_vec()),
                release: released,
            },
            writer,
            1024,
        ));

        tokio::time::timeout(Duration::from_secs(5), file.wait_for(4))
            .await
            .expect("premier bloc publié")
            .expect("progression du pompage");
        let reader = {
            let file = file.clone();
            tokio::spawn(async move { file.read_at(8, 2).await })
        };
        file.abort();
        let bytes = tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("réveil du lecteur")
            .expect("tâche de lecture")
            .expect("lecture après abandon");
        assert!(bytes.is_empty());

        let _sent = release.send(());
        tokio::time::timeout(Duration::from_secs(5), pump_task)
            .await
            .expect("arrêt du pompage")
            .expect("tâche de pompage");
        assert_eq!(file.received(), 4);
        let error = file.wait_finished().await.expect_err("flux interrompu");
        assert!(error.message().contains("flux progressif interrompu"));
    }

    /// Écrivain dont chaque écriture échoue, comme un spool disque plein.
    struct FailingWriter;

    impl AsyncWrite for FailingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            _bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Err(std::io::Error::other("disque plein")))
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Source de test qui rend des blocs puis la fin du flux.
    struct Chunks {
        chunks: std::vec::IntoIter<Vec<u8>>,
    }

    impl Chunks {
        fn new(chunks: &[&[u8]]) -> Self {
            Self {
                chunks: chunks
                    .iter()
                    .map(|chunk| chunk.to_vec())
                    .collect::<Vec<_>>()
                    .into_iter(),
            }
        }
    }

    impl ChunkSource for Chunks {
        async fn next_chunk(&mut self) -> MediaResult<Option<Vec<u8>>> {
            Ok(self.chunks.next())
        }
    }

    /// Source de test qui rend des blocs puis une erreur de flux.
    struct ChunksThenError {
        chunks: std::vec::IntoIter<Vec<u8>>,
        error: Option<MediaError>,
    }

    impl ChunksThenError {
        fn new(chunks: &[&[u8]], error: MediaError) -> Self {
            Self {
                chunks: chunks
                    .iter()
                    .map(|chunk| chunk.to_vec())
                    .collect::<Vec<_>>()
                    .into_iter(),
                error: Some(error),
            }
        }
    }

    impl ChunkSource for ChunksThenError {
        async fn next_chunk(&mut self) -> MediaResult<Option<Vec<u8>>> {
            if let Some(chunk) = self.chunks.next() {
                return Ok(Some(chunk));
            }
            match self.error.take() {
                Some(error) => Err(error),
                None => Ok(None),
            }
        }
    }

    /// Source de test qui attend une autorisation après son premier bloc.
    struct GatedChunks {
        first: Option<Vec<u8>>,
        release: oneshot::Receiver<()>,
    }

    impl ChunkSource for GatedChunks {
        async fn next_chunk(&mut self) -> MediaResult<Option<Vec<u8>>> {
            if let Some(chunk) = self.first.take() {
                return Ok(Some(chunk));
            }
            let _released = (&mut self.release).await;
            Ok(Some(b"plus tard".to_vec()))
        }
    }
}
