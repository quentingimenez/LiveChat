//! Orchestration du pipeline d'ingestion média.
//!
//! Le pipeline enchaîne : résolution de la source, téléchargement borné,
//! normalisation (probe + transcode) et publication dans le stockage
//! content-addressed. La concurrence est limitée par un sémaphore
//! (`MEDIA_MAX_CONCURRENT_INGESTIONS`, défaut 2) comme l'exige l'audit S10.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

use lc_domain::MediaKind;

use crate::compose::{self, ComposePlan, ComposeRecipe, ComposeSource};
use crate::config::MediaConfig;
use crate::download::{self, DownloadResult};
use crate::edit::{self, EditPlan, EditRecipe, EditSource};
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::guard;
use crate::probe::{self, ProbeInfo};
use crate::resolve::{self, ResolvedMedia};
use crate::source::{self, kind_from_mime, mime_from_extension, MediaSource, SourceKind};
use crate::storage::MediaStorage;
use crate::transcode::{self, NormalizedMedia};

/// Résultat complet d'une ingestion réussie.
#[derive(Clone, Debug)]
pub struct IngestedMedia {
    /// Source normalisée (URL canonique + hash).
    pub source: MediaSource,
    /// Métadonnées de résolution, si la source a pu être résolue.
    pub resolved: Option<ResolvedMedia>,
    /// Fichier effectivement téléchargé (dans un répertoire temporaire).
    pub download: DownloadResult,
    /// Média normalisé persisté dans le stockage média.
    pub normalized: NormalizedMedia,
}

impl IngestedMedia {
    /// Removes the other stored variants of its source: a file of another
    /// extension left by an earlier conversion. Covers stay. Best effort: a
    /// failure is logged.
    ///
    /// Called once nothing points at them any more: never before the media
    /// that replaces them is published (audit A4-007).
    pub fn remove_replaced_variants(&self) {
        let path = &self.normalized.storage_path;
        let Some(root) = path.parent() else {
            return;
        };
        let storage = MediaStorage::from_root(root.to_path_buf());
        match storage.remove_other_variants(&self.source.source_hash, path) {
            Ok(0) => {}
            Ok(removed) => {
                tracing::debug!(
                    source_hash = %self.source.source_hash,
                    removed,
                    "anciennes variantes média supprimées"
                );
            }
            Err(error) => {
                tracing::warn!(
                    source_hash = %self.source.source_hash,
                    "nettoyage des anciennes variantes impossible : {error}"
                );
            }
        }
    }
}

/// A converted media that is not published yet.
///
/// Its files sit in the storage root under names of their own (see
/// [`MediaStorage::unpublished_base_path`]): the stored media of the same
/// source keeps playing while the caller decides. [`Self::publish`] gives them
/// their published names; dropped unpublished, they are removed.
///
/// It holds the lock of its source ([`lock_source_hash`]) from the start of
/// the conversion until it is dropped: another ingestion of the media waits,
/// the purge does not remove it, and the cache eviction leaves it alone
/// ([`try_lock_source_hash`]) while the caller switches its row. A caller
/// whose row bears another hash takes that lock too with [`Self::lock_row`].
#[derive(Debug)]
pub struct StagedMedia {
    /// The conversion, with the paths of the unpublished files.
    ingested: IngestedMedia,
    /// Base of the published names: `<root>/<hash>`.
    published_base: PathBuf,
    /// Set once the files have their published names.
    published: bool,
    /// The lock of the source: released when this value is dropped, and for
    /// a moment by [`Self::lock_row`] when it must come second.
    source_lock: Option<OwnedMutexGuard<()>>,
}

impl StagedMedia {
    /// The conversion, with the paths of the unpublished files.
    pub fn ingested(&self) -> &IngestedMedia {
        &self.ingested
    }

    /// Size of the converted media in bytes.
    pub fn size_bytes(&self) -> u64 {
        self.ingested.normalized.size_bytes
    }

    /// Takes the lock of the row the caller is about to write, when that row
    /// bears another hash than the media (a short link the caller could not
    /// follow, and the pipeline could). `None` for the same hash: its lock is
    /// already held. To call before [`Self::publish`].
    ///
    /// Two locks are always taken in the order of their hashes, so two
    /// ingestions that need the same pair never wait for each other. When
    /// the lock of the media comes second, it is let go and taken again
    /// after the other: nothing is published yet, and another ingestion of
    /// the media that slips in simply publishes before this one.
    pub async fn lock_row(&mut self, row_hash: &str) -> Option<OwnedMutexGuard<()>> {
        let media_hash = self.ingested.source.source_hash.clone();
        match row_hash.cmp(media_hash.as_str()) {
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(lock_source_hash(row_hash).await),
            std::cmp::Ordering::Less => {
                self.source_lock = None;
                let row_lock = lock_source_hash(row_hash).await;
                self.source_lock = Some(lock_source_hash(&media_hash).await);
                Some(row_lock)
            }
        }
    }

    /// Gives the files their published names, in place of the stored files of
    /// the same names: the media of the source changes here. The other
    /// variants stay (see [`IngestedMedia::remove_replaced_variants`]).
    ///
    /// Called once. The lock of the source stays held until this value is
    /// dropped: the caller points its row at the files first. A cover that
    /// cannot be published is dropped: the media goes without it.
    pub fn publish(&mut self) -> MediaResult<IngestedMedia> {
        let media = self
            .published_base
            .with_extension(extension_of(&self.ingested.normalized.storage_path));
        MediaStorage::commit_file(&self.ingested.normalized.storage_path, &media)?;
        self.ingested.normalized.storage_path = media;
        self.published = true;
        if let Some(cover) = self.ingested.normalized.cover.take() {
            let mut extension = std::ffi::OsString::from("cover.");
            extension.push(extension_of(&cover.storage_path));
            let published = self.published_base.with_extension(extension);
            match MediaStorage::commit_file(&cover.storage_path, &published) {
                Ok(()) => {
                    self.ingested.normalized.cover = Some(transcode::NormalizedCover {
                        storage_path: published,
                        ..cover
                    });
                }
                Err(error) => {
                    tracing::warn!(
                        source_hash = %self.ingested.source.source_hash,
                        "pochette non publiée : {error}"
                    );
                }
            }
        }
        Ok(self.ingested.clone())
    }

    /// Publishes for a caller that has no row to switch first, then removes
    /// the variants it replaces, before the lock of the source is released.
    pub fn publish_replacing(mut self) -> MediaResult<IngestedMedia> {
        let ingested = self.publish()?;
        ingested.remove_replaced_variants();
        Ok(ingested)
    }
}

impl Drop for StagedMedia {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let normalized = &self.ingested.normalized;
        let cover = normalized.cover.as_ref().map(|cover| &cover.storage_path);
        for path in std::iter::once(&normalized.storage_path).chain(cover) {
            // Best effort, like a failed publication: a file left here is an
            // orphan that the purge removes after its grace period.
            let _removed = std::fs::remove_file(path);
        }
    }
}

/// Extension of a converted file (`mp4`, `jpg`…), empty if it has none.
fn extension_of(path: &Path) -> &std::ffi::OsStr {
    path.extension().unwrap_or_default()
}

/// An edit rendered to a temporary file, removed when this value is dropped.
#[derive(Debug)]
pub struct RenderedEdit {
    /// Temporary directory holding the file.
    _directory: tempfile::TempDir,
    /// Path of the rendered file.
    pub path: PathBuf,
    /// SHA-256 of the rendered file (lowercase hex).
    pub content_sha256: String,
    /// The plan that was applied.
    pub plan: EditPlan,
}

