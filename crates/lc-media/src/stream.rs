//! Lecture progressive d'un média MP4 servi en HTTP.
//!
//! Un MP4 n'est lisible en flux que si son index (`moov`) précède ses données
//! (`mdat`). [`ProgressiveStream::open`] vérifie cette structure et lit la
//! durée et les dimensions avant de rendre la main, puis recopie le flux dans
//! un fichier spool au fil du téléchargement. Les lecteurs demandent ensuite
//! des plages d'octets par offset ([`ProgressiveStream::read_at`]) : l'appel
//! attend les octets pas encore reçus, ce qui permet de démarrer la lecture
//! avant la fin du téléchargement.
//!
//! Le fichier spool n'est supprimé qu'à l'abandon explicite du flux
//! ([`ProgressiveStream::abort`]) ; après [`ProgressiveStream::finish`], il
//! reste à la charge de l'appelant.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::watch;

use crate::config::MediaConfig;
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::http;

/// Taille maximale lue pour valider l'en-tête MP4 avant de renoncer.
pub const MAX_HEAD_SIZE: u64 = 8 * 1024 * 1024;

/// Compteur de fichiers spool : un fichier par flux ouvert.
static SPOOL_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// En-tête d'un flux MP4 progressif.
#[derive(Debug, Clone, Default)]
pub struct ProgressiveHead {
    /// Valeur brute de l'en-tête `content-type` de la source.
    pub content_type: String,
    /// Taille annoncée par le serveur, en octets.
    pub total_bytes: Option<u64>,
    /// Durée du média en centièmes de seconde, si l'index la déclare.
    pub duration_cs: Option<i64>,
    /// Largeur de la première piste vidéo, en pixels.
    pub width: Option<i64>,
    /// Hauteur de la première piste vidéo, en pixels.
    pub height: Option<i64>,
}

/// État de progression publié aux lecteurs.
#[derive(Debug, Clone, Copy)]
struct StreamState {
    received: u64,
    finished: bool,
}

/// Données partagées entre le flux et sa tâche de téléchargement.
struct Inner {
    head: ProgressiveHead,
    spool_path: PathBuf,
    state: watch::Sender<StreamState>,
    completed: AtomicBool,
    aborted: AtomicBool,
    failure: OnceLock<MediaError>,
}

/// MP4 direct téléchargé en tâche de fond, lisible par plages d'octets.
pub struct ProgressiveStream {
    inner: Arc<Inner>,
}

impl ProgressiveStream {
    /// Ouvre un MP4 direct et attend que son en-tête soit validé.
    ///
    /// La source doit répondre `video/mp4` ou `application/mp4`, annoncer sa
    /// longueur, rester sous `config.download.max_size_bytes` et placer son
    /// index `moov` avant les données `mdat`. Une fois l'en-tête lu, le flux
    /// continue en tâche de fond dans un fichier spool de `spool_dir`.
    pub async fn open(config: &MediaConfig, url: &str, spool_dir: &Path) -> MediaResult<Self> {
        let (mut response, _final_url) = http::send_guarded(
            &config.download,
            reqwest::Method::GET,
            url,
            config.download.timeout,
            &[],
        )
        .await?;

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
        if !is_streamable_mp4(&content_type) {
            return Err(unsupported(format!(
                "la source n'est pas un MP4 lisible en flux (content-type « {content_type} »)"
            )));
        }

        let Some(total) = declared_content_length(response.headers()) else {
            return Err(unsupported(
                "la source ne déclare pas sa taille (content-length absent)",
            ));
        };
        if total > config.download.max_size_bytes {
            return Err(MediaError::new(
                MediaErrorCode::FileTooLarge,
                format!(
                    "le média déclaré dépasse la taille maximale autorisée ({total} > {} octets)",
                    config.download.max_size_bytes
                ),
            ));
        }

        let (parsed, header_bytes) = read_mp4_head(&mut response).await?;
        tokio::fs::create_dir_all(spool_dir)
            .await
            .map_err(|error| {
                MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "création du dossier spool",
                    &error,
                )
            })?;

