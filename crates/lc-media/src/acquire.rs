//! Acquisition d'une source dans des fichiers en croissance.
//!
//! The progressive play feature reads a media while it is still being
//! downloaded. This module only acquires the source bytes: it plans how a
//! source is fetched (HTTP, one `yt-dlp` stream, or two `yt-dlp` streams for a
//! YouTube video and its audio) and fills [`GrowingFile`] spools that readers
//! can consume before the download ends. Handing those files to ffmpeg is a
//! later step; nothing here transcodes or probes.

use std::any::Any;
use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lc_domain::MediaKind;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::card_overlay::ProgressiveCard;
use crate::config::MediaConfig;
use crate::download::{
    add_source_cookie_args_named, prepare_tweet_card_content, ytdlp_common_args, YtdlpOptions,
};
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::growing::{growing_file, GrowingFile, GrowingWriter};
use crate::http;
use crate::resolve::tiktok::{self, TikTokPage};
use crate::resolve::twitter::{self, VideoVariant};
use crate::source::{
    is_tiktok_music_url, kind_from_url, tiktok_comment_id, tiktok_post_kind, tweet_status_id,
    MediaSource, SourceKind, TikTokPostKind,
};
use crate::tiktok_comment::prepare_comment_card;
use crate::tweet_card::CardVideoTarget;
use crate::web;

/// Taille d'un bloc lu dans la sortie d'un processus `yt-dlp`.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Nombre de dernières lignes de `stderr` conservées pour un échec.
const STDERR_TAIL_LINES: usize = 8;

/// Longueur maximale d'une ligne de `stderr` conservée en mémoire.
const STDERR_LINE_MAX_BYTES: usize = 8 * 1024;

/// Délai accordé aux lecteurs de sortie après l'arrêt du processus.
const READER_GRACE: Duration = Duration::from_secs(5);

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
    /// A growing file of the caller, such as an upload.
    Borrowed(BorrowedFile),
}

/// What a progressive stream acquires, and the card it shows the video in.
pub struct SourcePlan {
    /// How the media is acquired.
    pub acquire: AcquirePlan,
    /// Card laid over the video: a tweet, or a shared TikTok comment.
    pub card: Option<ProgressiveCard>,
}

impl From<AcquirePlan> for SourcePlan {
    fn from(acquire: AcquirePlan) -> Self {
        Self {
            acquire,
            card: None,
        }
    }
}

/// What keeps a borrowed file readable, dropped with its last reader.
pub type FileOwner = Arc<dyn Any + Send + Sync>;

/// A growing file that belongs to the caller: it is read, but never stopped nor
/// removed.
#[derive(Clone)]
pub struct BorrowedFile {
    /// File to read.
    pub file: GrowingFile,
    /// Kept as long as something may still read the file.
    pub owner: FileOwner,
}

impl BorrowedFile {
    /// The file, once received whole: a conversion that failed can start again
    /// from it. `None` while it grows, or after it failed.
    #[must_use]
    pub fn whole(&self) -> Option<BorrowedFile> {
        let received = self.file.is_finished() && self.file.failure().is_none();
        received.then(|| self.clone())
    }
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

/// Refuses, before its page is read, a TikTok link that is not streamed: a
/// music page has no video stream and a photo post is a carousel.
pub(crate) fn refuse_tiktok_before_fetch(url: &str) -> MediaResult<()> {
    if is_tiktok_music_url(url) {
        return Err(unsupported(
            "les pages musique TikTok ne sont pas lues en flux progressif",
        ));
    }
    if matches!(tiktok_post_kind(url), Some(TikTokPostKind::Photo)) {
        return Err(unsupported(
            "les publications photo TikTok ne sont pas lues en flux progressif",
        ));
    }
    Ok(())
}

/// The video a stream can show in a tweet card, and the slot it fills.
///
/// A tweet without video is a still card, and a tweet whose quoted tweet has a
/// video of its own needs both videos at once: the full download renders them.
pub(crate) fn tweet_card_video(
    payload: &serde_json::Value,
) -> MediaResult<(CardVideoTarget, String)> {
    let own = twitter::tweet_video_variants(payload);
    let quoted = twitter::quoted_tweet_video_variants(payload);
    match (own.is_empty(), quoted.is_empty()) {
        (false, true) => best_mp4(&own).map(|url| (CardVideoTarget::Parent, url)),
        (true, false) => best_mp4(&quoted).map(|url| (CardVideoTarget::Quoted, url)),
        (true, true) => Err(unsupported(
            "un tweet sans vidéo est une carte fixe, rendue par le téléchargement complet",
        )),
        (false, false) => Err(unsupported(
            "un tweet et sa citation portant chacun une vidéo sont assemblés par le \
             téléchargement complet",
        )),
    }
}

/// URL of the best MP4 variant: an HLS playlist cannot be spooled as a file.
fn best_mp4(variants: &[VideoVariant]) -> MediaResult<String> {
    let mp4: Vec<VideoVariant> = variants
        .iter()
        .filter(|variant| variant.content_type.contains("mp4"))
        .cloned()
        .collect();
    twitter::pick_variant(&mp4)
        .map(|best| best.url.clone())
        .ok_or_else(|| unsupported("cette vidéo de tweet n'a aucune variante MP4"))
}

/// Plans a tweet from its syndication payload: its video, shown in its card.
pub(crate) async fn plan_tweet(
    payload: &serde_json::Value,
    config: &MediaConfig,
) -> MediaResult<SourcePlan> {
    let (target, url) = tweet_card_video(payload)?;
    let scratch = scratch_dir()?;
    let content = prepare_tweet_card_content(payload, config, scratch.path()).await;
    Ok(SourcePlan {
        acquire: AcquirePlan::Http {
            url,
            headers: Vec::new(),
        },
        card: Some(ProgressiveCard::Tweet {
            content: Box::new(content),
            target,
        }),
    })
}

/// Card of a shared TikTok comment; `None` when the comment cannot be found,
/// and the video then plays alone, as the full download does.
async fn tiktok_comment_card(
    source: &MediaSource,
    comment_id: &str,
    config: &MediaConfig,
) -> Option<ProgressiveCard> {
    let prepared = match scratch_dir() {
        Ok(scratch) => prepare_comment_card(source, comment_id, config, scratch.path()).await,
        Err(error) => Err(error),
    };
    match prepared {
        Ok(card) => Some(ProgressiveCard::TikTokComment { card }),
        Err(error) => {
            tracing::warn!(
                %comment_id,
                "carte du commentaire TikTok indisponible, repli sur la vidéo : {error}"
            );
            None
        }
    }
}

/// Directory where the pictures of a card are converted, removed when dropped.
fn scratch_dir() -> MediaResult<tempfile::TempDir> {
    tempfile::TempDir::new().map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "dossier des images de la carte",
            &error,
        )
    })
}