/// A montage rendered to a temporary file, removed when this value is dropped.
#[derive(Debug)]
pub struct RenderedCompose {
    /// Temporary directory holding the file.
    _directory: tempfile::TempDir,
    /// Path of the rendered file.
    pub path: PathBuf,
    /// SHA-256 of the rendered file (lowercase hex).
    pub content_sha256: String,
    /// The plan that was applied.
    pub plan: ComposePlan,
}

/// Limiteur de concurrence du pipeline d'ingestion.
#[derive(Clone, Debug)]
pub struct IngestLimiter {
    semaphore: Arc<Semaphore>,
}

impl IngestLimiter {
    /// Crée un limiteur autorisant `max_concurrent` ingestions simultanées.
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
        }
    }

    /// Construit le limiteur depuis la configuration média.
    pub fn from_config(config: &MediaConfig) -> Self {
        Self::new(config.download.max_concurrent_ingestions)
    }

    /// Nombre de permits immédiatement disponibles.
    pub fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }

    /// Acquiert un permit (attend si la limite est atteinte).
    pub async fn acquire(&self) -> MediaResult<OwnedSemaphorePermit> {
        self.semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| {
                MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("limiteur d'ingestion indisponible : {error}"),
                )
            })
    }
}

/// Verrous single-flight par hash de source : deux ingestions concurrentes du
/// même média sont sérialisées pour éviter des écritures concurrentes dans le
/// stockage content-addressed (audit A4-007).
static SOURCE_LOCKS: OnceLock<StdMutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

/// Acquiert le verrou single-flight d'un `source_hash`.
///
/// Les purges de stockage doivent prendre ce même verrou avant de supprimer le
/// fichier d'un asset `READY` expiré : une ingestion concurrente du même média
/// pourrait sinon publier puis voir ses fichiers supprimés (AUD-V2-S-004).
pub async fn lock_source_hash(source_hash: &str) -> OwnedMutexGuard<()> {
    source_lock(source_hash).lock_owned().await
}

/// Takes the lock of a `source_hash` if it is free, without waiting.
///
/// `None` means an ingestion of that media is under way (from its conversion
/// to its publication, see [`StagedMedia`]) or a purge holds it: the cache
/// eviction leaves such a media alone.
pub fn try_lock_source_hash(source_hash: &str) -> Option<OwnedMutexGuard<()>> {
    source_lock(source_hash).try_lock_owned().ok()
}