        let sequence = SPOOL_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let spool_path = spool_dir.join(format!("progressive-{sequence}.mp4"));
        let mut file = tokio::fs::File::create(&spool_path)
            .await
            .map_err(|error| {
                MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "création du fichier spool progressif",
                    &error,
                )
            })?;
        if let Err(error) = file.write_all(&header_bytes).await {
            let failure = MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "écriture du fichier spool progressif",
                &error,
            );
            let _removed = tokio::fs::remove_file(&spool_path).await;
            return Err(failure);
        }

        let received = u64::try_from(header_bytes.len()).unwrap_or(u64::MAX);
        let (state, _receiver) = watch::channel(StreamState {
            received,
            finished: false,
        });
        let inner = Arc::new(Inner {
            head: ProgressiveHead {
                content_type,
                total_bytes: Some(total),
                duration_cs: parsed.duration_cs,
                width: parsed.width,
                height: parsed.height,
            },
            spool_path,
            state,
            completed: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            failure: OnceLock::new(),
        });
        tokio::spawn(run_pump(
            response,
            file,
            Arc::clone(&inner),
            config.download.max_size_bytes,
        ));
        tracing::debug!(bytes = received, "flux MP4 progressif ouvert");
        Ok(Self { inner })
    }

    /// En-tête validé à l'ouverture du flux.
    pub fn head(&self) -> &ProgressiveHead {
        &self.inner.head
    }

    /// Fichier spool qui reçoit le flux au fil du téléchargement.
    pub fn spool_path(&self) -> &Path {
        &self.inner.spool_path
    }

    /// Octets déjà reçus, en-tête compris.
    pub fn received_bytes(&self) -> u64 {
        self.inner.received()
    }

    /// Indique que le flux est terminé, en succès comme en échec.
    pub fn is_finished(&self) -> bool {
        self.inner.state.borrow().finished
    }

    /// Message d'échec du flux, si la tâche de téléchargement a échoué.
    pub fn failure(&self) -> Option<String> {
        self.inner
            .failure
            .get()
            .map(|error| error.message().to_owned())
    }

    /// Lit jusqu'à `max` octets à partir de `offset`, en attendant les données.
    ///
    /// L'appel rend la main dès que des octets couvrent `offset` ou que le
    /// flux est terminé. Un offset déjà reçu rend les octets disponibles même
    /// si le flux a échoué ensuite ; un offset non couvert par un flux en
    /// échec rend l'erreur du flux. À la fin normale du flux, un offset au
    /// bord du fichier rend un vecteur vide.
    pub async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        if max == 0 {
            return Ok(Vec::new());
        }
        let mut progress = self.inner.state.subscribe();
        loop {
            let state = *progress.borrow_and_update();
            if self.inner.aborted.load(Ordering::Acquire) {
                return Ok(Vec::new());
            }
            if offset < state.received {
                let available = state.received - offset;
                let length = usize::try_from(available).unwrap_or(usize::MAX).min(max);
                return self.read_range(offset, length).await;
            }
            if state.finished {
                if self.inner.aborted.load(Ordering::Acquire) {
                    return Ok(Vec::new());
                }
                if let Some(error) = self.inner.failure.get() {
                    return Err(error.clone());
                }
                return Ok(Vec::new());
            }
            if progress.changed().await.is_err() {
                return match self.inner.failure.get() {
                    Some(error) => Err(error.clone()),
                    None => Ok(Vec::new()),
                };
            }
        }
    }

    /// Attend la fin du flux et rend le nombre d'octets reçus.
    ///
    /// Le fichier spool est conservé ; c'est à l'appelant de le supprimer.
    pub async fn finish(&self) -> MediaResult<u64> {
        let mut progress = self.inner.state.subscribe();
        loop {
            let state = *progress.borrow_and_update();
            if state.finished {
                return self.finish_result(state.received);
            }
            if progress.changed().await.is_err() {
                return self.finish_result(state.received);
            }
        }
    }

    /// Interrompt le téléchargement et supprime le fichier spool.
    ///
    /// Idempotent. Les lecteurs en attente rendent un vecteur vide et
    /// [`ProgressiveStream::finish`] rend une erreur, sauf si le flux avait
    /// déjà terminé en succès.
    pub fn abort(&self) {
        self.inner.aborted.store(true, Ordering::Release);
        let received = self.inner.received();
        self.inner.state.send_replace(StreamState {
            received,
            finished: true,
        });
        let _removed = std::fs::remove_file(&self.inner.spool_path);
    }

    /// Construit un flux déjà alimenté, pour les tests hors réseau.
    #[cfg(test)]
    fn from_test_parts(
        spool_path: PathBuf,
        head: ProgressiveHead,
        received: u64,
        finished: bool,
        failure: Option<String>,
    ) -> Self {
        let completed = finished && failure.is_none();
        let failure_cell = OnceLock::new();
        if let Some(message) = failure {
            let _set = failure_cell.set(MediaError::new(MediaErrorCode::DownloadFailed, message));
        }
        let (state, _receiver) = watch::channel(StreamState { received, finished });
        Self {
            inner: Arc::new(Inner {
                head,
                spool_path,
                state,
                completed: AtomicBool::new(completed),
                aborted: AtomicBool::new(false),
                failure: failure_cell,
            }),
        }
    }

    /// Résultat de [`ProgressiveStream::finish`] pour un état terminal.
    fn finish_result(&self, received: u64) -> MediaResult<u64> {
        if let Some(error) = self.inner.failure.get() {
            return Err(error.clone());
        }
        if self.inner.aborted.load(Ordering::Acquire)
            && !self.inner.completed.load(Ordering::Acquire)
        {
            return Err(MediaError::new(
                MediaErrorCode::DownloadFailed,
                "flux progressif interrompu",
            ));
        }
        Ok(received)
    }

    /// Lit une plage déjà reçue dans le fichier spool.
    async fn read_range(&self, offset: u64, length: usize) -> MediaResult<Vec<u8>> {
        let mut file = match tokio::fs::File::open(&self.inner.spool_path).await {
            Ok(file) => file,
            Err(error) => {
                if self.inner.aborted.load(Ordering::Acquire) {
                    return Ok(Vec::new());
                }
                return Err(MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "ouverture du fichier spool progressif",
                    &error,
                ));
            }
        };
        if let Err(error) = file.seek(std::io::SeekFrom::Start(offset)).await {
            return Err(MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "positionnement dans le fichier spool progressif",
                &error,
            ));
        }
        let mut bytes = vec![0u8; length];
        if let Err(error) = file.read_exact(&mut bytes).await {
            return Err(MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "lecture du fichier spool progressif",
                &error,
            ));
        }
        Ok(bytes)
    }
}