/// Décide comment acquérir une source, sans télécharger son média.
///
/// YouTube part en deux pistes ; TikTok, la vidéo d'un tweet et un fichier
/// direct passent par HTTP ; une source inconnue connue de `yt-dlp` passe par
/// un seul processus. A tweet and a shared TikTok comment are shown in their
/// card, prepared here (text, author, pictures) and laid over the video by the
/// stream.
pub async fn plan_acquisition(
    source: &MediaSource,
    config: &MediaConfig,
) -> MediaResult<SourcePlan> {
    let acquire = match source.source_kind {
        SourceKind::YouTube => AcquirePlan::Split {
            url: source.canonical_url.clone(),
        },
        SourceKind::TikTok => {
            // Decided from the URL alone: the page fetch would run for nothing.
            refuse_tiktok_before_fetch(&source.canonical_url)?;
            let page = tiktok::fetch_tiktok_page(config, &source.canonical_url).await?;
            let acquire = plan_tiktok_page(source, &page, config)?;
            let card = match tiktok_comment_id(&source.canonical_url) {
                Some(comment_id) => tiktok_comment_card(source, &comment_id, config).await,
                None => None,
            };
            return Ok(SourcePlan { acquire, card });
        }
        SourceKind::Twitter => {
            let Some(status_id) = tweet_status_id(&source.canonical_url) else {
                return Err(unsupported("ce lien X ne désigne aucun tweet"));
            };
            let Some(payload) = twitter::fetch_syndication_payload(config, &status_id).await else {
                return Err(unsupported(
                    "ce tweet est illisible avant son téléchargement",
                ));
            };
            return plan_tweet(&payload, config).await;
        }
        SourceKind::DirectMedia => {
            // A page host known to yt-dlp is a page, not a media URL: spooling
            // its HTML as if it were the video would poison the file.
            if web::allows_ytdlp_fallback(&source.canonical_url) {
                AcquirePlan::YtdlpSingle {
                    url: source.canonical_url.clone(),
                }
            } else if matches!(
                kind_from_url(&source.canonical_url),
                Some(MediaKind::Video | MediaKind::Audio)
            ) && !url_path_ends_with_m3u8(&source.canonical_url)
            {
                AcquirePlan::Http {
                    url: source.canonical_url.clone(),
                    headers: Vec::new(),
                }
            } else {
                return Err(unsupported(
                    "cette source n'est pas un fichier lisible en flux progressif",
                ));
            }
        }
        SourceKind::Unknown | SourceKind::Tenor | SourceKind::LocalFile | SourceKind::Gtts => {
            return Err(unsupported(
                "cette source n'est pas prise en charge en flux progressif",
            ));
        }
    };
    Ok(acquire.into())
}

/// Fichiers en croissance produits par une acquisition.
#[derive(Clone)]
pub struct Acquired {
    /// Piste principale : vidéo, ou seul flux de la source.
    pub main: GrowingFile,
    /// Piste audio séparée d'une acquisition YouTube.
    pub audio: Option<GrowingFile>,
    /// Owner of a borrowed main file; `None` when the acquisition owns its files.
    pub owner: Option<FileOwner>,
}

impl Acquired {
    /// Stops the acquisition and removes its files.
    ///
    /// A borrowed file is left as it is: its caller still needs it.
    pub fn abort(&self) {
        if self.owner.is_some() {
            return;
        }
        self.main.abort();
        if let Some(audio) = &self.audio {
            audio.abort();
        }
    }

    /// The borrowed main file, once received whole (see [`BorrowedFile::whole`]).
    /// `None` for files the acquisition owns: they go with it.
    #[must_use]
    pub fn whole_borrowed(&self) -> Option<BorrowedFile> {
        let owner = Arc::clone(self.owner.as_ref()?);
        BorrowedFile {
            file: self.main.clone(),
            owner,
        }
        .whole()
    }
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
        AcquirePlan::Borrowed(BorrowedFile { file, owner }) => Ok(Acquired {
            main: file,
            audio: None,
            owner: Some(owner),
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
            let main = spool_response(response, &url, config.download.max_size_bytes, dir)?;
            Ok(Acquired {
                main,
                audio: None,
                owner: None,
            })
        }
        AcquirePlan::YtdlpSingle { url } => {
            // `b` asks for one best file. A site that only exposes split
            // video/audio formats fails here with DownloadFailed; the caller
            // then falls back to the regular yt-dlp download.
            let sequence = next_sequence();
            let main = spawn_ytdlp_stream(config, &url, "b", dir, sequence, "main")?;
            Ok(Acquired {
                main,
                audio: None,
                owner: None,
            })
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
                owner: None,
            })
        }
    }
}

/// Spools the body of a response, once its headers describe a media that fits.
fn spool_response(
    response: reqwest::Response,
    url: &str,
    max_size_bytes: u64,
    dir: &Path,
) -> MediaResult<GrowingFile> {
    let status = response.status();
    if !status.is_success() {
        return Err(http::request_error_for_status(status.as_u16(), url));
    }
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if !http_content_type_is_media(&content_type) {
        return Err(MediaError::new(
            MediaErrorCode::UnsupportedSource,
            format!(
                "la source a répondu un contenu qui n'est pas un média (content-type « {content_type} »)"
            ),
        ));
    }
    if let Some(declared) = declared_content_length(response.headers()) {
        if declared > max_size_bytes {
            return Err(MediaError::new(
                MediaErrorCode::FileTooLarge,
                format!(
                    "le média déclaré dépasse la taille maximale autorisée ({declared} > {max_size_bytes} octets)"
                ),
            ));
        }
    }
    let (writer, file) = growing_file(spool_path(dir, next_sequence(), "main"))?;
    tokio::spawn(pump(response, writer, max_size_bytes));
    Ok(file)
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

/// Private directory of one `yt-dlp` process (`acquire-<n>-<track>-work`).
///
/// The stale spool cleanup removes the `acquire-` prefix: a directory left by a
/// crash, with the cookies it holds, does not outlive the next start.
fn work_path(dir: &Path, sequence: u64, track: &str) -> PathBuf {
    dir.join(format!("acquire-{sequence}-{track}-work"))
}

/// `true` si le chemin de l'URL se termine par `.m3u8` (insensible à la casse).
fn url_path_ends_with_m3u8(url: &str) -> bool {
    url::Url::parse(url.trim())
        .ok()
        .is_some_and(|parsed| parsed.path().to_ascii_lowercase().ends_with(".m3u8"))
}

/// `true` si un `Content-Type` peut être un fichier média lisible.
///
/// Un `text/*` est une page (HTML, JSON, …) et un type `mpegurl` est un
/// manifeste HLS : ni l'un ni l'autre n'est un fichier à spooler. Un type
/// absent est accepté : de nombreux CDN ne l'annoncent pas.
fn http_content_type_is_media(content_type: &str) -> bool {
    let lowered = content_type.to_ascii_lowercase();
    !lowered.starts_with("text/") && !lowered.contains("mpegurl")
}

/// Longueur annoncée par le serveur, si elle est présente.
pub(crate) fn declared_content_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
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
    // Writing to its standard output, `yt-dlp` still keeps its fragments in its
    // current directory, under names that do not depend on the media: two
    // processes in one directory would mix them up. The cookies live there too.
    let work = WorkDir::create(&work_path(dir, sequence, track))?;
    add_source_cookie_args_named(
        &mut args,
        config,
        url,
        &work.path.join("cookies.txt"),
        &YtdlpOptions::default(),
    )?;
    let (writer, file) = growing_file(spool_path(dir, sequence, track))?;
    let program = config.tools.ytdlp.display().to_string();
    let mut child = match ytdlp_command(&config.tools.ytdlp, &args, &work.path).spawn() {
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
        work,
    };
    tokio::spawn(supervise_ytdlp(supervisor));
    Ok(file)
}