/// The lock of a `source_hash`, created on first use.
fn source_lock(source_hash: &str) -> Arc<Mutex<()>> {
    let registry = SOURCE_LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut locks = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Purge les verrous qui ne sont plus référencés que par la table.
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    locks
        .entry(source_hash.to_owned())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Pipeline d'ingestion réutilisable (limiteur + configuration).
#[derive(Clone, Debug)]
pub struct MediaPipeline {
    limiter: IngestLimiter,
    config: MediaConfig,
}

/// Refuse une vidéo dont la durée dépasse `config.video.max_duration_sec`.
///
/// Un seul point d'application : le plafond vaut pour les URL et les envois
/// locaux, après la sonde et avant toute normalisation. Audio et images ne
/// sont pas concernés ; une durée inconnue n'est pas comparée.
pub fn enforce_video_duration_limit(
    config: &MediaConfig,
    kind: Option<MediaKind>,
    probed: Option<&ProbeInfo>,
) -> MediaResult<()> {
    let Some(max) = config.video.max_duration_sec else {
        return Ok(());
    };
    if kind != Some(MediaKind::Video) {
        return Ok(());
    }
    let Some(duration) = probed
        .and_then(|probed| probed.duration_sec)
        .filter(|duration| duration.is_finite() && *duration > 0.0)
    else {
        return Ok(());
    };
    if duration <= f64::from(max) {
        return Ok(());
    }
    Err(MediaError::new(
        MediaErrorCode::VideoDurationLimit,
        format!("vidéo trop longue : {duration:.1} s > {max} s (MEDIA_VIDEO_MAX_DURATION_SEC)"),
    ))
}

impl MediaPipeline {
    /// Construit le pipeline.
    pub fn new(config: MediaConfig) -> MediaResult<Self> {
        Ok(Self {
            limiter: IngestLimiter::from_config(&config),
            config,
        })
    }

    /// Configuration utilisée par le pipeline.
    pub fn config(&self) -> &MediaConfig {
        &self.config
    }

    /// Limiteur de concurrence.
    pub fn limiter(&self) -> &IngestLimiter {
        &self.limiter
    }

    /// Échéance absolue de la phase réseau d'une ingestion
    /// ([`crate::config::DownloadConfig::ingest_timeout`]).
    ///
    /// Elle couvre la résolution, la validation de la cible, l'attente du
    /// permis et le téléchargement. La normalisation n'est plus couverte : ses
    /// processus ffmpeg sont bornés par leur budget proportionnel
    /// ([`transcode::transcode_budget`]). Une ingestion locale n'a pas de phase
    /// réseau et n'est donc jamais coupée par cette échéance.
    fn network_deadline(&self) -> tokio::time::Instant {
        tokio::time::Instant::now() + self.config.download.ingest_timeout
    }

    /// Applique l'échéance réseau et produit
    /// [`MediaErrorCode::DownloadTimeout`] au dépassement.
    async fn with_deadline<F, T>(&self, deadline: tokio::time::Instant, future: F) -> MediaResult<T>
    where
        F: std::future::Future<Output = MediaResult<T>>,
    {
        match tokio::time::timeout_at(deadline, future).await {
            Ok(result) => result,
            Err(_elapsed) => Err(MediaError::new(
                MediaErrorCode::DownloadTimeout,
                format!(
                    "l'ingestion a dépassé le délai réseau de {:.1} s",
                    self.config.download.ingest_timeout.as_secs_f64()
                ),
            )),
        }
    }

    /// Ingère une URL brute (résolution de source incluse).
    ///
    /// Seule la phase réseau (résolution + téléchargement) est bornée par
    /// [`crate::config::DownloadConfig::ingest_timeout`] ; la normalisation qui
    /// suit a son propre budget.
    pub async fn ingest_url(&self, raw: &str) -> MediaResult<IngestedMedia> {
        self.stage_url(raw).await?.publish_replacing()
    }

    /// Like [`Self::ingest_url`], without publishing: the stored media of the
    /// source keeps playing until the caller publishes this one.
    pub async fn stage_url(&self, raw: &str) -> MediaResult<StagedMedia> {
        let deadline = self.network_deadline();
        let source = self.resolve_source_bounded(raw, deadline).await?;
        self.stage_source_inner(&source, deadline).await
    }

    /// Résout une URL brute sous l'échéance réseau (cœur de [`Self::ingest_url`]).
    async fn resolve_source_bounded(
        &self,
        raw: &str,
        deadline: tokio::time::Instant,
    ) -> MediaResult<MediaSource> {
        self.with_deadline(deadline, async {
            source::resolve_source(&self.config, raw)
                .await?
                .ok_or_else(|| {
                    MediaError::new(
                        MediaErrorCode::UnsupportedSource,
                        "aucune source média fournie",
                    )
                })
        })
        .await
    }

    /// Ingère une source déjà normalisée.
    ///
    /// La baisse de résolution et le téléchargement sont bornés par
    /// [`crate::config::DownloadConfig::ingest_timeout`] ; la normalisation a
    /// son propre budget.
    pub async fn ingest_source(&self, source: &MediaSource) -> MediaResult<IngestedMedia> {
        let deadline = self.network_deadline();
        self.stage_source_inner(source, deadline)
            .await?
            .publish_replacing()
    }

    /// Corps de [`Self::ingest_source`], avec l'échéance réseau.
    async fn stage_source_inner(
        &self,
        source: &MediaSource,
        deadline: tokio::time::Instant,
    ) -> MediaResult<StagedMedia> {
        match source.source_kind {
            SourceKind::LocalFile | SourceKind::Gtts | SourceKind::Unknown => {
                return Err(MediaError::new(
                    MediaErrorCode::UnsupportedSource,
                    format!(
                        "source média refusée par la politique : {}",
                        source.canonical_url
                    ),
                ));
            }
            SourceKind::YouTube
            | SourceKind::TikTok
            | SourceKind::Twitter
            | SourceKind::Tenor
            | SourceKind::DirectMedia => {}
        }
        let started = std::time::Instant::now();
        let resolved = self
            .with_deadline(deadline, async {
                guard::validate_target(&source.canonical_url).await?;
                Ok::<_, MediaError>(match resolve::resolve_media(&self.config, source).await {
                    Ok(resolved) => Some(resolved),
                    Err(error) => {
                        tracing::debug!(
                            source = %source.canonical_url,
                            "résolution de source ignorée : {error}"
                        );
                        None
                    }
                })
            })
            .await?;
        tracing::info!(
            source_kind = ?source.source_kind,
            resolve_ms = elapsed_ms(started),
            "ingestion : source résolue"
        );
        self.stage_resolved_inner(source, resolved, deadline).await
    }

    /// Ingère une source avec des métadonnées de résolution déjà connues.
    ///
    /// Seule la phase de téléchargement est bornée par
    /// [`crate::config::DownloadConfig::ingest_timeout`] ; la normalisation a
    /// son propre budget.
    pub async fn ingest_resolved(
        &self,
        source: &MediaSource,
        resolved: Option<ResolvedMedia>,
    ) -> MediaResult<IngestedMedia> {
        let deadline = self.network_deadline();
        self.stage_resolved_inner(source, resolved, deadline)
            .await?
            .publish_replacing()
    }

    /// Corps de [`Self::ingest_resolved`], avec l'échéance réseau.
    async fn stage_resolved_inner(
        &self,
        source: &MediaSource,
        resolved: Option<ResolvedMedia>,
        deadline: tokio::time::Instant,
    ) -> MediaResult<StagedMedia> {
        let started = std::time::Instant::now();
        let _permit = self.limiter.acquire().await?;
        let source_lock = lock_source_hash(&source.source_hash).await;
        let wait_ms = elapsed_ms(started);
        let temp_dir = tempfile::TempDir::new().map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "création du dossier temporaire d'ingestion",
                &error,
            )
        })?;
        let step = std::time::Instant::now();
        // Le téléchargement seul reste sous l'échéance réseau ; la
        // normalisation qui suit n'y est plus soumise.
        let download = self
            .with_deadline(
                deadline,
                download::download_source(source, resolved.as_ref(), &self.config, temp_dir.path()),
            )
            .await?;
        let download_ms = elapsed_ms(step);
        let download_bytes = download.size_bytes;
        let step = std::time::Instant::now();
        let staged = self
            .stage_normalized(source, resolved, download, false, false, source_lock)
            .await?;
        tracing::info!(
            source_kind = ?source.source_kind,
            wait_ms,
            download_ms,
            download_bytes,
            normalize_ms = elapsed_ms(step),
            total_ms = elapsed_ms(started),
            "ingestion : média prêt"
        );
        Ok(staged)
    }

    /// Ingests a local file already written to a temporary directory.
    ///
    /// The content SHA-256 is computed here;
    /// [`Self::ingest_local_file_with_hash`] lets a caller that already computed
    /// it while streaming avoid the extra read. The input file is never removed
    /// by the pipeline: cleanup remains the caller's responsibility.
    pub async fn ingest_local_file(
        &self,
        path: &Path,
        original_filename: &str,
        content_type_hint: Option<&str>,
    ) -> MediaResult<IngestedMedia> {
        let size_bytes = local_file_size(path).await?;
        if size_bytes > self.config.download.max_size_bytes {
            return Err(MediaError::new(
                MediaErrorCode::FileTooLarge,
                "le média dépasse la taille maximale autorisée",
            ));
        }
        let content_sha256 = hash_local_file(path).await?;
        self.ingest_local_file_with_hash(
            path,
            original_filename,
            content_type_hint,
            &content_sha256,
        )
        .await
    }

    /// Variant of [`Self::ingest_local_file`] with the SHA-256 digest already
    /// known (lowercase hex computed over the content).
    pub async fn ingest_local_file_with_hash(
        &self,
        path: &Path,
        original_filename: &str,
        content_type_hint: Option<&str>,
        content_sha256: &str,
    ) -> MediaResult<IngestedMedia> {
        self.stage_local_file_with_hash(path, original_filename, content_type_hint, content_sha256)
            .await?
            .publish_replacing()
    }

    /// Like [`Self::ingest_local_file_with_hash`], without publishing: the
    /// stored media of the source keeps playing until the caller publishes
    /// this one.
    pub async fn stage_local_file_with_hash(
        &self,
        path: &Path,
        original_filename: &str,
        content_type_hint: Option<&str>,
        content_sha256: &str,
    ) -> MediaResult<StagedMedia> {
        self.stage_local(
            path,
            original_filename,
            content_type_hint,
            content_sha256,
            false,
        )
        .await
    }

    /// Ingests a file rendered by [`Self::render_edit`].
    ///
    /// Same as [`Self::ingest_local_file_with_hash`], without the loudness
    /// normalization: the source was already normalized, and normalizing again
    /// would undo a volume change and encode an audio a second time.
    pub async fn ingest_edited_file_with_hash(
        &self,
        path: &Path,
        original_filename: &str,
        content_type_hint: Option<&str>,
        content_sha256: &str,
    ) -> MediaResult<IngestedMedia> {
        self.stage_edited_file_with_hash(path, original_filename, content_type_hint, content_sha256)
            .await?
            .publish_replacing()
    }

    /// Like [`Self::ingest_edited_file_with_hash`], without publishing.
    pub async fn stage_edited_file_with_hash(
        &self,
        path: &Path,
        original_filename: &str,
        content_type_hint: Option<&str>,
        content_sha256: &str,
    ) -> MediaResult<StagedMedia> {
        self.stage_local(
            path,
            original_filename,
            content_type_hint,
            content_sha256,
            true,
        )
        .await
    }

    /// Applies an edit recipe to a stored media and writes the result to a
    /// temporary file.
    ///
    /// The file is probed first: the recipe is validated against its real
    /// duration and streams. An ingestion permit is held while ffmpeg runs and
    /// released before returning, so the caller can ingest the result.
    pub async fn render_edit(
        &self,
        input: &Path,
        kind: MediaKind,
        recipe: &EditRecipe,
    ) -> MediaResult<RenderedEdit> {
        let permit = self.limiter.acquire().await?;
        let probed = probe::probe(&self.config.tools.ffprobe, input, probe::PROBE_TIMEOUT).await?;
        let source = EditSource {
            kind,
            duration_sec: probed.duration_sec.unwrap_or(0.0),
            has_audio: probed.has_audio,
            width: probed.width,
            height: probed.height,
        };
        let plan = recipe.plan(&source).map_err(edit::recipe_error)?;
        let directory = tempfile::TempDir::new().map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::TranscodeFailed,
                "création du dossier temporaire d'édition",
                &error,
            )
        })?;
        let overlay = match recipe.overlay.as_ref().filter(|_| plan.overlay) {
            Some(annotation) => {
                let bytes = edit::decode_overlay(&annotation.png).map_err(edit::recipe_error)?;
                let overlay = directory.path().join("annotations.png");
                tokio::fs::write(&overlay, bytes).await.map_err(|error| {
                    MediaError::from_io(
                        MediaErrorCode::TranscodeFailed,
                        "écriture des annotations de l'édition",
                        &error,
                    )
                })?;
                Some(overlay)
            }
            None => None,
        };
        let path = directory
            .path()
            .join(format!("edit.{}", plan.output_extension()));
        edit::apply_edit(input, overlay.as_deref(), &path, &plan, &self.config).await?;
        drop(permit);
        let size_bytes = local_file_size(&path).await?;
        if size_bytes > self.config.download.max_size_bytes {
            return Err(MediaError::new(
                MediaErrorCode::FileTooLarge,
                "le média édité dépasse la taille maximale autorisée",
            ));
        }
        let content_sha256 = hash_local_file(&path).await?;
        Ok(RenderedEdit {
            _directory: directory,
            path,
            content_sha256,
            plan,
        })
    }

    /// Renders a montage from stored files to a temporary file.
    ///
    /// Every input is probed first: the recipe is validated against real
    /// durations and streams. An ingestion permit is held while ffmpeg runs and
    /// released before returning, so the caller can ingest the result.
    pub async fn render_compose(
        &self,
        inputs: &[(PathBuf, MediaKind)],
        recipe: &ComposeRecipe,
    ) -> MediaResult<RenderedCompose> {
        let permit = self.limiter.acquire().await?;
        let mut sources = Vec::with_capacity(inputs.len());
        for (path, kind) in inputs {
            let probed =
                probe::probe(&self.config.tools.ffprobe, path, probe::PROBE_TIMEOUT).await?;
            sources.push(ComposeSource {
                path: path.clone(),
                kind: *kind,
                duration_sec: probed.duration_sec.unwrap_or(0.0),
                width: probed.width,
                height: probed.height,
                has_audio: probed.has_audio,
            });
        }
        let plan = recipe
            .plan(&sources, self.config.video.max_height)
            .map_err(compose::recipe_error)?;
        let directory = tempfile::TempDir::new().map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::TranscodeFailed,
                "création du dossier temporaire du montage",
                &error,
            )
        })?;
        let path = directory
            .path()
            .join(format!("montage.{}", plan.output_extension()));
        compose::apply_compose(&sources, &path, &plan, &self.config).await?;
        drop(permit);
        let size_bytes = local_file_size(&path).await?;
        if size_bytes > self.config.download.max_size_bytes {
            return Err(MediaError::new(
                MediaErrorCode::FileTooLarge,
                "le montage dépasse la taille maximale autorisée",
            ));
        }
        let content_sha256 = hash_local_file(&path).await?;
        Ok(RenderedCompose {
            _directory: directory,
            path,
            content_sha256,
            plan,
        })
    }

    /// Shared body of the local-file ingestions.
    ///
    /// A local upload has no network phase: `ingest_timeout` does not bound it.
    /// The normalization is bounded by the proportional budget of each ffmpeg.
    async fn stage_local(
        &self,
        path: &Path,
        original_filename: &str,
        content_type_hint: Option<&str>,
        content_sha256: &str,
        already_normalized: bool,
    ) -> MediaResult<StagedMedia> {
        let source = MediaSource::from_upload(original_filename, content_sha256);
        let started = std::time::Instant::now();
        let _permit = self.limiter.acquire().await?;
        let source_lock = lock_source_hash(&source.source_hash).await;
        let wait_ms = elapsed_ms(started);

        let size_bytes = local_file_size(path).await?;
        if size_bytes > self.config.download.max_size_bytes {
            return Err(MediaError::new(
                MediaErrorCode::FileTooLarge,
                "le média dépasse la taille maximale autorisée",
            ));
        }
        if size_bytes == 0 {
            return Err(MediaError::new(
                MediaErrorCode::InvalidMedia,
                "le fichier téléversé est vide",
            ));
        }

        let header = read_local_header(path).await?;
        if local_file_is_svg(&header, original_filename, content_type_hint) {
            return Err(MediaError::new(
                MediaErrorCode::InvalidMedia,
                "image SVG non supportée : contenu actif, rasterisation requise",
            ));
        }
        let kind = download::sniff_kind(&header)
            .or_else(|| extension_kind(original_filename))
            .or_else(|| content_type_hint.and_then(kind_from_mime))
            .ok_or_else(|| {
                MediaError::new(
                    MediaErrorCode::UnsupportedSource,
                    "format de média non reconnu",
                )
            })?;
        let mime = local_content_type(&header, kind, original_filename, content_type_hint);
        let download = DownloadResult {
            path: path.to_path_buf(),
            kind: Some(kind),
            mime: Some(mime),
            size_bytes,
            source_url: source.canonical_url.clone(),
            title: None,
            text_chars: None,
        };
        let step = std::time::Instant::now();
        let staged = self
            .stage_normalized(
                &source,
                None,
                download,
                true,
                already_normalized,
                source_lock,
            )
            .await?;
        tracing::info!(
            wait_ms,
            upload_bytes = size_bytes,
            normalize_ms = elapsed_ms(step),
            total_ms = elapsed_ms(started),
            "ingestion locale : média prêt"
        );
        Ok(staged)
    }

    /// Normalizes an already available file (download or upload) into the
    /// storage, under names that are not published yet (see [`StagedMedia`]).
    ///
    /// Shared by `ingest_url` and `ingest_local_file`: size checks, canonical
    /// storage root and transcoding. Local uploads allow small raster images;
    /// remote sources keep the stricter guard. The input is never removed here.
    /// `already_normalized` skips the loudness normalization (output of an
    /// edit). `source_lock` is the lock of the source, taken before the
    /// download: the staged media keeps it.
    async fn stage_normalized(
        &self,
        source: &MediaSource,
        resolved: Option<ResolvedMedia>,
        download: DownloadResult,
        local_upload: bool,
        already_normalized: bool,
        source_lock: OwnedMutexGuard<()>,
    ) -> MediaResult<StagedMedia> {
        if download.size_bytes > self.config.download.max_size_bytes {
            return Err(MediaError::new(
                MediaErrorCode::FileTooLarge,
                "le média dépasse la taille maximale autorisée",
            ));
        }
        let storage = MediaStorage::new(&self.config.storage);
        // Fail-closed : une racine média non canonicalisable (absente, lien
        // cassé...) doit faire échouer l'ingestion avant toute écriture.
        let canonical_root = storage.ensure_canonical()?;
        let storage = MediaStorage::from_root(canonical_root);
        let output_base = storage.unpublished_base_path(&source.source_hash);
        let unnormalized_config;
        let config = if already_normalized {
            let mut config = self.config.clone();
            config.video.audio_normalize = false;
            unnormalized_config = config;
            &unnormalized_config
        } else {
            &self.config
        };
        let rendered_gif = already_normalized && download.mime.as_deref() == Some("image/gif");
        if !rendered_gif && config.video.max_duration_sec.is_some() {
            // Le plafond de durée est appliqué ici, après le téléchargement et
            // avant toute normalisation : un seul point couvre l'URL et l'envoi
            // local. Sans plafond configuré, aucun ffprobe supplémentaire.
            let probed = probe::probe(&config.tools.ffprobe, &download.path, probe::PROBE_TIMEOUT)
                .await
                .ok();
            let kind = transcode::detect_kind(download.mime.as_deref(), probed.as_ref());
            enforce_video_duration_limit(config, kind, probed.as_ref())?;
        }
        let normalized = if rendered_gif {
            // An animated GIF has a duration and would be detected as a video
            // (then encoded as a silent MP4): a GIF exported by an edit is
            // kept as the image it was asked to be.
            let probed = probe::probe(&config.tools.ffprobe, &download.path, probe::PROBE_TIMEOUT)
                .await
                .ok();
            transcode::normalize_image(
                &download.path,
                download.mime.as_deref(),
                &output_base,
                probed.as_ref(),
            )?
        } else if local_upload {
            transcode::normalize_local_media(
                &download.path,
                download.mime.as_deref(),
                &output_base,
                config,
            )
            .await?
        } else {
            transcode::normalize_downloaded_media(
                &download.path,
                download.mime.as_deref(),
                &output_base,
                config,
            )
            .await?
        };
        // From here the files are owned: an error below removes them.
        let staged = StagedMedia {
            ingested: IngestedMedia {
                source: source.clone(),
                resolved,
                download,
                normalized,
            },
            published_base: storage.output_base_path(&source.source_hash),
            published: false,
            source_lock: Some(source_lock),
        };
        if staged.size_bytes() > self.config.download.max_size_bytes {
            return Err(MediaError::new(
                MediaErrorCode::FileTooLarge,
                "le média normalisé dépasse la taille maximale autorisée",
            ));
        }
        Ok(staged)
    }
}