impl Inner {
    fn received(&self) -> u64 {
        self.state.borrow().received
    }
}

/// Lit les octets du flux jusqu'à ce que l'en-tête MP4 soit validable.
async fn read_mp4_head(response: &mut reqwest::Response) -> MediaResult<(ParsedHead, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut next_parse_at: u64 = 0;
    loop {
        let buffered = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if buffered >= MAX_HEAD_SIZE {
            if let Some(parsed) = parse_mp4_head(&bytes)? {
                return Ok((parsed, bytes));
            }
            return Err(unsupported(format!(
                "en-tête MP4 non validable avant la limite de {MAX_HEAD_SIZE} octets"
            )));
        }
        let Some(chunk) = response.chunk().await.map_err(http::request_error)? else {
            if let Some(parsed) = parse_mp4_head(&bytes)? {
                return Ok((parsed, bytes));
            }
            return Err(unsupported(
                "en-tête MP4 incomplet (le flux s'est terminé avant la fin de l'en-tête)",
            ));
        };
        bytes.extend_from_slice(&chunk);
        let buffered = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if buffered >= next_parse_at {
            if let Some(parsed) = parse_mp4_head(&bytes)? {
                return Ok((parsed, bytes));
            }
            next_parse_at = buffered
                .saturating_mul(2)
                .max(buffered.saturating_add(1))
                .min(MAX_HEAD_SIZE);
        }
    }
}

/// Continue le téléchargement dans le fichier spool jusqu'à la fin du flux.
async fn run_pump(
    mut response: reqwest::Response,
    mut file: tokio::fs::File,
    inner: Arc<Inner>,
    max_size_bytes: u64,
) {
    loop {
        if inner.aborted.load(Ordering::Acquire) {
            break;
        }
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if inner.aborted.load(Ordering::Acquire) {
                    break;
                }
                let received = inner.received();
                let next = received.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
                if next > max_size_bytes {
                    record_failure(
                        &inner,
                        MediaError::new(
                            MediaErrorCode::FileTooLarge,
                            "le média dépasse la taille maximale autorisée pendant le flux",
                        ),
                    );
                    break;
                }
                if let Err(error) = file.write_all(&chunk).await {
                    if !inner.aborted.load(Ordering::Acquire) {
                        record_failure(
                            &inner,
                            MediaError::from_io(
                                MediaErrorCode::DownloadFailed,
                                "écriture du fichier spool progressif",
                                &error,
                            ),
                        );
                    }
                    break;
                }
                inner.state.send_replace(StreamState {
                    received: next,
                    finished: false,
                });
            }
            Ok(None) => {
                inner.completed.store(true, Ordering::Release);
                break;
            }
            Err(error) => {
                if !inner.aborted.load(Ordering::Acquire) {
                    record_failure(&inner, http::request_error(error));
                }
                break;
            }
        }
    }
    let received = inner.received();
    inner.state.send_replace(StreamState {
        received,
        finished: true,
    });
}