/// Command of a `yt-dlp` that runs in its own directory `work`.
fn ytdlp_command(program: &Path, args: &[String], work: &Path) -> Command {
    // A bare name is searched in `PATH`; a path is relative to the server.
    let program = match program.components().count() {
        1 => program.to_path_buf(),
        _ => std::path::absolute(program).unwrap_or_else(|_| program.to_path_buf()),
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(work)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Tries left to a work directory whose removal failed, and the pause before
/// each.
const WORK_DIR_REMOVALS: u32 = 10;
const WORK_DIR_REMOVAL_PAUSE: Duration = Duration::from_millis(500);

/// Private directory of a `yt-dlp` process, removed when its supervision ends.
///
/// Owned by the supervision task, it disappears on every exit: success,
/// failure, abort and timeout. The processes a killed `yt-dlp` had started can
/// write there a little longer: a failed removal is tried again, then left to
/// the cleanup of the next start.
#[derive(Debug)]
struct WorkDir {
    /// Absolute path: the process runs in this directory.
    path: PathBuf,
}

impl WorkDir {
    fn create(path: &Path) -> MediaResult<Self> {
        std::path::absolute(path)
            .and_then(|path| {
                std::fs::create_dir(&path)?;
                Ok(Self { path })
            })
            .map_err(|error| {
                MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "création du dossier de travail yt-dlp",
                    &error,
                )
            })
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if !remove_work_dir(&self.path) {
            let path = self.path.clone();
            // Apart: the supervision runs on a thread that must not sleep. No
            // thread left is no reason to panic here.
            let _detached = std::thread::Builder::new()
                .spawn(move || remove_work_dir_later(&path))
                .inspect_err(|error| {
                    tracing::warn!(%error, "dossier de travail yt-dlp non supprimé");
                });
        }
    }
}

/// Removes the work directory of an ended `yt-dlp`; returns whether it is gone.
fn remove_work_dir(path: &Path) -> bool {
    match std::fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Tries again to remove the work directory of an ended `yt-dlp`.
fn remove_work_dir_later(path: &Path) {
    for _ in 0..WORK_DIR_REMOVALS {
        std::thread::sleep(WORK_DIR_REMOVAL_PAUSE);
        if remove_work_dir(path) {
            return;
        }
    }
    tracing::warn!(path = %path.display(), "dossier de travail yt-dlp non supprimé");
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
    /// Directory of this process, removed when the supervision ends.
    work: WorkDir,
}

/// Surveille un `yt-dlp` : pompe sa sortie, draine son erreur et décide de la
/// fin du spool.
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
        work,
    } = supervisor;
    // `wait` owns the child and polls it; the kill signal lets the supervisor
    // stop a process whose pipes are inherited by a grandchild (ffmpeg).
    let (kill_sender, kill_receiver) = oneshot::channel();
    let wait = async move {
        let mut kill_receiver = kill_receiver;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status.success()),
                Ok(None) => {}
                Err(error) => return Err(error),
            }
            tokio::select! {
                _ = &mut kill_receiver => {
                    let _killed = child.kill().await;
                    return Ok(false);
                }
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
    };
    let kill = move || {
        let _ = kill_sender.send(());
    };
    supervise_streams(
        stdout,
        stderr,
        wait,
        kill,
        writer,
        file,
        timeout,
        max_size_bytes,
        program,
        READER_GRACE,
        Some(work),
    )
    .await;
}

/// Supervise un flux de processus générique.
///
/// `wait` rend `true` quand le processus a réussi. `kill` est appelé une fois,
/// quand le processus doit être arrêté (timeout, abandon, ou fin normale). Les
/// lecteurs restent bornés par `reader_grace` : un petit-fils qui garde les
/// tuyaux ouverts ne peut pas bloquer la surveillance, et le fichier est
/// toujours terminé au retour. `_work` est le dossier propre au processus : il
/// est supprimé à la sortie, quel qu'en soit le chemin.
#[allow(clippy::too_many_arguments)]
async fn supervise_streams<O, E, W, K>(
    stdout: O,
    stderr: E,
    wait: W,
    kill: K,
    mut writer: GrowingWriter,
    file: GrowingFile,
    timeout: Duration,
    max_size_bytes: u64,
    program: String,
    reader_grace: Duration,
    _work: Option<WorkDir>,
) where
    O: AsyncRead + Unpin + Send + 'static,
    E: AsyncRead + Unpin + Send + 'static,
    W: Future<Output = std::io::Result<bool>> + Send,
    K: FnOnce() + Send,
{
    let stderr_task = tokio::spawn(drain_stderr_tail(stderr));
    let mut source = StreamSource { reader: stdout };
    let mut pump = Box::pin(pump_chunks(&mut source, &mut writer, max_size_bytes));
    let mut wait = Box::pin(wait);

    let mut pump_end: Option<PumpEnd> = None;

    // The exit of the process, or `None` when it must be stopped.
    let ended = tokio::time::timeout(timeout, async {
        loop {
            tokio::select! {
                result = &mut wait => return Some(result),
                result = &mut pump, if pump_end.is_none() => {
                    let failed = matches!(&result, PumpEnd::Failed(_));
                    pump_end = Some(result);
                    if failed {
                        return None;
                    }
                }
                _ = file.wait_finished() => return None,
            }
        }
    })
    .await;

    let timed_out = ended.is_err();
    let Ok(Some(exit)) = ended else {
        kill();
        // Give the real adapter a chance to reap the process it just killed.
        let _reaped = tokio::time::timeout(reader_grace, &mut wait).await;
        drop(pump);
        drop(wait);
        // A file that was aborted, or failed by a write, keeps that end.
        writer.fail(if timed_out {
            MediaError::new(
                MediaErrorCode::DownloadTimeout,
                format!(
                    "{program} a dépassé le délai de {:.1} s",
                    timeout.as_secs_f64()
                ),
            )
        } else if let Some(PumpEnd::Failed(error)) = pump_end {
            error
        } else {
            MediaError::new(
                MediaErrorCode::DownloadFailed,
                format!("le flux de {program} s'est interrompu"),
            )
        });
        let _stderr = join_stderr_tail(stderr_task, reader_grace).await;
        return;
    };
    kill();
    let mut reader_error: Option<MediaError> = None;
    if pump_end.is_none() {
        match tokio::time::timeout(reader_grace, &mut pump).await {
            Ok(end) => pump_end = Some(end),
            Err(_) => {
                reader_error = Some(MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("lecture de la sortie de {program} interrompue"),
                ));
            }
        }
    }
    drop(pump);
    drop(wait);
    let stderr_tail = join_stderr_tail(stderr_task, reader_grace).await;
    if let Some(error) = reader_error {
        writer.fail(error);
        return;
    }
    match pump_end {
        Some(PumpEnd::Eof) => {}
        Some(PumpEnd::Aborted) => return,
        Some(PumpEnd::Failed(error)) => {
            writer.fail(error);
            return;
        }
        None => {
            writer.fail(MediaError::new(
                MediaErrorCode::DownloadFailed,
                format!("lecture de la sortie de {program} interrompue"),
            ));
            return;
        }
    }
    match exit {
        Ok(exit_ok) => {
            let tail = stderr_tail.join("\n");
            match ytdlp_outcome(exit_ok, writer.received(), &tail) {
                Ok(()) => writer.complete(),
                Err(error) => writer.fail(error),
            }
        }
        Err(error) => writer.fail(MediaError::new(
            MediaErrorCode::DownloadFailed,
            format!("échec de l'exécution de {program} : {error}"),
        )),
    }
}