/// Size of a local file (media error when unreadable).
async fn local_file_size(path: &Path) -> MediaResult<u64> {
    let metadata = tokio::fs::metadata(path).await.map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "inspection du fichier téléversé",
            &error,
        )
    })?;
    if !metadata.is_file() {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            "le chemin téléversé n'est pas un fichier",
        ));
    }
    Ok(metadata.len())
}

/// Streams a local file to compute its SHA-256 digest.
pub async fn hash_local_file(path: &Path) -> MediaResult<String> {
    let mut file = tokio::fs::File::open(path).await.map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "ouverture du fichier téléversé",
            &error,
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).await.map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "lecture du fichier téléversé",
                &error,
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Reads the leading bytes used for type detection.
async fn read_local_header(path: &Path) -> MediaResult<Vec<u8>> {
    let mut file = tokio::fs::File::open(path).await.map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "ouverture du fichier téléversé",
            &error,
        )
    })?;
    let mut header = vec![0_u8; 32];
    let read = file.read(&mut header).await.map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "lecture de l'en-tête du fichier téléversé",
            &error,
        )
    })?;
    header.truncate(read);
    Ok(header)
}

/// Detects an SVG by signature, extension or MIME hint.
///
/// Recognized bytes win: a PNG named `.svg` remains a raster image.
fn local_file_is_svg(
    header: &[u8],
    original_filename: &str,
    content_type_hint: Option<&str>,
) -> bool {
    if download::sniff_kind(header).is_some() {
        return false;
    }
    let extension_is_svg =
        extension(original_filename).is_some_and(|extension| extension.eq_ignore_ascii_case("svg"));
    let hint_is_svg = content_type_hint.is_some_and(|hint| {
        hint.split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("image/svg+xml")
    });
    if extension_is_svg || hint_is_svg {
        return true;
    }
    let head = String::from_utf8_lossy(header)
        .trim_start()
        .to_ascii_lowercase();
    head.starts_with("<svg")
        || head.starts_with("<!doctype svg")
        || (head.starts_with("<?xml") && head.contains("<svg"))
}