/// Enregistre l'échec du flux tel que les lecteurs le verront.
fn record_failure(inner: &Inner, error: MediaError) {
    tracing::debug!(%error, "flux MP4 progressif interrompu");
    let _previous = inner.failure.set(error);
}

/// En-tête MP4 analysé depuis les octets déjà reçus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedHead {
    duration_cs: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
}

/// Boîte MP4 de premier niveau occupée par l'en-tête.
#[derive(Debug, Clone, Copy)]
struct BoxHeader {
    kind: [u8; 4],
    header_len: usize,
    size: u64,
}

/// Analyse un en-tête MP4 direct, ou rend `None` tant qu'il est incomplet.
fn parse_mp4_head(bytes: &[u8]) -> MediaResult<Option<ParsedHead>> {
    let Some(first) = read_box_header(bytes, 0)? else {
        return Ok(None);
    };
    if &first.kind != b"ftyp" {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            "MP4 attendu mais la première boîte n'est pas ftyp",
        ));
    }

    let mut cursor = 0usize;
    loop {
        let Some(header) = read_box_header(bytes, cursor)? else {
            return Ok(None);
        };
        match &header.kind {
            b"mdat" => return Err(moov_after_mdat()),
            b"moov" => {
                let Some(end) = box_end(bytes, cursor, &header)? else {
                    return Ok(None);
                };
                return Ok(Some(parse_moov(&bytes[cursor + header.header_len..end])?));
            }
            _ => {
                let Some(end) = box_end(bytes, cursor, &header)? else {
                    return Ok(None);
                };
                cursor = end;
            }
        }
    }
}

/// Analyse le contenu d'une boîte `moov` complète.
fn parse_moov(payload: &[u8]) -> MediaResult<ParsedHead> {
    let mut parsed = ParsedHead {
        duration_cs: None,
        width: None,
        height: None,
    };
    let mut cursor = 0usize;
    let mut track_seen = false;
    while cursor < payload.len() {
        let Some(header) = read_box_header(payload, cursor)? else {
            break;
        };
        let Some(end) = box_end(payload, cursor, &header)? else {
            break;
        };
        match &header.kind {
            b"mvhd" if parsed.duration_cs.is_none() => {
                parsed.duration_cs = parse_mvhd(&payload[cursor + header.header_len..end])?;
            }
            b"trak" if !track_seen => {
                track_seen = true;
                let (width, height) = parse_trak(&payload[cursor + header.header_len..end])?;
                parsed.width = width;
                parsed.height = height;
            }
            _ => {}
        }
        cursor = end;
    }
    Ok(parsed)
}

/// Lit la durée d'une boîte `mvhd`.
fn parse_mvhd(payload: &[u8]) -> MediaResult<Option<i64>> {
    let Some(version) = payload.first().copied() else {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            "boîte mvhd tronquée (version absente)",
        ));
    };
    let (timescale_at, duration_at) = match version {
        0 => (12, 16),
        1 => (20, 24),
        other => {
            return Err(MediaError::new(
                MediaErrorCode::InvalidMedia,
                format!("version de mvhd inconnue ({other})"),
            ));
        }
    };
    let Some(timescale) = read_u32_at(payload, timescale_at) else {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            "boîte mvhd tronquée (échelle de temps absente)",
        ));
    };
    let duration = if version == 0 {
        match read_u32_at(payload, duration_at) {
            Some(value) => u64::from(value),
            None => {
                return Err(MediaError::new(
                    MediaErrorCode::InvalidMedia,
                    "boîte mvhd tronquée (durée absente)",
                ));
            }
        }
    } else {
        match read_u64_at(payload, duration_at) {
            Some(value) => value,
            None => {
                return Err(MediaError::new(
                    MediaErrorCode::InvalidMedia,
                    "boîte mvhd tronquée (durée absente)",
                ));
            }
        }
    };
    Ok(duration_centiseconds(duration, timescale))
}

/// Lit les dimensions de la première piste via sa boîte `tkhd`.
fn parse_trak(payload: &[u8]) -> MediaResult<(Option<i64>, Option<i64>)> {
    let mut cursor = 0usize;
    while cursor < payload.len() {
        let Some(header) = read_box_header(payload, cursor)? else {
            break;
        };
        let Some(end) = box_end(payload, cursor, &header)? else {
            break;
        };
        if &header.kind == b"tkhd" {
            return parse_tkhd(&payload[cursor + header.header_len..end]);
        }
        cursor = end;
    }
    Ok((None, None))
}