/// Joint la tâche `stderr` sous `grace`, puis l'abandonne.
async fn join_stderr_tail(mut task: JoinHandle<Vec<String>>, grace: Duration) -> Vec<String> {
    match tokio::time::timeout(grace, &mut task).await {
        Ok(Ok(lines)) => lines,
        Ok(Err(_)) => Vec::new(),
        Err(_) => {
            task.abort();
            Vec::new()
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

/// Lit un flux asynchrone par blocs de [`STREAM_CHUNK_BYTES`].
struct StreamSource<R> {
    reader: R,
}

impl<R> ChunkSource for StreamSource<R>
where
    R: AsyncRead + Unpin + Send,
{
    async fn next_chunk(&mut self) -> MediaResult<Option<Vec<u8>>> {
        let mut buffer = vec![0u8; STREAM_CHUNK_BYTES];
        match self.reader.read(&mut buffer).await {
            Ok(0) => Ok(None),
            Ok(read) => {
                buffer.truncate(read);
                Ok(Some(buffer))
            }
            Err(error) => Err(MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "lecture du flux progressif",
                &error,
            )),
        }
    }
}

/// Fin du pompage d'un flux.
#[derive(Debug)]
pub(crate) enum PumpEnd {
    /// Le flux a rendu tous ses blocs.
    Eof,
    /// Le lecteur a abandonné le fichier.
    Aborted,
    /// Le flux s'est arrêté sur cette erreur, à enregistrer sur le fichier.
    Failed(MediaError),
}

/// Recopie des blocs dans un fichier en croissance sans en décider la fin.
///
/// The caller keeps ownership of the writer, so a supervision task can cancel
/// this future at any time (timeout, abort) and still fail or complete the
/// file itself. A failure is returned, not recorded here; [`pump`] records it
/// for the plain HTTP case.
pub(crate) async fn pump_chunks<C>(
    chunks: &mut C,
    writer: &mut GrowingWriter,
    max_size_bytes: u64,
) -> PumpEnd
where
    C: ChunkSource + Send,
{
    loop {
        if writer.is_aborted() {
            return PumpEnd::Aborted;
        }
        match chunks.next_chunk().await {
            Ok(Some(chunk)) => {
                if writer.is_aborted() {
                    return PumpEnd::Aborted;
                }
                let next = writer
                    .received()
                    .saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
                if next > max_size_bytes {
                    return PumpEnd::Failed(MediaError::new(
                        MediaErrorCode::FileTooLarge,
                        "le média dépasse la taille maximale autorisée pendant le flux",
                    ));
                }
                if let Err(error) = writer.append(&chunk).await {
                    if writer.is_aborted() {
                        return PumpEnd::Aborted;
                    }
                    return PumpEnd::Failed(error);
                }
            }
            Ok(None) => return PumpEnd::Eof,
            Err(error) => return PumpEnd::Failed(error),
        }
    }
}

/// Recopie un flux HTTP dans un fichier en croissance et le termine.
///
/// Chaque bloc est vidé (`flush`) avant que le nouveau compte d'octets ne soit
/// publié ([`GrowingWriter::append`]) : un lecteur qui voit les octets
/// disponibles peut alors ouvrir le spool et les lire, sans tomber sur une fin
/// de fichier prématurée.
pub(crate) async fn pump<C>(mut chunks: C, mut writer: GrowingWriter, max_size_bytes: u64)
where
    C: ChunkSource + Send,
{
    match pump_chunks(&mut chunks, &mut writer, max_size_bytes).await {
        PumpEnd::Eof => writer.complete(),
        PumpEnd::Aborted => {}
        PumpEnd::Failed(error) => writer.fail(error),
    }
}

/// Draine `stderr` en ne gardant que les dernières lignes utiles.
///
/// La lecture ne s'arrête jamais sur un octet UTF-8 invalide : la ligne est
/// simplement rendue avec des caractères de remplacement.
async fn drain_stderr_tail<R>(mut stderr: R) -> Vec<String>
where
    R: AsyncRead + Unpin,
{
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
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use lc_domain::MediaKind;
    use tempfile::TempDir;
    use tokio::io::{AsyncWrite, AsyncWriteExt};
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
            width: Some(1280),
            height: Some(720),
            session_cookies: vec![("tt_chain_token".to_string(), "abc".to_string())],
        }
    }

    fn borrowed(dir: &TempDir, name: &str) -> (GrowingWriter, BorrowedFile) {
        let (writer, file) = growing_file(dir.path().join(name)).unwrap();
        let owner: FileOwner = Arc::new(());
        (writer, BorrowedFile { file, owner })
    }

    #[tokio::test]
    async fn a_borrowed_file_is_whole_once_received_without_failure() {
        let dir = TempDir::new().unwrap();
        let (mut writer, growing) = borrowed(&dir, "growing");
        writer.append(b"bytes").await.unwrap();
        assert!(growing.whole().is_none(), "still growing");
        writer.complete();
        let whole = growing.whole().expect("received whole");
        assert_eq!(whole.file.path(), growing.file.path());
        assert_eq!(
            Arc::strong_count(&growing.owner),
            2,
            "the copy keeps the file"
        );

        let (failed_writer, failed) = borrowed(&dir, "failed");
        failed_writer.fail(MediaError::new(MediaErrorCode::DownloadFailed, "cancelled"));
        assert!(failed.whole().is_none(), "a failed upload is not whole");
    }

    #[tokio::test]
    async fn only_a_borrowed_acquisition_gives_its_file_back() {
        let dir = TempDir::new().unwrap();
        let (writer, upload) = borrowed(&dir, "upload");
        writer.complete();
        let mut acquired = Acquired {
            main: upload.file.clone(),
            audio: None,
            owner: Some(Arc::clone(&upload.owner)),
        };
        let whole = acquired.whole_borrowed().expect("the upload");
        assert_eq!(whole.file.path(), upload.file.path());

        acquired.owner = None;
        assert!(
            acquired.whole_borrowed().is_none(),
            "an own file goes with it"
        );
    }

    #[tokio::test]
    async fn youtube_is_acquired_as_two_tracks() {
        let config = MediaConfig::default();
        let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let source = MediaSource::from_canonical("x", url);

        match plan_acquisition(&source, &config)
            .await
            .expect("plan YouTube")
            .acquire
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

        match plan_acquisition(&source, &config)
            .await
            .expect("plan média direct")
            .acquire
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
        let url = "https://cdn.example.com/cat.jpg";
        let source = MediaSource::from_canonical("x", url);
        assert_eq!(classify_source(url), SourceKind::DirectMedia);
        match plan_acquisition(&source, &config).await {
            Err(error) => assert!(error.is(MediaErrorCode::UnsupportedSource)),
            Ok(_) => panic!("une image ne doit pas être lue en flux progressif"),
        }
    }

    #[tokio::test]
    async fn generic_pages_use_the_ytdlp_fallback() {
        let config = MediaConfig::default();
        let url = "https://vimeo.com/123456";
        let source = MediaSource::from_canonical("x", url);
        assert_eq!(classify_source(url), SourceKind::DirectMedia);

        match plan_acquisition(&source, &config)
            .await
            .expect("repli yt-dlp")
            .acquire
        {
            AcquirePlan::YtdlpSingle { url: planned } => assert_eq!(planned, url),
            _ => panic!("une page générique connue de yt-dlp passe par un processus"),
        }
    }

    #[tokio::test]
    async fn a_page_without_media_extension_is_not_progressive() {
        let config = MediaConfig::default();
        let url = "https://example.com/article";
        let source = MediaSource::from_canonical("x", url);
        assert_eq!(classify_source(url), SourceKind::DirectMedia);

        match plan_acquisition(&source, &config).await {
            Err(error) => assert!(error.is(MediaErrorCode::UnsupportedSource)),
            Ok(_) => panic!("une page HTML ne doit pas être spoolée comme un média"),
        }
    }

    #[tokio::test]
    async fn an_hls_playlist_is_not_progressive() {
        let config = MediaConfig::default();
        let url = "https://cdn.example.com/live/index.m3u8";
        let source = MediaSource::from_canonical("x", url);
        assert_eq!(classify_source(url), SourceKind::DirectMedia);

        match plan_acquisition(&source, &config).await {
            Err(error) => assert!(error.is(MediaErrorCode::UnsupportedSource)),
            Ok(_) => panic!("un manifeste HLS ne doit pas être lu comme un fichier"),
        }
    }

    #[tokio::test]
    async fn tiktok_music_is_rejected_before_the_page_fetch() {
        let config = MediaConfig::default();
        let url = "https://www.tiktok.com/music/original-sound-7711501626669845279";
        let source = MediaSource::from_canonical("x", url);
        assert_eq!(source.source_kind, SourceKind::TikTok);
        match plan_acquisition(&source, &config).await {
            Err(error) => assert!(error.is(MediaErrorCode::UnsupportedSource)),
            Ok(_) => panic!("une page musique TikTok ne doit pas être lue en flux"),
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

    fn variant(url: &str, content_type: &str, bitrate: Option<u64>) -> serde_json::Value {
        let mut variant = serde_json::json!({ "url": url, "content_type": content_type });
        if let Some(bitrate) = bitrate {
            variant["bitrate"] = serde_json::json!(bitrate);
        }
        variant
    }

    fn video_media(variants: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!([{
            "type": "video",
            "video_info": { "aspect_ratio": [16, 9], "variants": variants }
        }])
    }

    /// A tweet whose own video has an MP4 variant, and an HLS playlist.
    fn video_tweet() -> serde_json::Value {
        serde_json::json!({
            "text": "a tweet with a video",
            "user": { "name": "Someone", "screen_name": "someone" },
            "mediaDetails": video_media(vec![
                variant("https://video.twimg.com/low.mp4", "video/mp4", Some(100)),
                variant("https://video.twimg.com/high.mp4", "video/mp4", Some(900)),
                variant("https://video.twimg.com/master.m3u8", "application/x-mpegURL", None),
            ]),
        })
    }

    /// A video tweet streams its best MP4 variant into the slot of its own
    /// video; a quoted video alone fills the quoted slot.
    #[test]
    fn a_tweet_streams_the_video_of_its_card() {
        assert_eq!(
            tweet_card_video(&video_tweet()).expect("own video"),
            (
                CardVideoTarget::Parent,
                "https://video.twimg.com/high.mp4".to_string()
            )
        );

        let quoting = serde_json::json!({
            "text": "look at this",
            "quoted_tweet": {
                "text": "the quoted video",
                "mediaDetails": video_media(vec![
                    variant("https://video.twimg.com/quoted.mp4", "video/mp4", Some(500)),
                ]),
            },
        });
        assert_eq!(
            tweet_card_video(&quoting).expect("quoted video"),
            (
                CardVideoTarget::Quoted,
                "https://video.twimg.com/quoted.mp4".to_string()
            )
        );
    }

    /// A still card, two videos at once or an HLS-only video are left to the
    /// full download.
    #[test]
    fn a_tweet_card_the_stream_cannot_show_is_refused() {
        let photo = serde_json::json!({
            "text": "a photo",
            "mediaDetails": [{
                "type": "photo",
                "media_url_https": "https://pbs.twimg.com/media/photo.jpg"
            }],
        });
        let mut both = video_tweet();
        both["quoted_tweet"] = serde_json::json!({
            "text": "another video",
            "mediaDetails": video_media(vec![
                variant("https://video.twimg.com/quoted.mp4", "video/mp4", Some(500)),
            ]),
        });
        let hls = serde_json::json!({
            "text": "hls only",
            "mediaDetails": video_media(vec![
                variant("https://video.twimg.com/master.m3u8", "application/x-mpegURL", None),
            ]),
        });
        for (name, payload) in [("photo", photo), ("two videos", both), ("hls", hls)] {
            match tweet_card_video(&payload) {
                Err(error) => assert!(error.is(MediaErrorCode::UnsupportedSource), "{name}"),
                Ok(found) => panic!("{name}: {found:?}"),
            }
        }
    }

    /// The plan of a video tweet downloads its MP4 and carries its card, its
    /// video in the tweet's own slot.
    #[tokio::test]
    async fn a_video_tweet_is_planned_with_its_card() {
        let mut config = MediaConfig::default();
        config.translate.enabled = false;

        let plan = plan_tweet(&video_tweet(), &config).await.expect("plan");

        match plan.acquire {
            AcquirePlan::Http { url, headers } => {
                assert_eq!(url, "https://video.twimg.com/high.mp4");
                assert!(headers.is_empty());
            }
            _ => panic!("a tweet video is fetched over HTTP"),
        }
        match plan.card {
            Some(ProgressiveCard::Tweet { content, target }) => {
                assert_eq!(target, CardVideoTarget::Parent);
                assert_eq!(content.text, "a tweet with a video");
                assert!(content.video.is_some(), "the card keeps its video slot");
            }
            other => panic!("a tweet card is expected: {other:?}"),
        }
    }

    /// A shared comment streams like its video (its card is added when the
    /// comment is found); music and photo posts are refused before the page.
    #[test]
    fn only_music_and_photo_posts_are_refused_before_the_page() {
        let comment = "https://www.tiktok.com/@_/video/7311111111111111111?share_comment_id=7322222222222222222";
        assert_eq!(classify_source(comment), SourceKind::TikTok);
        assert!(
            refuse_tiktok_before_fetch(comment).is_ok(),
            "a shared comment streams"
        );
        let video = "https://www.tiktok.com/@_/video/7311111111111111111";
        assert!(
            refuse_tiktok_before_fetch(video).is_ok(),
            "a plain video streams"
        );

        let photo = "https://www.tiktok.com/@_/photo/7311111111111111111";
        let music = "https://www.tiktok.com/music/original-sound-7711501626669845279";
        for refused in [photo, music] {
            match refuse_tiktok_before_fetch(refused) {
                Err(error) => assert!(error.is(MediaErrorCode::UnsupportedSource)),
                Ok(()) => panic!("{refused} must be refused"),
            }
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

    #[test]
    fn http_content_type_is_media_rejects_pages_and_manifests() {
        for content_type in [
            "video/mp4",
            "audio/mpeg",
            "application/octet-stream",
            "",
            "VIDEO/MP4; codecs=avc1",
        ] {
            assert!(http_content_type_is_media(content_type), "{content_type}");
        }
        for content_type in [
            "text/html",
            "text/plain; charset=utf-8",
            "application/vnd.apple.mpegurl",
            "audio/x-mpegurl",
        ] {
            assert!(!http_content_type_is_media(content_type), "{content_type}");
        }
    }

    #[test]
    fn push_stderr_line_keeps_the_last_eight_trimmed_lines() {
        let mut lines = VecDeque::new();
        for index in 0..10 {
            push_stderr_line(&mut lines, format!("line {index}\r").as_bytes());
        }
        push_stderr_line(&mut lines, b"   \n");
        assert_eq!(lines.len(), STDERR_TAIL_LINES);
        assert_eq!(lines.front().map(String::as_str), Some("line 2"));
        assert_eq!(lines.back().map(String::as_str), Some("line 9"));
    }

    #[tokio::test]
    async fn drain_stderr_tail_handles_invalid_utf8_and_a_last_line() {
        let (mut writer, reader) = tokio::io::duplex(256);
        writer
            .write_all(&[0xff, b'\n', b'a', b'b', b'c'])
            .await
            .expect("écriture stderr");
        drop(writer);

        let lines = drain_stderr_tail(reader).await;

        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains('\u{fffd}'));
        assert_eq!(lines[1], "abc");
    }

    fn supervised_file(dir: &TempDir, name: &str) -> (GrowingWriter, GrowingFile) {
        growing_file(dir.path().join(name)).expect("fichier en croissance")
    }

    #[tokio::test]
    async fn completes_after_exit_once_stdout_is_drained() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (mut stdout_writer, stdout_reader) = tokio::io::duplex(64);
        let (stderr_writer, stderr_reader) = tokio::io::duplex(64);
        stdout_writer
            .write_all(b"hello world")
            .await
            .expect("écriture stdout");
        drop(stdout_writer);
        drop(stderr_writer);
        let (writer, file) = supervised_file(&dir, "completed.bin");

        supervise_streams(
            stdout_reader,
            stderr_reader,
            async { Ok::<bool, std::io::Error>(true) },
            || {},
            writer,
            file.clone(),
            Duration::from_secs(5),
            1024,
            "yt-dlp".to_string(),
            Duration::from_secs(1),
            None,
        )
        .await;

        assert_eq!(file.wait_finished().await.expect("fin du flux"), 11);
        assert_eq!(
            file.read_at(0, 11).await.expect("contenu du spool"),
            b"hello world"
        );
    }

    #[tokio::test]
    async fn a_failing_exit_keeps_the_stderr_tail() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (mut stdout_writer, stdout_reader) = tokio::io::duplex(64);
        let (mut stderr_writer, stderr_reader) = tokio::io::duplex(256);
        stdout_writer
            .write_all(b"bytes")
            .await
            .expect("écriture stdout");
        stderr_writer
            .write_all(b"first line\nfatal: last line\n")
            .await
            .expect("écriture stderr");
        drop(stdout_writer);
        drop(stderr_writer);
        let (writer, file) = supervised_file(&dir, "failed.bin");

        supervise_streams(
            stdout_reader,
            stderr_reader,
            async { Ok::<bool, std::io::Error>(false) },
            || {},
            writer,
            file.clone(),
            Duration::from_secs(5),
            1024,
            "yt-dlp".to_string(),
            Duration::from_secs(1),
            None,
        )
        .await;

        let error = file.wait_finished().await.expect_err("échec du processus");
        assert!(error.is(MediaErrorCode::DownloadFailed));
        assert!(error.message().contains("fatal: last line"));
    }

    #[tokio::test]
    async fn an_empty_successful_exit_fails() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (stdout_writer, stdout_reader) = tokio::io::duplex(64);
        let (stderr_writer, stderr_reader) = tokio::io::duplex(64);
        drop(stdout_writer);
        drop(stderr_writer);
        let (writer, file) = supervised_file(&dir, "empty.bin");

        supervise_streams(
            stdout_reader,
            stderr_reader,
            async { Ok::<bool, std::io::Error>(true) },
            || {},
            writer,
            file.clone(),
            Duration::from_secs(5),
            1024,
            "yt-dlp".to_string(),
            Duration::from_secs(1),
            None,
        )
        .await;

        let error = file.wait_finished().await.expect_err("aucune donnée");
        assert!(error.is(MediaErrorCode::DownloadFailed));
        assert!(error.message().contains("n'a produit aucune donnée"));
    }

    #[tokio::test]
    async fn abort_kills_the_process() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (_stdout_writer, stdout_reader) = tokio::io::duplex(64);
        let (_stderr_writer, stderr_reader) = tokio::io::duplex(64);
        let (writer, file) = supervised_file(&dir, "aborted.bin");
        let kill_called = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&kill_called);
        file.abort();

        supervise_streams(
            stdout_reader,
            stderr_reader,
            std::future::pending::<std::io::Result<bool>>(),
            move || flag.store(true, Ordering::SeqCst),
            writer,
            file.clone(),
            Duration::from_secs(5),
            1024,
            "yt-dlp".to_string(),
            Duration::from_millis(10),
            None,
        )
        .await;

        assert!(kill_called.load(Ordering::SeqCst), "kill doit être appelé");
        assert!(file.is_finished());
        let error = file.wait_finished().await.expect_err("abandon");
        assert!(error.message().contains("flux progressif interrompu"));
    }

    #[tokio::test]
    async fn timeout_fails_with_download_timeout() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (_stdout_writer, stdout_reader) = tokio::io::duplex(64);
        let (_stderr_writer, stderr_reader) = tokio::io::duplex(64);
        let (writer, file) = supervised_file(&dir, "timed-out.bin");

        supervise_streams(
            stdout_reader,
            stderr_reader,
            std::future::pending::<std::io::Result<bool>>(),
            || {},
            writer,
            file.clone(),
            Duration::from_millis(100),
            1024,
            "yt-dlp".to_string(),
            Duration::from_millis(10),
            None,
        )
        .await;

        let error = file.wait_finished().await.expect_err("timeout");
        assert!(error.is(MediaErrorCode::DownloadTimeout));
    }

    #[tokio::test]
    async fn a_stuck_reader_after_kill_is_abandoned() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (_stdout_writer, stdout_reader) = tokio::io::duplex(64);
        let (_stderr_writer, stderr_reader) = tokio::io::duplex(64);
        let (writer, file) = supervised_file(&dir, "stuck.bin");

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            supervise_streams(
                stdout_reader,
                stderr_reader,
                async { Ok::<bool, std::io::Error>(true) },
                || {},
                writer,
                file.clone(),
                Duration::from_secs(5),
                1024,
                "yt-dlp".to_string(),
                Duration::from_millis(20),
                None,
            ),
        )
        .await;

        assert!(result.is_ok(), "supervise doit revenir après la grâce");
        let error = file.wait_finished().await.expect_err("lecteur bloqué");
        assert!(error.is(MediaErrorCode::DownloadFailed));
    }

    #[tokio::test]
    async fn a_borrowed_file_is_returned_as_is_with_its_owner() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (writer, file) = growing_file(dir.path().join("already.bin")).expect("fichier");
        let owner = std::sync::Arc::new(());
        let acquired = start_acquisition(
            AcquirePlan::Borrowed(BorrowedFile {
                file: file.clone(),
                owner: owner.clone(),
            }),
            &MediaConfig::default(),
            dir.path(),
        )
        .await
        .expect("plan Borrowed");
        assert_eq!(acquired.main.path(), file.path());
        assert!(acquired.audio.is_none());
        assert_eq!(std::sync::Arc::strong_count(&owner), 2);
        drop(acquired);
        assert_eq!(std::sync::Arc::strong_count(&owner), 1);
        writer.complete();
    }

    #[tokio::test]
    async fn only_the_files_of_the_acquisition_are_aborted() {
        let dir = TempDir::new().expect("dossier temporaire");
        let (_main_writer, main) = growing_file(dir.path().join("main.bin")).expect("fichier");
        let (_audio_writer, audio) = growing_file(dir.path().join("audio.bin")).expect("fichier");
        let mut acquired = Acquired {
            main: main.clone(),
            audio: Some(audio.clone()),
            owner: Some(std::sync::Arc::new(())),
        };
        acquired.abort();
        assert!(!main.is_finished() && main.path().exists());
        assert!(!audio.is_finished() && audio.path().exists());

        acquired.owner = None;
        acquired.abort();
        assert!(main.is_finished() && !main.path().exists());
        assert!(audio.is_finished() && !audio.path().exists());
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

    /// Response of a local server that answers `head` then `body`.
    async fn response(head: &str, body: &str) -> reqwest::Response {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let port = listener.local_addr().expect("address").port();
        let answer = format!("HTTP/1.1 {head}\r\nconnection: close\r\n\r\n{body}");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = [0u8; 1024];
            let _read = socket.read(&mut request).await.expect("request");
            socket.write_all(answer.as_bytes()).await.expect("answer");
        });
        reqwest::get(format!("http://127.0.0.1:{port}/clip.mp4"))
            .await
            .expect("response")
    }

    #[tokio::test]
    async fn a_media_response_is_spooled_in_its_own_file() {
        let dir = TempDir::new().expect("temp dir");
        let mut paths = Vec::new();
        // The size limit itself is allowed, and a type is not required.
        for head in [
            "200 OK\r\ncontent-type: video/mp4\r\ncontent-length: 5",
            "200 OK",
        ] {
            let response = response(head, "bytes").await;
            let file = spool_response(response, "https://cdn.test/clip.mp4", 5, dir.path())
                .expect("a media");
            assert_eq!(file.wait_finished().await.expect("whole"), 5);
            assert_eq!(file.read_at(0, 5).await.expect("content"), b"bytes");
            assert_eq!(file.path().parent(), Some(dir.path()));
            paths.push(file.path().to_path_buf());
        }
        assert_ne!(paths[0], paths[1]);
    }

    #[tokio::test]
    async fn a_response_that_is_not_an_acceptable_media_is_refused() {
        let dir = TempDir::new().expect("temp dir");
        for (head, code) in [
            (
                "404 Not Found\r\ncontent-type: video/mp4",
                MediaErrorCode::MediaNotFound,
            ),
            (
                "200 OK\r\ncontent-type: text/html",
                MediaErrorCode::UnsupportedSource,
            ),
            (
                "200 OK\r\ncontent-type: video/mp4\r\ncontent-length: 6",
                MediaErrorCode::FileTooLarge,
            ),
        ] {
            let response = response(head, "").await;
            let refused = spool_response(response, "https://cdn.test/clip.mp4", 5, dir.path());
            let error = refused.err().expect(head);
            assert!(error.is(code), "{head}: {error}");
        }
        let spools = std::fs::read_dir(dir.path()).expect("directory").count();
        assert_eq!(spools, 0);
    }

    #[test]
    fn request_headers_are_lent_as_they_are() {
        let headers = [("Referer".to_string(), "https://t.test/".to_string())];
        assert_eq!(header_pairs(&headers), [("Referer", "https://t.test/")]);
    }

    #[tokio::test]
    async fn a_download_at_the_size_limit_is_kept() {
        let dir = TempDir::new().expect("temp dir");
        let (writer, file) = growing_file(dir.path().join("http.bin")).expect("spool");
        pump(Chunks::new(&[b"abc", b"def"]), writer, 6).await;
        assert_eq!(file.wait_finished().await.expect("whole"), 6);
    }

    #[tokio::test]
    async fn a_long_stderr_line_is_cut() {
        let line = [b'x'; 9_000];
        let tail = drain_stderr_tail(&line[..]).await;
        assert_eq!(tail, ["x".repeat(8 * 1024)]);
    }

    /// A real process, which refuses the arguments of `yt-dlp`: this test.
    #[tokio::test]
    async fn every_track_of_a_failing_ytdlp_ends_and_leaves_nothing() {
        let dir = TempDir::new().expect("temp dir");
        let mut config = MediaConfig::default();
        config.tools.ytdlp = std::env::current_exe().expect("test binary");
        let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string();
        let single = AcquirePlan::YtdlpSingle { url: url.clone() };
        for (plan, tracks) in [(single, 1), (AcquirePlan::Split { url }, 2)] {
            let acquired = start_acquisition(plan, &config, dir.path())
                .await
                .expect("started");
            let files: Vec<GrowingFile> = [Some(acquired.main), acquired.audio]
                .into_iter()
                .flatten()
                .collect();
            assert_eq!(files.len(), tracks);
            for file in files {
                let ended = tokio::time::timeout(Duration::from_secs(30), file.wait_finished());
                let error = ended.await.expect("ends").expect_err("refused");
                assert!(error.message().contains("yt-dlp a échoué"), "{error}");
                file.abort();
            }
        }
        // The directories go with the processes.
        let mut left = Vec::new();
        for _ in 0..200 {
            left = std::fs::read_dir(dir.path())
                .expect("directory")
                .filter_map(|entry| Some(entry.ok()?.file_name()))
                .collect();
            if left.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("left: {left:?}");
    }

    /// Every process has its own directory, even the two tracks of one media:
    /// their fragments and their cookies share no file.
    #[test]
    fn every_process_runs_in_its_own_directory() {
        let dir = TempDir::new().expect("temp dir");
        let main = work_path(dir.path(), 11, "main");
        let audio = work_path(dir.path(), 11, "audio");
        let next = work_path(dir.path(), 12, "main");
        assert_ne!(main, audio);
        assert_ne!(main, next);
        // The prefix the stale spool cleanup removes.
        assert!(main
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("acquire-")));

        let work = WorkDir::create(&main).expect("directory");
        assert!(main.is_dir());
        let command = ytdlp_command(Path::new("yt-dlp"), &["-o".to_string()], &work.path);
        assert_eq!(command.as_std().get_current_dir(), Some(main.as_path()));
        // A name is searched in `PATH`; a path is read from the server's directory.
        assert_eq!(command.as_std().get_program(), "yt-dlp");
        let relative = ytdlp_command(Path::new("tools/yt-dlp"), &[], &work.path);
        assert_eq!(
            Path::new(relative.as_std().get_program()),
            std::path::absolute("tools/yt-dlp").expect("path")
        );
        // A directory already there belongs to another process.
        assert!(WorkDir::create(&main).is_err());
        assert!(main.is_dir());
        drop(work);
        assert!(!main.exists());
    }

    /// A process `yt-dlp` started can still write in the directory when its
    /// removal is first tried.
    #[test]
    fn a_directory_that_cannot_be_removed_at_once_is_removed_later() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("acquire-1-main-work");
        let aside = dir.path().join("aside");
        std::fs::create_dir(&aside).expect("directory");
        std::fs::write(aside.join("cookies.txt"), b"secret").expect("cookies");
        // A file in its place: not a directory that can be removed.
        std::fs::write(&path, b"busy").expect("file");
        drop(WorkDir { path: path.clone() });
        assert!(path.is_file());

        std::fs::remove_file(&path).expect("file");
        std::fs::rename(&aside, &path).expect("directory");
        let started = std::time::Instant::now();
        while path.exists() && started.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!path.exists(), "the cookies stay on the disk");
    }

    #[test]
    fn a_directory_already_gone_is_removed() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("acquire-1-main-work");
        assert!(remove_work_dir(&path));
        std::fs::create_dir(&path).expect("directory");
        std::fs::write(path.join("cookies.txt"), b"secret").expect("cookies");
        assert!(remove_work_dir(&path));
        assert!(!path.exists());
        std::fs::write(&path, b"busy").expect("file");
        assert!(!remove_work_dir(&path));
    }

    /// The process does not run where the server does: a relative path would
    /// point somewhere else.
    #[test]
    fn the_directory_of_a_process_is_absolute() {
        let name = format!("acquire-relative-{}", std::process::id());
        let work = WorkDir::create(Path::new(&name)).expect("directory");
        assert!(work.path.is_absolute());
        assert!(work.path.ends_with(&name));
    }

    /// The directory of a `yt-dlp`, with its cookies and fragments, does not
    /// outlive its supervision: success, failure, abort and timeout.
    #[tokio::test]
    async fn the_work_directory_is_removed_when_supervision_ends() {
        let dir = TempDir::new().expect("dossier temporaire");

        async fn run(
            dir: &TempDir,
            name: &str,
            bytes: &[u8],
            exit: Option<bool>,
            abort: bool,
            timeout: Duration,
        ) {
            let work = WorkDir::create(&dir.path().join(format!("{name}-work"))).expect("dossier");
            let path = work.path.clone();
            let cookie = path.join("cookies.txt");
            std::fs::write(&cookie, "# Netscape HTTP Cookie File\n").expect("jar écrit");
            let (mut stdout_writer, stdout_reader) = tokio::io::duplex(64);
            let (stderr_writer, stderr_reader) = tokio::io::duplex(64);
            stdout_writer
                .write_all(bytes)
                .await
                .expect("écriture stdout");
            drop(stdout_writer);
            drop(stderr_writer);
            let (writer, file) = supervised_file(dir, &format!("{name}.bin"));
            if abort {
                file.abort();
            }
            let wait: Pin<Box<dyn std::future::Future<Output = std::io::Result<bool>> + Send>> =
                match exit {
                    Some(exit_ok) => Box::pin(async move { Ok::<bool, std::io::Error>(exit_ok) }),
                    None => Box::pin(std::future::pending()),
                };

            supervise_streams(
                stdout_reader,
                stderr_reader,
                wait,
                || {},
                writer,
                file.clone(),
                timeout,
                1024,
                "yt-dlp".to_string(),
                Duration::from_millis(10),
                Some(work),
            )
            .await;

            assert!(
                !path.exists(),
                "le dossier a survécu à la fin de la supervision ({name})"
            );
        }

        run(
            &dir,
            "success",
            b"hello",
            Some(true),
            false,
            Duration::from_secs(5),
        )
        .await;
        run(
            &dir,
            "failure",
            b"hello",
            Some(false),
            false,
            Duration::from_secs(5),
        )
        .await;
        run(&dir, "abort", b"", None, true, Duration::from_secs(5)).await;
        run(&dir, "timeout", b"", None, false, Duration::from_millis(50)).await;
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