/// Reliable MIME type inferred from bytes, falling back to MIME hint then extension.
fn local_content_type(
    header: &[u8],
    kind: MediaKind,
    original_filename: &str,
    content_type_hint: Option<&str>,
) -> String {
    if let Some(mime) = sniff_image_mime(header) {
        return mime.to_string();
    }
    if let Some(hint) = content_type_hint.filter(|hint| kind_from_mime(hint) == Some(kind)) {
        return hint.to_string();
    }
    if let Some(mime) = extension(original_filename)
        .and_then(mime_from_extension)
        .filter(|mime| kind_from_mime(mime) == Some(kind))
    {
        return mime.to_string();
    }
    match kind {
        MediaKind::Image => "image/png",
        MediaKind::Audio => "audio/mpeg",
        MediaKind::Video | MediaKind::Live => "video/mp4",
    }
    .to_string()
}

/// Exact MIME type of an image recognized by its magic bytes.
fn sniff_image_mime(header: &[u8]) -> Option<&'static str> {
    if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if header.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if header.starts_with(b"GIF8") {
        return Some("image/gif");
    }
    if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if header.starts_with(b"BM") {
        return Some("image/bmp");
    }
    None
}

/// Filename extension without the dot, when present.
fn extension(filename: &str) -> Option<&str> {
    filename
        .rsplit_once('.')
        .map(|(_, extension)| extension)
        .filter(|extension| !extension.is_empty())
}

/// Media kind inferred from the original filename extension.
fn extension_kind(filename: &str) -> Option<MediaKind> {
    extension(filename)
        .and_then(mime_from_extension)
        .and_then(kind_from_mime)
}

/// Ingère une URL avec un pipeline jetable (pratique pour les tests et scripts).
pub async fn ingest_url(raw: &str, config: &MediaConfig) -> MediaResult<IngestedMedia> {
    let pipeline = MediaPipeline::new(config.clone())?;
    pipeline.ingest_url(raw).await
}

/// Chemin persisté d'un média ingéré.
pub fn stored_path(media: &IngestedMedia) -> PathBuf {
    media.normalized.storage_path.clone()
}