/// Lit la largeur et la hauteur 16.16 d'une boîte `tkhd`.
fn parse_tkhd(payload: &[u8]) -> MediaResult<(Option<i64>, Option<i64>)> {
    let Some(version) = payload.first().copied() else {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            "boîte tkhd tronquée (version absente)",
        ));
    };
    let (width_at, height_at) = match version {
        0 => (76, 80),
        1 => (88, 92),
        other => {
            return Err(MediaError::new(
                MediaErrorCode::InvalidMedia,
                format!("version de tkhd inconnue ({other})"),
            ));
        }
    };
    let (Some(width), Some(height)) = (
        read_u32_at(payload, width_at),
        read_u32_at(payload, height_at),
    ) else {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            "boîte tkhd tronquée (dimensions absentes)",
        ));
    };
    Ok((fixed_point_dimension(width), fixed_point_dimension(height)))
}

/// Convertit une dimension fixe 16.16 en pixels, `0` valant « inconnue ».
fn fixed_point_dimension(raw: u32) -> Option<i64> {
    if raw == 0 {
        None
    } else {
        Some(i64::from(raw >> 16))
    }
}

/// Convertit une durée et une échelle de temps en centièmes arrondis.
fn duration_centiseconds(duration: u64, timescale: u32) -> Option<i64> {
    if timescale == 0 {
        return None;
    }
    let scale = u128::from(timescale);
    let centiseconds = (u128::from(duration) * 100 + scale / 2) / scale;
    Some(i64::try_from(centiseconds).unwrap_or(i64::MAX))
}

/// Lit l'en-tête d'une boîte à `offset`, ou rend `None` s'il est incomplet.
fn read_box_header(bytes: &[u8], offset: usize) -> MediaResult<Option<BoxHeader>> {
    let Some(header) = bytes.get(offset..offset.saturating_add(8)) else {
        return Ok(None);
    };
    let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let kind = [header[4], header[5], header[6], header[7]];
    if size == 0 {
        return Ok(None);
    }
    if size == 1 {
        let Some(large) = bytes.get(offset.saturating_add(8)..offset.saturating_add(16)) else {
            return Ok(None);
        };
        let large = u64::from_be_bytes([
            large[0], large[1], large[2], large[3], large[4], large[5], large[6], large[7],
        ]);
        if large < 16 {
            return Err(MediaError::new(
                MediaErrorCode::InvalidMedia,
                "boîte MP4 de taille invalide (largesize < 16)",
            ));
        }
        return Ok(Some(BoxHeader {
            kind,
            header_len: 16,
            size: large,
        }));
    }
    if size < 8 {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            "boîte MP4 de taille invalide (size < 8)",
        ));
    }
    Ok(Some(BoxHeader {
        kind,
        header_len: 8,
        size: u64::from(size),
    }))
}

/// Rend la fin d'une boîte, ou `None` si ses octets ne sont pas tous reçus.
fn box_end(bytes: &[u8], offset: usize, header: &BoxHeader) -> MediaResult<Option<usize>> {
    let Some(size) = usize::try_from(header.size).ok() else {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            "boîte MP4 de taille invalide (taille hors limites)",
        ));
    };
    let Some(end) = offset.checked_add(size) else {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            "boîte MP4 de taille invalide (taille hors limites)",
        ));
    };
    if end > bytes.len() {
        return Ok(None);
    }
    Ok(Some(end))
}