/// Milliseconds since `start`, for the step timings of the logs.
pub(crate) fn elapsed_ms(start: std::time::Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn limiter_bounds_concurrency() {
        let limiter = IngestLimiter::new(2);
        assert_eq!(limiter.available_permits(), 2);
        let config = MediaConfig::default();
        assert_eq!(
            IngestLimiter::from_config(&config).available_permits(),
            config.download.max_concurrent_ingestions
        );
        assert_eq!(IngestLimiter::new(0).available_permits(), 1);
    }

    #[tokio::test]
    async fn limiter_grants_and_releases_permits() {
        let limiter = IngestLimiter::new(1);
        let permit = limiter.acquire().await.unwrap();
        assert_eq!(limiter.available_permits(), 0);
        drop(permit);
        assert_eq!(limiter.available_permits(), 1);
    }

    #[tokio::test]
    async fn pipeline_exposes_config_and_limiter() {
        let config = MediaConfig::default();
        let pipeline = MediaPipeline::new(config.clone()).unwrap();
        assert_eq!(
            pipeline.config().storage.directory,
            config.storage.directory
        );
        assert_eq!(
            pipeline.limiter().available_permits(),
            config.download.max_concurrent_ingestions
        );
    }

    fn probed_media(duration_sec: f64, has_video: bool, has_audio: bool) -> probe::ProbeInfo {
        probe::ProbeInfo {
            duration_sec: Some(duration_sec),
            video_codec: has_video.then(|| "h264".to_string()),
            audio_codec: has_audio.then(|| "aac".to_string()),
            has_video,
            has_audio,
            ..probe::ProbeInfo::default()
        }
    }

    fn config_with_video_limit(max: Option<u32>) -> MediaConfig {
        let mut config = MediaConfig::default();
        config.video.max_duration_sec = max;
        config
    }

    // Ce que protège ce test : une vidéo au-delà du plafond configuré est
    // refusée avant toute normalisation, avec un message qui nomme la variable.
    #[test]
    fn refuses_a_video_over_the_configured_duration_limit() {
        let config = config_with_video_limit(Some(90));
        let probed = probed_media(91.0, true, true);
        let kind = transcode::detect_kind(None, Some(&probed));
        assert_eq!(kind, Some(MediaKind::Video));
        let error = enforce_video_duration_limit(&config, kind, Some(&probed))
            .expect_err("une vidéo de 91 s dépasse le plafond de 90 s");
        assert_eq!(error.code(), MediaErrorCode::VideoDurationLimit);
        assert_eq!(
            error.message(),
            "vidéo trop longue : 91.0 s > 90 s (MEDIA_VIDEO_MAX_DURATION_SEC)"
        );
    }

    // Ce que protège ce test : une vidéo sous le plafond, ou exactement à la
    // limite, passe (le contrôle est strictement supérieur).
    #[test]
    fn accepts_a_video_within_the_configured_duration_limit() {
        let config = config_with_video_limit(Some(90));
        for duration in [60.0, 90.0] {
            let probed = probed_media(duration, true, true);
            assert!(
                enforce_video_duration_limit(&config, Some(MediaKind::Video), Some(&probed))
                    .is_ok(),
                "duration={duration}"
            );
        }
    }

    // Ce que protège ce test : sans variable configurée, aucune durée n'est
    // refusée — le plafond est opt-in.
    #[test]
    fn no_configured_limit_means_no_check() {
        let config = config_with_video_limit(None);
        let probed = probed_media(36_000.0, true, true);
        assert!(
            enforce_video_duration_limit(&config, Some(MediaKind::Video), Some(&probed)).is_ok()
        );
    }

    // Ce que protège ce test : la variable est `MEDIA_VIDEO_*` ; un audio ou
    // une image de même durée ne sont jamais refusés.
    #[test]
    fn duration_limit_does_not_apply_to_audio_or_images() {
        let config = config_with_video_limit(Some(90));
        let audio = probe::ProbeInfo {
            duration_sec: Some(600.0),
            has_audio: true,
            audio_codec: Some("mp3".to_string()),
            ..probe::ProbeInfo::default()
        };
        let audio_kind = transcode::detect_kind(None, Some(&audio));
        assert_eq!(audio_kind, Some(MediaKind::Audio));
        assert!(enforce_video_duration_limit(&config, audio_kind, Some(&audio)).is_ok());

        let image = probe::ProbeInfo {
            duration_sec: Some(600.0),
            format_name: Some("image2".to_string()),
            video_codec: Some("png".to_string()),
            has_video: true,
            ..probe::ProbeInfo::default()
        };
        let image_kind = transcode::detect_kind(None, Some(&image));
        assert_eq!(image_kind, Some(MediaKind::Image));
        assert!(enforce_video_duration_limit(&config, image_kind, Some(&image)).is_ok());
    }

    // Ce que protège ce test : une durée inconnue ne peut pas être comparée au
    // plafond ; elle n'est pas refusée (aucune valeur inventée).
    #[test]
    fn unknown_duration_is_not_checked_against_the_limit() {
        let config = config_with_video_limit(Some(90));
        let probed = probe::ProbeInfo {
            has_video: true,
            video_codec: Some("h264".to_string()),
            ..probe::ProbeInfo::default()
        };
        assert!(
            enforce_video_duration_limit(&config, Some(MediaKind::Video), Some(&probed)).is_ok()
        );
        assert!(enforce_video_duration_limit(&config, Some(MediaKind::Video), None).is_ok());
    }

    fn png_bytes(min_len: usize) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(min_len.max(bytes.len()), 0);
        bytes
    }

    /// Valid 1×1 PNG (68 bytes), below the remote-source minimum size.
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04, 0x00, 0x00, 0x00, 0xB5,
        0x1C, 0x0C, 0x02, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x64,
        0xF8, 0x0F, 0x00, 0x01, 0x05, 0x01, 0x01, 0x27, 0x18, 0xE3, 0x66, 0x00, 0x00, 0x00, 0x00,
        0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[tokio::test]
    async fn local_file_accepts_a_valid_tiny_png() {
        let directory = tempfile::TempDir::new().unwrap();
        let mut config = MediaConfig::default();
        config.storage.directory = directory.path().join("media");
        config.tools.ffprobe = directory.path().join("missing-ffprobe");
        let pipeline = MediaPipeline::new(config).unwrap();
        let path = directory.path().join("upload-tiny.bin");
        tokio::fs::write(&path, TINY_PNG).await.unwrap();

        let ingested = pipeline
            .ingest_local_file(&path, "tiny.png", None)
            .await
            .expect("tiny PNG accepted for a local upload");
        assert_eq!(ingested.normalized.kind, MediaKind::Image);
        assert_eq!(ingested.normalized.mime, "image/png");
        assert_eq!(ingested.normalized.size_bytes, TINY_PNG.len() as u64);
        assert!(ingested.normalized.storage_path.exists());
    }

    #[tokio::test]
    async fn local_file_ingestion_sniffs_png_and_rejects_svg() {
        let directory = tempfile::TempDir::new().unwrap();
        let mut config = MediaConfig::default();
        config.storage.directory = directory.path().join("media");
        config.tools.ffprobe = directory.path().join("missing-ffprobe");
        config.tools.ffmpeg = directory.path().join("missing-ffmpeg");
        let pipeline = MediaPipeline::new(config).unwrap();

        let bytes = png_bytes(2048);
        let expected_hash = format!("{:x}", Sha256::digest(&bytes));
        let png_path = directory.path().join("upload.bin");
        tokio::fs::write(&png_path, &bytes).await.unwrap();

        let ingested = pipeline
            .ingest_local_file(&png_path, "photo.png", None)
            .await
            .expect("PNG local ingéré");
        assert_eq!(
            ingested.source.source_hash,
            format!("upload:sha256:{expected_hash}")
        );
        assert_eq!(ingested.source.canonical_url, "upload:photo.png");
        assert_eq!(ingested.source.source_kind, SourceKind::LocalFile);
        assert_eq!(ingested.normalized.kind, MediaKind::Image);
        assert_eq!(ingested.normalized.mime, "image/png");
        assert_eq!(ingested.normalized.size_bytes, 2048);
        assert!(ingested.normalized.storage_path.exists());

        let svg_path = directory.path().join("upload-svg.bin");
        tokio::fs::write(
            &svg_path,
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
        )
        .await
        .unwrap();
        let error = pipeline
            .ingest_local_file(&svg_path, "x.svg", Some("image/svg+xml"))
            .await
            .expect_err("SVG refusé");
        assert_eq!(error.code(), MediaErrorCode::InvalidMedia);
    }

    /// Une ingestion locale n'a pas de phase réseau : l'échéance
    /// `ingest_timeout` ne doit pas couper sa normalisation, même à zéro.
    #[tokio::test]
    async fn local_ingestion_ignores_the_network_deadline() {
        let directory = tempfile::TempDir::new().unwrap();
        let mut config = MediaConfig::default();
        config.storage.directory = directory.path().join("media");
        config.tools.ffprobe = directory.path().join("missing-ffprobe");
        config.download.ingest_timeout = Duration::ZERO;
        let pipeline = MediaPipeline::new(config).unwrap();
        let path = directory.path().join("upload-tiny.bin");
        tokio::fs::write(&path, TINY_PNG).await.unwrap();

        let ingested = pipeline
            .ingest_local_file(&path, "tiny.png", None)
            .await
            .expect("une ingestion locale n'a pas de phase réseau à borner");
        assert_eq!(ingested.normalized.kind, MediaKind::Image);
    }

    fn local_pipeline(directory: &Path) -> MediaPipeline {
        let mut config = MediaConfig::default();
        config.storage.directory = directory.join("media");
        config.tools.ffprobe = directory.join("missing-ffprobe");
        MediaPipeline::new(config).unwrap()
    }

    fn stored_names(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A conversion waits beside the stored media of its source, which keeps
    /// its bytes until the publication swaps them.
    #[tokio::test]
    async fn a_staged_conversion_replaces_the_stored_media_only_when_published() {
        let directory = tempfile::TempDir::new().unwrap();
        let pipeline = local_pipeline(directory.path());
        let digest = "a".repeat(64);
        let first = directory.path().join("first.bin");
        tokio::fs::write(&first, TINY_PNG).await.unwrap();
        let stored = pipeline
            .ingest_local_file_with_hash(&first, "tiny.png", None, &digest)
            .await
            .unwrap();
        let published = stored.normalized.storage_path.clone();

        let mut other = TINY_PNG.to_vec();
        other.extend_from_slice(b"other");
        let second = directory.path().join("second.bin");
        tokio::fs::write(&second, &other).await.unwrap();
        let mut staged = pipeline
            .stage_local_file_with_hash(&second, "tiny.png", None, &digest)
            .await
            .unwrap();
        let waiting = staged.ingested().normalized.storage_path.clone();

        assert_ne!(waiting, published);
        assert_eq!(std::fs::read(&waiting).unwrap(), other);
        assert_eq!(std::fs::read(&published).unwrap(), TINY_PNG);
        assert_eq!(staged.size_bytes(), other.len() as u64);

        let ingested = staged.publish().unwrap();

        assert_eq!(ingested.normalized.storage_path, published);
        assert_eq!(std::fs::read(&published).unwrap(), other);
        assert!(!waiting.exists());
        assert_eq!(stored_names(published.parent().unwrap()).len(), 1);
    }

    #[tokio::test]
    async fn an_unpublished_conversion_leaves_nothing_behind() {
        let directory = tempfile::TempDir::new().unwrap();
        let pipeline = local_pipeline(directory.path());
        let input = directory.path().join("input.bin");
        tokio::fs::write(&input, TINY_PNG).await.unwrap();

        let staged = pipeline
            .stage_local_file_with_hash(&input, "tiny.png", None, &"b".repeat(64))
            .await
            .unwrap();
        let waiting = staged.ingested().normalized.storage_path.clone();
        assert!(waiting.exists());
        drop(staged);

        assert_eq!(
            stored_names(waiting.parent().unwrap()),
            Vec::<String>::new()
        );
    }

    /// The size limit is a maximum: a conversion of exactly that size is kept.
    #[tokio::test]
    async fn a_conversion_of_the_maximum_size_is_kept() {
        let directory = tempfile::TempDir::new().unwrap();
        let mut config = MediaConfig::default();
        config.storage.directory = directory.path().join("media");
        config.tools.ffprobe = directory.path().join("missing-ffprobe");
        config.download.max_size_bytes = TINY_PNG.len() as u64;
        let pipeline = MediaPipeline::new(config).unwrap();
        let input = directory.path().join("input.bin");
        tokio::fs::write(&input, TINY_PNG).await.unwrap();

        let staged = pipeline
            .stage_local_file_with_hash(&input, "tiny.png", None, &"d".repeat(64))
            .await
            .expect("a conversion at the limit is not too large");

        assert_eq!(staged.size_bytes(), TINY_PNG.len() as u64);
    }

    /// From its conversion until it is dropped, a staged media holds the lock
    /// of its source: published or not, nothing else writes, purges or evicts
    /// the media while its row is switched.
    #[tokio::test]
    async fn a_staged_conversion_holds_the_lock_of_its_source() {
        let directory = tempfile::TempDir::new().unwrap();
        let pipeline = local_pipeline(directory.path());
        let input = directory.path().join("input.bin");
        tokio::fs::write(&input, TINY_PNG).await.unwrap();
        let digest = "e".repeat(64);
        let source_hash = MediaSource::from_upload("tiny.png", &digest).source_hash;

        let mut staged = pipeline
            .stage_local_file_with_hash(&input, "tiny.png", None, &digest)
            .await
            .unwrap();
        assert!(try_lock_source_hash(&source_hash).is_none());
        staged.publish().unwrap();
        assert!(
            try_lock_source_hash(&source_hash).is_none(),
            "still held while the caller switches its row"
        );
        drop(staged);
        assert!(try_lock_source_hash(&source_hash).is_some());

        let unpublished = pipeline
            .stage_local_file_with_hash(&input, "tiny.png", None, &digest)
            .await
            .unwrap();
        assert!(try_lock_source_hash(&source_hash).is_none());
        drop(unpublished);
        assert!(try_lock_source_hash(&source_hash).is_some());
    }

    /// A media staged from `TINY_PNG` under the digest made of `letter`.
    async fn staged_upload(directory: &Path, letter: &str) -> (StagedMedia, String) {
        let pipeline = local_pipeline(directory);
        let input = directory.join(format!("input-{letter}.bin"));
        tokio::fs::write(&input, TINY_PNG).await.unwrap();
        let digest = letter.repeat(64);
        let source_hash = MediaSource::from_upload("tiny.png", &digest).source_hash;
        let staged = pipeline
            .stage_local_file_with_hash(&input, "tiny.png", None, &digest)
            .await
            .unwrap();
        (staged, source_hash)
    }

    /// `true` while `waiting` cannot end: it waits for a lock.
    async fn still_waits<F: std::future::Future + Unpin>(waiting: &mut F) -> bool {
        tokio::time::timeout(Duration::from_millis(50), waiting)
            .await
            .is_err()
    }

    /// The row of the media itself needs no second lock: asking for it must
    /// not wait for the lock the staged media already holds.
    #[tokio::test]
    async fn the_row_of_the_media_itself_needs_no_other_lock() {
        let directory = tempfile::TempDir::new().unwrap();
        let (mut staged, media_hash) = staged_upload(directory.path(), "1").await;

        let row_lock = tokio::time::timeout(Duration::from_secs(5), staged.lock_row(&media_hash))
            .await
            .expect("a lock already held must not be waited for");

        assert!(row_lock.is_none());
        assert!(try_lock_source_hash(&media_hash).is_none());
    }

    /// A row whose hash sorts after the media: its lock is waited for with
    /// the lock of the media held, the media comes first.
    #[tokio::test]
    async fn a_row_sorted_after_the_media_is_locked_second() {
        let directory = tempfile::TempDir::new().unwrap();
        let (mut staged, media_hash) = staged_upload(directory.path(), "2").await;
        let row_hash = "zz-lock-row-test:after";
        assert!(row_hash > media_hash.as_str());
        let busy = lock_source_hash(row_hash).await;

        let row_lock = {
            let waiting = staged.lock_row(row_hash);
            tokio::pin!(waiting);
            assert!(still_waits(&mut waiting).await);
            assert!(try_lock_source_hash(&media_hash).is_none());
            drop(busy);
            waiting.await
        };

        assert!(row_lock.is_some());
        assert!(try_lock_source_hash(row_hash).is_none());
        assert!(try_lock_source_hash(&media_hash).is_none());
    }

    /// A row whose hash sorts before the media: the lock of the media is let
    /// go while the row is waited for, then taken again. Whoever holds the
    /// row may be waiting for the media.
    #[tokio::test]
    async fn a_row_sorted_before_the_media_is_locked_first() {
        let directory = tempfile::TempDir::new().unwrap();
        let (mut staged, media_hash) = staged_upload(directory.path(), "3").await;
        let row_hash = "aa-lock-row-test:before";
        assert!(row_hash < media_hash.as_str());
        let busy = lock_source_hash(row_hash).await;

        let row_lock = {
            let waiting = staged.lock_row(row_hash);
            tokio::pin!(waiting);
            assert!(still_waits(&mut waiting).await);
            let free = try_lock_source_hash(&media_hash);
            assert!(free.is_some(), "the media must be let go meanwhile");
            drop(free);
            drop(busy);
            waiting.await
        };

        assert!(row_lock.is_some());
        assert!(try_lock_source_hash(row_hash).is_none());
        assert!(try_lock_source_hash(&media_hash).is_none());
    }

    /// Two ingestions whose row is the media of the other (the same short
    /// link, followed by one and not by the other) both end: neither waits
    /// for the other for ever.
    #[tokio::test]
    async fn two_ingestions_crossing_their_rows_both_end() {
        let directory = tempfile::TempDir::new().unwrap();
        let (mut first, first_hash) = staged_upload(directory.path(), "4").await;
        let (mut second, second_hash) = staged_upload(directory.path(), "5").await;

        let both = async {
            tokio::join!(
                async {
                    let row_lock = first.lock_row(&second_hash).await;
                    assert!(row_lock.is_some());
                    drop(row_lock);
                    drop(first);
                },
                async {
                    let row_lock = second.lock_row(&first_hash).await;
                    assert!(row_lock.is_some());
                    drop(row_lock);
                    drop(second);
                },
            )
        };
        tokio::time::timeout(Duration::from_secs(5), both)
            .await
            .expect("the two ingestions wait for each other");

        assert!(try_lock_source_hash(&first_hash).is_some());
        assert!(try_lock_source_hash(&second_hash).is_some());
    }

    /// A lock nobody holds leaves the registry at the next lookup: the table
    /// does not grow with every media ever ingested.
    #[tokio::test]
    async fn an_unused_source_lock_leaves_the_registry() {
        let unused = "registry-test:unused";
        drop(lock_source_hash(unused).await);
        // Any lookup prunes the locks that only the table still holds.
        let _held = lock_source_hash("registry-test:held").await;

        let registry = SOURCE_LOCKS
            .get()
            .expect("registry")
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(!registry.contains_key(unused));
        assert!(registry.contains_key("registry-test:held"));
    }

    /// Writes `name` in `root` and returns its path.
    fn stored_file(root: &Path, name: &str, content: &[u8]) -> PathBuf {
        let path = root.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    /// A conversion staged in `root` by hand, with a cover when given.
    fn staged_by_hand(root: &Path, cover: Option<PathBuf>) -> StagedMedia {
        let storage = MediaStorage::from_root(root.to_path_buf());
        let media = stored_file(root, "unpublished-00000001-hash.mp3", b"new sound");
        StagedMedia {
            ingested: IngestedMedia {
                source: MediaSource::from_upload("sound.mp3", &"c".repeat(64)),
                resolved: None,
                download: DownloadResult {
                    path: root.join("input.mp3"),
                    kind: Some(MediaKind::Audio),
                    mime: Some("audio/mpeg".to_owned()),
                    size_bytes: 9,
                    source_url: "upload:sound.mp3".to_owned(),
                    title: None,
                    text_chars: None,
                },
                normalized: NormalizedMedia {
                    kind: MediaKind::Audio,
                    mime: "audio/mpeg".to_owned(),
                    duration_sec: Some(1),
                    duration_cs: Some(100),
                    width: None,
                    height: None,
                    is_vertical: false,
                    storage_path: media,
                    size_bytes: 9,
                    has_audio: true,
                    cover: cover.map(|storage_path| transcode::NormalizedCover {
                        mime: "image/jpeg".to_owned(),
                        width: Some(1),
                        height: Some(1),
                        storage_path,
                        size_bytes: 9,
                    }),
                },
            },
            published_base: storage.output_base_path("hash"),
            published: false,
            source_lock: Some(
                try_lock_source_hash(&format!("staged-by-hand:{}", root.display()))
                    .expect("a lock of its own"),
            ),
        }
    }

    /// The cover of a sound moves with it, under the name of its source.
    #[test]
    fn a_published_sound_takes_its_cover_with_it() {
        let directory = tempfile::TempDir::new().unwrap();
        let root = directory.path();
        stored_file(root, "hash.cover.jpg", b"old cover");
        let cover = stored_file(root, "unpublished-00000001-hash.cover.jpg", b"new cover");

        let ingested = staged_by_hand(root, Some(cover)).publish().unwrap();

        assert_eq!(ingested.normalized.storage_path, root.join("hash.mp3"));
        let cover = ingested.normalized.cover.expect("cover");
        assert_eq!(cover.storage_path, root.join("hash.cover.jpg"));
        assert_eq!(cover.mime, "image/jpeg");
        assert_eq!(std::fs::read(&cover.storage_path).unwrap(), b"new cover");
        assert_eq!(
            stored_names(root),
            vec!["hash.cover.jpg".to_owned(), "hash.mp3".to_owned()]
        );
    }

    /// A cover that cannot be published does not hold the media back.
    #[test]
    fn a_sound_is_published_without_a_cover_that_fails() {
        let directory = tempfile::TempDir::new().unwrap();
        let root = directory.path();
        let missing = root.join("unpublished-00000001-hash.cover.jpg");

        let ingested = staged_by_hand(root, Some(missing)).publish().unwrap();

        assert_eq!(ingested.normalized.cover, None);
        assert_eq!(stored_names(root), vec!["hash.mp3".to_owned()]);
    }

    /// Dropped unpublished, a conversion takes its cover away too.
    #[test]
    fn an_unpublished_sound_leaves_neither_file_nor_cover() {
        let directory = tempfile::TempDir::new().unwrap();
        let root = directory.path();
        let cover = stored_file(root, "unpublished-00000001-hash.cover.jpg", b"new cover");

        drop(staged_by_hand(root, Some(cover)));

        assert_eq!(stored_names(root), Vec::<String>::new());
    }

    /// Published with nothing to switch first, a media also removes the other
    /// stored variants of its source; covers stay.
    #[tokio::test]
    async fn publishing_for_good_removes_the_replaced_variants() {
        let directory = tempfile::TempDir::new().unwrap();
        let root = directory.path();
        stored_file(root, "hash.mp4", b"old video");
        stored_file(root, "hash.cover.png", b"old cover");
        let mut staged = staged_by_hand(root, None);
        staged.ingested.source.source_hash = "hash".to_owned();

        let ingested = staged.publish_replacing().unwrap();

        assert_eq!(ingested.normalized.storage_path, root.join("hash.mp3"));
        assert_eq!(
            stored_names(root),
            vec!["hash.cover.png".to_owned(), "hash.mp3".to_owned()]
        );
    }

    /// Le téléchargement d'une source distante reste borné par l'échéance
    /// réseau (résolution + téléchargement), sans attendre le timeout d'une
    /// étape (aucune requête réseau n'est nécessaire : la borne coupe avant).
    #[tokio::test]
    async fn url_ingestion_is_bounded_by_the_network_deadline() {
        let mut config = MediaConfig::default();
        config.download.ingest_timeout = Duration::ZERO;
        let pipeline = MediaPipeline::new(config).unwrap();
        let source = MediaSource::from_raw("https://example.com/video.mp4").expect("source");

        let started = std::time::Instant::now();
        let error = pipeline
            .ingest_resolved(&source, None)
            .await
            .expect_err("une ingestion hors délai doit échouer");
        assert_eq!(error.code(), MediaErrorCode::DownloadTimeout);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "la borne doit couper court, pas attendre une étape"
        );
    }
}