/// Lit un entier 32 bits si ses quatre octets sont présents.
fn read_u32_at(payload: &[u8], offset: usize) -> Option<u32> {
    let bytes = payload.get(offset..offset.saturating_add(4))?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Lit un entier 64 bits si ses huit octets sont présents.
fn read_u64_at(payload: &[u8], offset: usize) -> Option<u64> {
    let bytes = payload.get(offset..offset.saturating_add(8))?;
    Some(u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

/// Accepte les essences MP4 directes, paramètres `codecs` compris.
fn is_streamable_mp4(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or_default().trim();
    essence.eq_ignore_ascii_case("video/mp4") || essence.eq_ignore_ascii_case("application/mp4")
}

/// Lit la longueur déclarée par le serveur, si elle est présente.
fn declared_content_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// Erreur d'une source qui ne peut pas être lue en flux.
fn unsupported(message: impl Into<String>) -> MediaError {
    MediaError::new(MediaErrorCode::UnsupportedSource, message)
}

/// Erreur d'un MP4 dont l'index est placé après les données.
fn moov_after_mdat() -> MediaError {
    MediaError::new(
        MediaErrorCode::UnsupportedSource,
        "MP4 non optimisé pour la lecture en flux (moov après mdat)",
    )
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::trivially_copy_pass_by_ref
)]
mod tests {
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio::sync::oneshot;

    use super::*;

    fn test_head() -> ProgressiveHead {
        ProgressiveHead {
            content_type: "video/mp4".to_owned(),
            total_bytes: Some(12),
            duration_cs: Some(1200),
            width: Some(640),
            height: Some(360),
        }
    }

    fn test_stream(
        dir: &Path,
        contents: &[u8],
        received: u64,
        finished: bool,
        failure: Option<&str>,
    ) -> ProgressiveStream {
        let path = dir.join("progressive-test.mp4");
        std::fs::write(&path, contents).expect("écriture du fichier spool de test");
        ProgressiveStream::from_test_parts(
            path,
            test_head(),
            received,
            finished,
            failure.map(str::to_owned),
        )
    }

    fn publish(stream: &ProgressiveStream, received: u64, finished: bool) {
        stream
            .inner
            .state
            .send_replace(StreamState { received, finished });
    }

    fn box_bytes(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len().saturating_add(8)).expect("taille de boîte");
        let mut bytes = Vec::with_capacity(usize::try_from(size).expect("taille de boîte"));
        bytes.extend_from_slice(&size.to_be_bytes());
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn large_box_bytes(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u64::try_from(payload.len().saturating_add(16)).expect("taille de boîte");
        let mut bytes = Vec::with_capacity(usize::try_from(size).expect("taille de boîte"));
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(&size.to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }

    fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
        bytes[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
    }

    fn mvhd_payload(version: u8, timescale: u32, duration: u64) -> Vec<u8> {
        match version {
            0 => {
                let mut payload = vec![0u8; 20];
                payload[0] = 0;
                write_u32(&mut payload, 12, timescale);
                write_u32(
                    &mut payload,
                    16,
                    u32::try_from(duration).expect("durée version 0"),
                );
                payload
            }
            _ => {
                let mut payload = vec![0u8; 32];
                payload[0] = 1;
                write_u32(&mut payload, 20, timescale);
                write_u64(&mut payload, 24, duration);
                payload
            }
        }
    }

    fn tkhd_payload(version: u8, width: u32, height: u32) -> Vec<u8> {
        match version {
            0 => {
                let mut payload = vec![0u8; 84];
                write_u32(&mut payload, 76, width);
                write_u32(&mut payload, 80, height);
                payload
            }
            _ => {
                let mut payload = vec![0u8; 96];
                payload[0] = 1;
                write_u32(&mut payload, 88, width);
                write_u32(&mut payload, 92, height);
                payload
            }
        }
    }

    fn ftyp() -> Vec<u8> {
        box_bytes(b"ftyp", b"isom\0\0\0\0isom")
    }

    fn mvhd_box(version: u8, timescale: u32, duration: u64) -> Vec<u8> {
        box_bytes(b"mvhd", &mvhd_payload(version, timescale, duration))
    }

    fn moov_bytes(
        version: u8,
        timescale: u32,
        duration: u64,
        track: Option<(u32, u32)>,
    ) -> Vec<u8> {
        let mut payload = mvhd_box(version, timescale, duration);
        if let Some((width, height)) = track {
            let tkhd = box_bytes(b"tkhd", &tkhd_payload(version, width, height));
            payload.extend_from_slice(&box_bytes(b"trak", &tkhd));
        }
        box_bytes(b"moov", &payload)
    }

    #[test]
    fn parse_accepts_moov_before_mdat() {
        let bytes = [
            ftyp(),
            moov_bytes(0, 600, 1200, None),
            box_bytes(b"mdat", b"donnees"),
        ]
        .concat();

        let parsed = parse_mp4_head(&bytes)
            .expect("en-tête valide")
            .expect("en-tête complet");

        assert_eq!(parsed.duration_cs, Some(200));
        assert_eq!((parsed.width, parsed.height), (None, None));
    }

    #[test]
    fn parse_refuses_mdat_before_moov() {
        let bytes = [
            ftyp(),
            box_bytes(b"mdat", b"donnees"),
            moov_bytes(0, 600, 1200, None),
        ]
        .concat();

        let error = parse_mp4_head(&bytes).expect_err("mdat avant moov");

        assert!(error.is(MediaErrorCode::UnsupportedSource));
        assert!(error.message().contains("moov après mdat"));

        let without_moov = [ftyp(), box_bytes(b"mdat", b"donnees")].concat();
        let error = parse_mp4_head(&without_moov).expect_err("mdat avant moov");
        assert!(error.message().contains("moov après mdat"));
    }

    #[test]
    fn parse_refuses_a_missing_ftyp() {
        let bytes = moov_bytes(0, 600, 1200, None);

        let error = parse_mp4_head(&bytes).expect_err("ftyp absent");

        assert!(error.is(MediaErrorCode::InvalidMedia));
        assert!(error.message().contains("ftyp"));
    }

    #[test]
    fn parse_waits_for_an_incomplete_header() {
        let complete = [
            ftyp(),
            moov_bytes(0, 600, 1200, Some((640 << 16, 360 << 16))),
        ]
        .concat();

        assert!(parse_mp4_head(&complete[..3])
            .expect("préfixe partiel")
            .is_none());
        assert!(parse_mp4_head(&complete[..complete.len() - 4])
            .expect("moov partiel")
            .is_none());
    }

    #[test]
    fn parse_reads_the_duration_of_both_mvhd_versions() {
        let version_0 = [ftyp(), moov_bytes(0, 600, 1200, None)].concat();
        let parsed = parse_mp4_head(&version_0)
            .expect("en-tête version 0")
            .expect("en-tête complet");
        assert_eq!(parsed.duration_cs, Some(200));

        let version_1 = [ftyp(), moov_bytes(1, 90_000, 5_400_000, None)].concat();
        let parsed = parse_mp4_head(&version_1)
            .expect("en-tête version 1")
            .expect("en-tête complet");
        assert_eq!(parsed.duration_cs, Some(6000));
    }

    #[test]
    fn parse_reads_the_first_track_dimensions() {
        let version_0 = [
            ftyp(),
            moov_bytes(0, 600, 1200, Some((640 << 16, 360 << 16))),
            box_bytes(b"mdat", b"donnees"),
        ]
        .concat();
        let parsed = parse_mp4_head(&version_0)
            .expect("en-tête version 0")
            .expect("en-tête complet");
        assert_eq!((parsed.width, parsed.height), (Some(640), Some(360)));

        let version_1 = [
            ftyp(),
            moov_bytes(1, 600, 1200, Some((1280 << 16, 720 << 16))),
        ]
        .concat();
        let parsed = parse_mp4_head(&version_1)
            .expect("en-tête version 1")
            .expect("en-tête complet");
        assert_eq!((parsed.width, parsed.height), (Some(1280), Some(720)));

        let unknown = [ftyp(), moov_bytes(0, 600, 1200, Some((0, 0)))].concat();
        let parsed = parse_mp4_head(&unknown)
            .expect("en-tête sans dimensions")
            .expect("en-tête complet");
        assert_eq!((parsed.width, parsed.height), (None, None));
    }

    #[test]
    fn parse_handles_64_bit_box_sizes() {
        let moov = large_box_bytes(b"moov", &mvhd_box(0, 1000, 2500));
        let bytes = [ftyp(), moov].concat();

        let parsed = parse_mp4_head(&bytes)
            .expect("en-tête 64 bits")
            .expect("en-tête complet");

        assert_eq!(parsed.duration_cs, Some(250));
    }

    #[test]
    fn parse_refuses_invalid_box_sizes() {
        let mut too_small = Vec::new();
        too_small.extend_from_slice(&4u32.to_be_bytes());
        too_small.extend_from_slice(b"ftyp");
        let error = parse_mp4_head(&too_small).expect_err("boîte trop courte");
        assert!(error.is(MediaErrorCode::InvalidMedia));
        assert!(error.message().contains("size < 8"));

        let mut bad_large = Vec::new();
        bad_large.extend_from_slice(&1u32.to_be_bytes());
        bad_large.extend_from_slice(b"ftyp");
        bad_large.extend_from_slice(&8u64.to_be_bytes());
        let error = parse_mp4_head(&bad_large).expect_err("largesize invalide");
        assert!(error.is(MediaErrorCode::InvalidMedia));
        assert!(error.message().contains("largesize < 16"));
    }

    #[test]
    fn content_type_accepts_mp4_essences_only() {
        assert!(is_streamable_mp4("video/mp4"));
        assert!(is_streamable_mp4("Video/MP4; codecs=avc1"));
        assert!(is_streamable_mp4("application/mp4"));
        assert!(!is_streamable_mp4("video/webm"));
        assert!(!is_streamable_mp4(""));
    }

    #[tokio::test]
    async fn read_at_returns_the_requested_window() {
        let dir = TempDir::new().expect("dossier temporaire");
        let stream = test_stream(dir.path(), b"abcdefghijkl", 12, true, None);

        assert_eq!(
            stream.read_at(2, 5).await.expect("lecture couverte"),
            b"cdefg"
        );
        assert_eq!(
            stream
                .read_at(10, 8)
                .await
                .expect("lecture en fin de fichier"),
            b"kl"
        );
        assert_eq!(stream.received_bytes(), 12);
    }

    #[tokio::test]
    async fn read_at_waits_for_new_bytes() {
        let dir = TempDir::new().expect("dossier temporaire");
        let stream = Arc::new(test_stream(dir.path(), b"abcd", 0, false, None));
        let (sender, mut receiver) = oneshot::channel();
        let reader = {
            let stream = Arc::clone(&stream);
            tokio::spawn(async move {
                let _sent = sender.send(stream.read_at(0, 4).await);
            })
        };

        let pending = tokio::time::timeout(Duration::from_millis(30), &mut receiver).await;
        assert!(
            pending.is_err(),
            "read_at ne doit pas rendre la main avant les octets"
        );

        publish(&stream, 4, false);
        let bytes = tokio::time::timeout(Duration::from_secs(5), receiver)
            .await
            .expect("réveil du lecteur")
            .expect("canal de résultat")
            .expect("lecture");
        assert_eq!(bytes, b"abcd");
        reader.await.expect("tâche de lecture");
    }

    #[tokio::test]
    async fn read_at_returns_empty_at_the_end() {
        let dir = TempDir::new().expect("dossier temporaire");
        let stream = test_stream(dir.path(), b"abc", 3, true, None);

        assert!(stream.read_at(3, 2).await.expect("fin du flux").is_empty());
        assert!(stream
            .read_at(9, 2)
            .await
            .expect("au-delà du fichier")
            .is_empty());
    }

    #[tokio::test]
    async fn read_at_serves_covered_bytes_before_failure() {
        let dir = TempDir::new().expect("dossier temporaire");
        let stream = test_stream(dir.path(), b"abcde", 5, true, Some("réseau interrompu"));

        assert_eq!(stream.read_at(0, 3).await.expect("octets couverts"), b"abc");

        let error = stream
            .read_at(5, 3)
            .await
            .expect_err("offset non couvert par l'échec");
        assert!(error.is(MediaErrorCode::DownloadFailed));
        assert!(error.message().contains("réseau interrompu"));
    }

    #[tokio::test]
    async fn finish_waits_for_the_stream_end() {
        let dir = TempDir::new().expect("dossier temporaire");
        let stream = Arc::new(test_stream(dir.path(), b"abcdef", 4, false, None));
        let waiter = {
            let stream = Arc::clone(&stream);
            tokio::spawn(async move { stream.finish().await })
        };

        publish(&stream, 6, false);
        assert!(!waiter.is_finished());

        stream.inner.completed.store(true, Ordering::Release);
        publish(&stream, 6, true);
        let total = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("fin du flux")
            .expect("tâche de fin")
            .expect("total reçu");
        assert_eq!(total, 6);
    }

    #[tokio::test]
    async fn finish_returns_the_received_total() {
        let dir = TempDir::new().expect("dossier temporaire");
        let stream = test_stream(dir.path(), b"abcdef", 6, true, None);

        assert_eq!(stream.finish().await.expect("fin du flux"), 6);
        assert!(stream.is_finished());
        assert!(stream.failure().is_none());
    }

    #[tokio::test]
    async fn finish_reports_the_stream_failure() {
        let dir = TempDir::new().expect("dossier temporaire");
        let stream = test_stream(dir.path(), b"abcde", 5, true, Some("réseau interrompu"));

        let error = stream.finish().await.expect_err("échec du flux");

        assert!(error.is(MediaErrorCode::DownloadFailed));
        assert!(error.message().contains("réseau interrompu"));
        assert_eq!(stream.failure().as_deref(), Some("réseau interrompu"));
    }

    #[tokio::test]
    async fn abort_is_idempotent_and_removes_the_spool() {
        let dir = TempDir::new().expect("dossier temporaire");
        let spool = dir.path().join("progressive-test.mp4");
        let stream = test_stream(dir.path(), b"abcdef", 2, false, None);
        assert!(spool.exists());

        stream.abort();
        stream.abort();

        assert!(!spool.exists());
        assert!(stream.is_finished());
        assert!(stream
            .read_at(0, 4)
            .await
            .expect("lecture après abandon")
            .is_empty());
        let error = stream.finish().await.expect_err("flux abandonné");
        assert!(error.message().contains("flux progressif interrompu"));
    }
}
