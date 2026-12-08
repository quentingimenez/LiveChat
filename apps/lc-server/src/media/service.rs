//! Orchestrateur de l'ingestion média : pipeline `lc-media` → persistance DB.
//!
//! Le service reproduit `mediaIngestion.ts` : hit de cache par `source_hash`,
//! passage de l'asset en `PROCESSING`, exécution du pipeline (résolution,
//! téléchargement, probe, transcodage), vérification du budget du cache puis
//! persistance `READY`. Une erreur du pipeline marque l'asset `FAILED` avec le
//! code legacy (`[CODE] message`) pour que l'overlay admin puisse l'afficher,
//! sauf s'il est encore lisible (rafraîchissement forcé) : il reste alors servi.
//!
//! Le service ne dépend pas du hub WebSocket : la lecture est déclenchée par un
//! hook injecté (voir [`crate::media::hook`], contrat Phase 4b).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use lc_db::Db;
use lc_domain::entities::MediaAsset;
use lc_domain::{Clock, MediaKind};
use lc_media::compose::{ComposeClip, ComposeRecipe, ComposeTrack};
use lc_media::config::MediaConfig;
use lc_media::crop::CropVerdict;
use lc_media::edit::{project_clip_onto_render, EditRecipe};
use lc_media::error::{MediaError, MediaErrorCode};
use lc_media::finalize;
use lc_media::ingest::{
    hash_local_file, lock_source_hash, IngestedMedia, MediaPipeline, RenderedEdit, StagedMedia,
};
use lc_media::live::{live_page, probe_live, LiveProbe};
use lc_media::source::MediaSource;
use lc_media::transcode::{self, AUDIO_MIME, VIDEO_MIME};

use crate::app::AppState;
use crate::media::assets::{self, LiveDetails, ReadyAsset};
use crate::media::errors::{MediaServiceError, MediaServiceResult};
use crate::media::normalizing::{level_gain_db, NormalizedOutcome};
use crate::media::progressive::FinalizeInputs;
use crate::media::quotas;
use crate::media::settings::media_config_for_state;
use crate::media::thumbnails::{spawn_cover_fetch, spawn_cover_refresh, ThumbnailContext};

/// Pipeline partagé : un seul client HTTP et un seul sémaphore de concurrence
/// par processus. La configuration serveur est immuable après le démarrage.
static PIPELINE: OnceLock<Arc<MediaPipeline>> = OnceLock::new();

/// The source an ingestion reads: `media` wins over `url` (legacy meaning),
/// blank values are ignored.
pub fn ingest_source<'a>(url: Option<&'a str>, media: Option<&'a str>) -> Option<&'a str> {
    media
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| url.map(str::trim).filter(|value| !value.is_empty()))
}

/// Service d'ingestion persistée.
pub struct MediaService {
    config: Arc<MediaConfig>,
    pipeline: Arc<MediaPipeline>,
    storage: lc_media::storage::MediaStorage,
    db: Db,
    clock: Arc<dyn Clock>,
    /// Hub told when a video gets its thumbnail (`None`: nobody to tell).
    hub: Option<Arc<dyn crate::http::admin::hub::AdminHub>>,
}

impl MediaService {
    /// Construit un service avec un pipeline propre (tests, workers).
    pub fn new(config: MediaConfig, db: Db, clock: Arc<dyn Clock>) -> MediaServiceResult<Self> {
        let pipeline = Arc::new(MediaPipeline::new(config.clone())?);
        let storage = lc_media::storage::MediaStorage::new(&config.storage);
        Ok(Self {
            config: Arc::new(config),
            pipeline,
            storage,
            db,
            clock,
            hub: None,
        })
    }

    /// Construit un service depuis l'état de l'application.
    ///
    /// `Unavailable` si aucune base n'est configurée : l'ingestion persistée
    /// nécessite SQLite.
    pub fn for_state(state: &AppState) -> MediaServiceResult<Self> {
        let db = state.db.clone().ok_or_else(|| {
            MediaServiceError::unavailable(
                "ingestion impossible : aucune base de données configurée (DATABASE_URL)",
            )
        })?;
        let config = media_config_for_state(state);
        let pipeline = shared_pipeline(&config)?;
        let storage = lc_media::storage::MediaStorage::new(&config.storage);

        Ok(Self {
            config: Arc::new(config),
            pipeline,
            storage,
            db,
            clock: state.clock.clone(),
            hub: Some(Arc::clone(&state.admin_hub)),
        })
    }

    /// Configuration média effective.
    pub fn config(&self) -> &MediaConfig {
        &self.config
    }

    /// Base de données utilisée pour la persistance.
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Stockage content-addressed associé.
    pub fn storage(&self) -> &lc_media::storage::MediaStorage {
        &self.storage
    }

    /// Ingère une source et retourne l'asset `READY`.
    ///
    /// `media` est prioritaire sur `url` (sémantique legacy). `force_refresh`
    /// ignore le cache et ré-ingère la source. Un asset réutilisé est touché
    /// (expiration prolongée) mais n'est pas re-téléchargé. Un lien court TikTok
    /// est résolu avant la lecture du cache : le lien et son URL canonique
    /// désignent le même asset (voir [`Self::resolve_ingest_source`]).
    pub async fn ingest(
        &self,
        url: Option<&str>,
        media: Option<&str>,
        force_refresh: bool,
    ) -> MediaServiceResult<MediaAsset> {
        let raw = ingest_source(url, media).ok_or_else(|| {
            MediaServiceError::Media(MediaError::new(
                MediaErrorCode::UnsupportedSource,
                "aucune URL ou média fourni à l'ingestion",
            ))
        })?;

        // A live page is never downloaded: it is checked and relayed.
        if let Some(page) = live_page(raw) {
            let source = MediaSource::from_canonical(raw, page.canonical_url);
            return self.ingest_live(&source, None).await;
        }

        let started = std::time::Instant::now();
        let source = self.resolve_ingest_source(raw).await?;
        let resolve_ms = elapsed_ms(started);

        let now = self.clock.now();
        let ttl = assets::cache_ttl(&self.config);

        if !force_refresh {
            if let Some(cached) =
                assets::find_reusable(&self.db, &self.config, &source.source_hash, now).await?
            {
                // Ce que protège ce log : un média servi depuis le cache doit
                // être distinguable d'un média téléchargé, à niveau INFO, avec
                // ses durées — sinon une ingestion « instantanée » et une
                // ingestion lente se ressemblent dans les journaux.
                tracing::info!(
                    source_hash = %cached.source_hash,
                    cache = "hit",
                    resolve_ms,
                    total_ms = elapsed_ms(started),
                    "ingestion : asset média servi depuis le cache"
                );
                self.fetch_missing_cover(&cached, Some(source));
                return Ok(cached);
            }
        }

        let asset_id = self.ingestion_row(&source, now, ttl).await?;

        let pipeline_started = std::time::Instant::now();
        let staged = match self.pipeline.stage_url(raw).await {
            Ok(staged) => staged,
            // A video link that turns out to be a running live (YouTube).
            Err(error) if error.code() == MediaErrorCode::LiveStream => {
                return self.ingest_live(&source, Some(asset_id)).await;
            }
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    cache = "miss",
                    resolve_ms,
                    pipeline_ms = elapsed_ms(pipeline_started),
                    total_ms = elapsed_ms(started),
                    "ingestion : téléchargement ou normalisation en échec"
                );
                self.fail(asset_id, &source.source_hash, &error, now).await;
                return Err(MediaServiceError::Media(error));
            }
        };
        let pipeline_ms = elapsed_ms(pipeline_started);

        // The row is the one written for the link, not the hash the pipeline
        // resolved: the two can differ (a short link not followed).
        let (ready_asset, ingested) = self.settle(asset_id, &source, staged, now, ttl).await?;
        self.attach_cover(&ready_asset, &ingested).await;
        // The cover never delays the media: the platform's thumbnail or a
        // frame of the video is made on its own task once the media is ready.
        // A cache bypass also replaces the picture, not only the media.
        if force_refresh {
            spawn_cover_refresh(
                &self.thumbnail_context(),
                &ready_asset,
                Some(ingested.source.clone()),
                ingested.resolved.clone(),
            );
        } else {
            spawn_cover_fetch(
                &self.thumbnail_context(),
                &ready_asset,
                Some(ingested.source.clone()),
                ingested.resolved.clone(),
            );
        }
        // Ce que protège ce log : chaque ingestion terminée publie son
        // décompte (résolution, pipeline, total) à niveau INFO, sur une seule
        // ligne — la mesure qui permet de dire quelle étape coûte le délai
        // observé entre l'envoi du lien et l'affichage.
        tracing::info!(
            source_hash = %ready_asset.source_hash,
            kind = ?ready_asset.kind,
            size_bytes = ready_asset.size_bytes,
            cache = "miss",
            resolve_ms,
            pipeline_ms,
            total_ms = elapsed_ms(started),
            "ingestion : asset média prêt"
        );
        Ok(ready_asset)
    }

    /// Termine un flux progressif : normalise le spool complet et passe en
    /// `READY` la ligne `PROCESSING` créée au démarrage du flux.
    ///
    /// Le spool contient déjà les octets servis à l'overlay ; la normalisation
    /// (loudnorm comprise) prend donc le temps qu'il faut, hors de la requête
    /// d'ajout. L'identité de la ligne (empreinte de la source) ne change pas :
    /// seul le contenu normalisé et l'échéance avancent.
    pub async fn finish_progressive(
        &self,
        asset_id: lc_domain::MediaAssetId,
        spool: &Path,
        content_type: Option<&str>,
    ) -> MediaServiceResult<lc_domain::entities::MediaAsset> {
        let now = self.clock.now();
        let ttl = assets::cache_ttl(&self.config);
        let current = self.db.media_assets().get(asset_id).await?.ok_or_else(|| {
            MediaServiceError::Database(lc_db::DbError::Domain(lc_domain::DomainError::not_found(
                "media_assets",
                asset_id.to_string(),
            )))
        })?;

        let ingested = self
            .pipeline
            .ingest_local_file(spool, "progressive.mp4", content_type)
            .await
            .map_err(MediaServiceError::Media)?;
        self.publish_progressive(asset_id, &current, ingested, now, ttl, "normalisé")
            .await
    }

    /// Finalises a normalized progressive stream into the cache.
    ///
    /// The source already wrote a normalized output while the overlay played
    /// it: the level was decided live and, for an exact decision, already
    /// applied. Only the container is finalized here (a `faststart` remux) or,
    /// for an estimated decision, the audio is re-rendered at the exact level
    /// measured over the whole track. The resulting file is then stored exactly
    /// like an edit: inserted in the cache without being normalized again.
    pub async fn finalize_progressive(
        &self,
        asset_id: lc_domain::MediaAssetId,
        inputs: &FinalizeInputs,
        outcome: &NormalizedOutcome,
        has_video: bool,
    ) -> MediaServiceResult<lc_domain::entities::MediaAsset> {
        let now = self.clock.now();
        let ttl = assets::cache_ttl(&self.config);
        let current = self.db.media_assets().get(asset_id).await?.ok_or_else(|| {
            MediaServiceError::Database(lc_db::DbError::Domain(lc_domain::DomainError::not_found(
                "media_assets",
                asset_id.to_string(),
            )))
        })?;

        let directory = finalize::FinalizeTempDir::new()?;
        let destination = directory
            .path()
            .join(if has_video { "final.mp4" } else { "final.mp3" });
        match outcome {
            NormalizedOutcome::Exact { .. } => {
                finalize::finalize_exact(&self.config, &inputs.output, &destination).await?;
            }
            NormalizedOutcome::Estimated { level: estimated } => {
                let exact = finalize::finalize_estimated(
                    &self.config,
                    &inputs.output,
                    &inputs.main,
                    inputs.audio.as_deref(),
                    has_video,
                    &destination,
                )
                .await?;
                let estimated_gain_db = level_gain_db(estimated);
                let exact_gain_db = level_gain_db(&exact);
                tracing::info!(
                    estimated_gain_db,
                    exact_gain_db,
                    diff_db = exact_gain_db - estimated_gain_db,
                    "progressive: finalized estimated level"
                );
            }
        }

        let content_sha256 = hash_local_file(&destination).await?;
        let (filename, mime) = if has_video {
            ("progressive.mp4", VIDEO_MIME)
        } else {
            ("progressive.mp3", AUDIO_MIME)
        };
        let mut ingested = self
            .pipeline
            .ingest_edited_file_with_hash(&destination, filename, Some(mime), &content_sha256)
            .await?;
        if !has_video {
            // The played output has no picture: the downloaded file has it.
            let stored = &ingested.normalized.storage_path;
            ingested.normalized.cover =
                transcode::embedded_cover(&inputs.main, stored, &self.config).await;
        }
        self.publish_progressive(asset_id, &current, ingested, now, ttl, "finalisé")
            .await
    }

    /// Shared tail of the two progressive finishes: cache budget, `READY` row,
    /// embedded cover, cover fetch and the final log.
    async fn publish_progressive(
        &self,
        asset_id: lc_domain::MediaAssetId,
        current: &MediaAsset,
        ingested: IngestedMedia,
        now: time::UtcDateTime,
        ttl: time::Duration,
        label: &'static str,
    ) -> MediaServiceResult<lc_domain::entities::MediaAsset> {
        let mut ready = ReadyAsset::from_ingested(&ingested);
        // The pipeline stored the stream like an upload: the row keeps the link
        // it was created for (`mark_ready` keeps its title).
        ready.source_url = current.source_url.clone();
        // The whole file says more than its first seconds did.
        ready.crop = stored_crop(&self.config, &ingested.normalized, current.crop).await;
        let source = MediaSource::from_canonical(&current.source_url, current.source_url.clone());

        // Same budget as the classic ingestion: a stream does not bypass the
        // cache quota. The evicted row is the stream's, not the normalized
        // content (the two hashes differ). On failure the row stays
        // `PROCESSING` and is purged; the board item is removed by the caller
        // (see `media_ingestion`).
        quotas::enforce_cache_budget(
            &self.db,
            &self.storage,
            &self.config,
            ready.size_bytes_u64(),
            Some(current.source_hash.as_str()),
        )
        .await?;

        let ready_asset = assets::mark_ready(&self.db, asset_id, &ready, now, ttl).await?;
        self.attach_cover(&ready_asset, &ingested).await;
        spawn_cover_fetch(
            &self.thumbnail_context(),
            &ready_asset,
            Some(source),
            ingested.resolved,
        );
        tracing::info!(
            source_hash = %ready_asset.source_hash,
            kind = ?ready_asset.kind,
            size_bytes = ready_asset.size_bytes,
            "ingestion : flux progressif {}",
            label
        );
        Ok(ready_asset)
    }

    /// Checks that a live runs and records it as a `READY` live asset.
    ///
    /// Nothing is downloaded. A live that is not running is refused with
    /// [`MediaErrorCode::LiveOffline`]: no new asset is written, and the row
    /// `pending` of a video link found to be live fails like any other
    /// ingestion of it (see [`Self::fail`]). A running live replaces the
    /// files of that row: a live has none. The probe is kept for the relay
    /// that follows.
    async fn ingest_live(
        &self,
        source: &MediaSource,
        pending: Option<lc_domain::MediaAssetId>,
    ) -> MediaServiceResult<MediaAsset> {
        let now = self.clock.now();
        let stream = match probe_live(&self.config, &source.canonical_url).await {
            Ok(LiveProbe::Online(stream)) => stream,
            Ok(LiveProbe::Offline) => {
                let error =
                    MediaError::new(MediaErrorCode::LiveOffline, "ce direct n'est pas en cours");
                if let Some(asset_id) = pending {
                    self.fail(asset_id, &source.source_hash, &error, now).await;
                }
                return Err(MediaServiceError::Media(error));
            }
            Err(error) => {
                if let Some(asset_id) = pending {
                    self.fail(asset_id, &source.source_hash, &error, now).await;
                }
                return Err(MediaServiceError::Media(error));
            }
        };
        let ttl = assets::cache_ttl(&self.config);
        let asset_id = match pending {
            Some(asset_id) => asset_id,
            None => {
                assets::begin_processing(&self.db, source, now, ttl)
                    .await?
                    .id
            }
        };
        let details = LiveDetails {
            source_url: source.canonical_url.clone(),
            title: stream.title.clone(),
            width: stream.width.map(i64::from),
            height: stream.height.map(i64::from),
        };
        let asset = {
            let _source_lock = lock_source_hash(&source.source_hash).await;
            let asset = assets::mark_live(&self.db, asset_id, &details, now, ttl).await?;
            // A live keeps no file: those of the media it replaces go.
            self.discard_partial_files(&source.source_hash);
            asset
        };
        tracing::info!(
            asset = %asset.id,
            source = %asset.source_url,
            "direct en cours enregistré"
        );
        crate::media::live::remember_probe(asset.id, stream);
        Ok(asset)
    }

    /// Source écrite en base pour une URL brute d'ingestion.
    ///
    /// Un lien court TikTok est suivi avant toute écriture : la ligne créée
    /// doit porter l'empreinte de l'URL canonique que le pipeline résoudra.
    /// Sans cela, le lien court et son URL longue créaient deux assets pour le
    /// même média — puis `mark_ready` recopiait l'empreinte résolue sur la
    /// ligne du lien court, heurtait la contrainte `UNIQUE` et `/ingest`
    /// répondait 500. La résolution est best-effort : un lien non suivi garde
    /// son identité brute, que le pipeline résoudra de son côté.
    pub(crate) async fn resolve_ingest_source(&self, raw: &str) -> MediaServiceResult<MediaSource> {
        let fallback = MediaSource::from_raw(raw).ok_or_else(|| {
            MediaServiceError::Media(MediaError::new(
                MediaErrorCode::UnsupportedSource,
                format!("source média non supportée : {raw}"),
            ))
        })?;

        if !lc_media::source::is_tiktok_short_url(raw) {
            return Ok(fallback);
        }

        match lc_media::source::resolve_source(&self.config, raw).await {
            Ok(Some(resolved)) => Ok(resolved),
            // `resolve_short_url` rend l'URL d'origine quand elle n'a pas pu
            // être suivie : l'identité brute reste alors celle de la ligne.
            Ok(None) => Ok(fallback),
            Err(error) => {
                tracing::debug!(
                    source = %raw,
                    "lien court non résolu, identité brute conservée : {error}"
                );
                Ok(fallback)
            }
        }
    }

    /// Gives a cached video the cover it still lacks: one cached before covers
    /// existed, or whose cover failed. From its platform when `source` is a
    /// link; `None` for an upload, whose cover comes from the video itself.
    pub(crate) fn fetch_missing_cover(&self, cached: &MediaAsset, source: Option<MediaSource>) {
        spawn_cover_fetch(&self.thumbnail_context(), cached, source, None);
    }

    /// What the background thumbnail tasks need.
    fn thumbnail_context(&self) -> ThumbnailContext {
        ThumbnailContext {
            config: Arc::clone(&self.config),
            storage: self.storage.clone(),
            db: self.db.clone(),
            clock: Arc::clone(&self.clock),
            hub: self.hub.clone(),
        }
    }

    /// Ingests a locally uploaded file and returns the `READY` asset.
    ///
    /// The cache/deduplication key is `upload:sha256:<hex>`, where `<hex>` is
    /// the content SHA-256 computed by the caller while streaming the body. A
    /// reusable `READY` asset for that key is returned without running the
    /// pipeline again. The input file remains owned by the caller.
    pub async fn ingest_file(
        &self,
        path: &Path,
        original_filename: &str,
        content_type_hint: Option<&str>,
        content_sha256: &str,
    ) -> MediaServiceResult<MediaAsset> {
        self.ingest_file_with_cache(
            path,
            original_filename,
            content_type_hint,
            content_sha256,
            false,
        )
        .await
    }

    /// Like [`Self::ingest_file`], but `force_refresh` re-runs the pipeline
    /// instead of reusing the cached asset with the same content hash.
    pub async fn ingest_file_with_cache(
        &self,
        path: &Path,
        original_filename: &str,
        content_type_hint: Option<&str>,
        content_sha256: &str,
        force_refresh: bool,
    ) -> MediaServiceResult<MediaAsset> {
        self.ingest_local(
            path,
            original_filename,
            content_type_hint,
            content_sha256,
            false,
            force_refresh,
        )
        .await
    }

    /// Returns a reusable asset for an upload content hash without touching a
    /// file. Used when the client proved it already owns the bytes.
    pub async fn cached_upload(&self, source_hash: &str) -> MediaServiceResult<Option<MediaAsset>> {
        let now = self.clock.now();
        assets::find_reusable(&self.db, &self.config, source_hash, now).await
    }

    /// Applies an edit recipe to a stored media file and ingests the result
    /// as a new asset (key `upload:sha256:<hex>` of the edited file, source
    /// `upload:<filename_stem>.<ext>`).
    ///
    /// The edited file lives in a temporary directory removed when this
    /// function returns. It is ingested without loudness normalization: the
    /// source already went through it.
    pub async fn ingest_edit(
        &self,
        source_path: &Path,
        kind: MediaKind,
        recipe: &EditRecipe,
        filename_stem: &str,
    ) -> MediaServiceResult<MediaAsset> {
        let rendered = self
            .pipeline
            .render_edit(source_path, kind, recipe)
            .await
            .map_err(MediaServiceError::Media)?;
        let filename = format!("{filename_stem}.{}", rendered.plan.output_extension());
        self.ingest_local(
            &rendered.path,
            &filename,
            Some(rendered.plan.output_mime()),
            &rendered.content_sha256,
            true,
            false,
        )
        .await
    }

    /// Renders a multi-clip montage from stored files and ingests the result as
    /// a new asset (key `upload:sha256:<hex>`, source
    /// `upload:<filename_stem>.<ext>`).
    ///
    /// A clip carrying an [`EditRecipe`] is rendered first by
    /// [`MediaPipeline::render_edit`]: its edited file becomes an extra input of
    /// the montage, and the clip points at it with the projected range; its own
    /// volume and speed stay as sent, since the rendered file already carries
    /// the edit's volume and is already real time. A source rendered once is
    /// reused by every clip carrying the same edit recipe (compared by its JSON
    /// serialization), so splitting an edited clip into pieces renders the edit
    /// only once. The clip keeps its track, layer, visibility, mute and position
    /// on the timeline. The rendered edits stay alive until the composition has
    /// read them, so their temporary files exist for the whole render; an error
    /// anywhere in between drops the list and its files with it.
    ///
    /// Like [`Self::ingest_edit`], the rendered file is temporary and is
    /// ingested without loudness normalization: a recipe asking for
    /// `normalize` has its mix leveled during the render instead (see
    /// [`lc_media::compose::measure_compose_level`]).
    pub async fn ingest_compose(
        &self,
        inputs: &[(std::path::PathBuf, MediaKind)],
        recipe: &ComposeRecipe,
        filename_stem: &str,
    ) -> MediaServiceResult<MediaAsset> {
        let mut inputs = inputs.to_vec();
        let mut recipe = recipe.clone();
        // Owns the temporary files of every pre-rendered clip: they must exist
        // while the composition reads them, and are deleted on drop.
        let mut edits: Vec<RenderedEdit> = Vec::new();
        // Clips carrying the same source and the same edit recipe share one
        // rendered input: the edit is rendered once and projected for each of
        // them.
        for (index, members) in edit_renders(&edit_render_groups(&recipe.clips)) {
            let Some(clip) = recipe.clips.get(index) else {
                continue;
            };
            let source = clip.source;
            let Some(edit) = clip.edit.clone() else {
                continue;
            };
            let (source_path, kind) = match inputs.get(source) {
                Some((path, kind)) => (path.clone(), *kind),
                None => {
                    return Err(MediaServiceError::Media(MediaError::new(
                        MediaErrorCode::InvalidMedia,
                        "Un clip référence une source qui n’existe pas.",
                    )));
                }
            };
            let rendered = self
                .pipeline
                .render_edit(&source_path, kind, &edit)
                .await
                .map_err(MediaServiceError::Media)?;
            let input = inputs.len();
            for clip_index in members {
                let Some(clip) = recipe.clips.get_mut(clip_index) else {
                    continue;
                };
                if let Err(message) = check_rendered_track(
                    clip.track,
                    rendered.plan.output_kind(),
                    rendered.plan.with_audio,
                ) {
                    return Err(MediaServiceError::Media(MediaError::new(
                        MediaErrorCode::InvalidMedia,
                        message,
                    )));
                }
                clip.edit = None;
                project_clip_onto_render(clip, input, &rendered.plan);
            }
            inputs.push((rendered.path.clone(), rendered.plan.output_kind()));
            edits.push(rendered);
        }

        let rendered = self
            .pipeline
            .render_compose(&inputs, &recipe)
            .await
            .map_err(MediaServiceError::Media)?;
        // The montage has been rendered: the edited files are no longer needed.
        drop(edits);
        let filename = format!("{filename_stem}.{}", rendered.plan.output_extension());
        self.ingest_local(
            &rendered.path,
            &filename,
            Some(rendered.plan.output_mime()),
            &rendered.content_sha256,
            true,
            false,
        )
        .await
    }

    /// Shared body of [`Self::ingest_file`] and [`Self::ingest_edit`].
    async fn ingest_local(
        &self,
        path: &Path,
        original_filename: &str,
        content_type_hint: Option<&str>,
        content_sha256: &str,
        edited: bool,
        force_refresh: bool,
    ) -> MediaServiceResult<MediaAsset> {
        let source = MediaSource::from_upload(original_filename, content_sha256);
        let now = self.clock.now();
        let ttl = assets::cache_ttl(&self.config);

        if !force_refresh {
            if let Some(cached) =
                assets::find_reusable(&self.db, &self.config, &source.source_hash, now).await?
            {
                tracing::debug!(
                    source_hash = %cached.source_hash,
                    "asset média téléversé réutilisé depuis le cache"
                );
                self.fetch_missing_cover(&cached, None);
                return Ok(cached);
            }
        }

        let asset_id = self.ingestion_row(&source, now, ttl).await?;

        let staged = if edited {
            self.pipeline
                .stage_edited_file_with_hash(
                    path,
                    original_filename,
                    content_type_hint,
                    content_sha256,
                )
                .await
        } else {
            self.pipeline
                .stage_local_file_with_hash(
                    path,
                    original_filename,
                    content_type_hint,
                    content_sha256,
                )
                .await
        };
        let staged = match staged {
            Ok(staged) => staged,
            Err(error) => {
                self.fail(asset_id, &source.source_hash, &error, now).await;
                return Err(MediaServiceError::Media(error));
            }
        };

        let (ready_asset, ingested) = self.settle(asset_id, &source, staged, now, ttl).await?;
        self.attach_cover(&ready_asset, &ingested).await;
        // A video upload gets a frame of itself as its card picture: its first
        // frame is often black.
        spawn_cover_fetch(&self.thumbnail_context(), &ready_asset, None, None);
        Ok(ready_asset)
    }

    /// The row of an ingestion that reuses nothing.
    ///
    /// A playable row (`READY`, file present, see [`assets::find_reusable`])
    /// is never set back to `PROCESSING`: a forced refresh leaves it playing
    /// until the new media replaces it, and its failure leaves it as it is
    /// (see [`Self::fail`]). It is touched like a cache hit, so the cache
    /// evicts it last and it does not expire meanwhile. Any other row
    /// (re)starts `PROCESSING`.
    async fn ingestion_row(
        &self,
        source: &MediaSource,
        now: time::UtcDateTime,
        ttl: time::Duration,
    ) -> MediaServiceResult<lc_domain::MediaAssetId> {
        if let Some(playable) =
            assets::find_reusable(&self.db, &self.config, &source.source_hash, now).await?
        {
            return Ok(playable.id);
        }
        let asset = assets::begin_processing(&self.db, source, now, ttl).await?;
        Ok(asset.id)
    }

    /// Puts a conversion in the cache, for the row of `source`: the budget
    /// first, then the files take their published names and the row points at
    /// them, then the variants they replace go. Refused, nothing is published,
    /// and the row fails like any ingestion of it (see [`Self::fail`]).
    ///
    /// The staged media holds the lock of the media it converted; the row may
    /// bear another hash (a short link not followed), whose lock is taken too
    /// (see [`StagedMedia::lock_row`]: one order, no two ingestions waiting
    /// for each other). A purge, an eviction or another ingestion of the same
    /// media never sees half of it.
    async fn settle(
        &self,
        asset_id: lc_domain::MediaAssetId,
        source: &MediaSource,
        mut staged: StagedMedia,
        now: time::UtcDateTime,
        ttl: time::Duration,
    ) -> MediaServiceResult<(MediaAsset, IngestedMedia)> {
        let row_hash = source.source_hash.as_str();
        let _row_lock = staged.lock_row(row_hash).await;
        // Vérifie le budget AVANT de publier le fichier normalisé, comme le
        // legacy.
        if let Err(error) = quotas::enforce_cache_budget(
            &self.db,
            &self.storage,
            &self.config,
            staged.size_bytes(),
            Some(row_hash),
        )
        .await
        {
            if let Some(media_error) = error.media_error() {
                self.fail_locked(asset_id, row_hash, media_error, now).await;
            }
            return Err(error);
        }
        // The row may have gone while the media was converted (an admin
        // deleted it): the media gets a new one, never files no row points at.
        let asset_id = if self.db.media_assets().get(asset_id).await?.is_some() {
            asset_id
        } else {
            assets::begin_processing(&self.db, source, now, ttl)
                .await?
                .id
        };
        let ingested = match staged.publish() {
            Ok(ingested) => ingested,
            Err(error) => {
                self.fail_locked(asset_id, row_hash, &error, now).await;
                return Err(MediaServiceError::Media(error));
            }
        };
        let mut ready = ReadyAsset::from_ingested(&ingested);
        ready.crop = stored_crop(&self.config, &ingested.normalized, None).await;
        let asset = assets::mark_ready(&self.db, asset_id, &ready, now, ttl).await?;
        ingested.remove_replaced_variants();
        Ok((asset, ingested))
    }

    /// Records the embedded cover of an audio file. Best effort: without it
    /// the audio simply has no picture.
    async fn attach_cover(&self, audio: &MediaAsset, ingested: &lc_media::ingest::IngestedMedia) {
        let Some(cover) = ingested.normalized.cover.as_ref() else {
            return;
        };
        if let Err(error) = assets::attach_cover(&self.db, audio, cover, self.clock.now()).await {
            tracing::warn!(
                asset_id = %audio.id.to_canonical(),
                error = %error,
                "pochette de l'audio non enregistrée"
            );
        }
    }

    /// Ends a failed ingestion of the row of `row_hash`.
    ///
    /// A row still `PROCESSING` becomes `FAILED` and loses its files. A
    /// playable row stays as it is: the row a forced refresh left playing, or
    /// one another ingestion made playable meanwhile. The cards that show it,
    /// in every guild, keep playing its media.
    async fn fail(
        &self,
        asset_id: lc_domain::MediaAssetId,
        row_hash: &str,
        error: &MediaError,
        now: time::UtcDateTime,
    ) {
        let _source_lock = lock_source_hash(row_hash).await;
        self.fail_locked(asset_id, row_hash, error, now).await;
    }

    /// [`Self::fail`], for a caller that holds the lock of the source.
    async fn fail_locked(
        &self,
        asset_id: lc_domain::MediaAssetId,
        row_hash: &str,
        error: &MediaError,
        now: time::UtcDateTime,
    ) {
        match assets::mark_failed(&self.db, asset_id, error, now).await {
            Ok(true) => self.discard_partial_files(row_hash),
            Ok(false) => {
                tracing::warn!(
                    asset_id = %asset_id.to_canonical(),
                    error = %error,
                    "ingestion en échec : le média déjà prêt reste servi"
                );
            }
            Err(failure) => {
                tracing::warn!(
                    asset_id = %asset_id.to_canonical(),
                    error = %failure,
                    "impossible de marquer l'asset média en échec"
                );
            }
        }
    }

    /// Supprime les fichiers de stockage d'une source dont l'ingestion a échoué.
    ///
    /// AUD-A2-007 : le fichier partiel, ou l'ancien fichier devenu orphelin, ne
    /// doit pas survivre à une ligne `FAILED`, sinon le disque se remplit sans
    /// référence en base. Best-effort : un échec de nettoyage est journalisé
    /// mais ne masque jamais l'erreur d'ingestion.
    fn discard_partial_files(&self, source_hash: &str) {
        match self.storage.remove_variants(source_hash) {
            Ok(0) => {}
            Ok(removed) => {
                tracing::debug!(
                    source_hash,
                    removed,
                    "variantes de la source en échec supprimées du stockage"
                );
            }
            Err(error) => {
                tracing::warn!(
                    source_hash,
                    error = %error,
                    "nettoyage des variantes de la source en échec impossible"
                );
            }
        }
    }
}

/// Retourne le pipeline partagé par processus pour un état d'application.
///
/// Utilisé par les routes qui n'instancient pas de [`MediaService`] complet
/// (board média) : sans cela, chaque requête construisait un nouveau client HTTP
/// et un nouveau sémaphore, contournant les budgets de cache et le compteur de
/// concurrence globaux (AUD-A2-006/A4-007).
pub fn shared_pipeline_for_state(state: &AppState) -> MediaServiceResult<Arc<MediaPipeline>> {
    shared_pipeline(&media_config_for_state(state))
}

/// Retourne le pipeline partagé, en l'initialisant au premier usage.
fn shared_pipeline(config: &MediaConfig) -> MediaServiceResult<Arc<MediaPipeline>> {
    if let Some(pipeline) = PIPELINE.get() {
        if pipeline.config() == config {
            return Ok(Arc::clone(pipeline));
        }
        // Different configuration (notably parallel tests with distinct storage
        // roots): never reuse a pipeline whose frozen configuration would write
        // to the wrong directory.
        tracing::debug!("configuration média différente du pipeline partagé : pipeline dédié");
        return Ok(Arc::new(MediaPipeline::new(config.clone())?));
    }

    let built = Arc::new(MediaPipeline::new(config.clone())?);
    // Si un autre thread a gagné la course, on garde son instance et on jette la
    // nôtre : les deux sont équivalentes (même configuration).
    if PIPELINE.set(Arc::clone(&built)).is_err() {
        tracing::debug!("pipeline média partagé déjà initialisé par un autre thread");
    }
    match PIPELINE.get() {
        Some(shared) if shared.config() == config => Ok(Arc::clone(shared)),
        _ => Ok(built),
    }
}

/// Millisecondes écoulées depuis `start`, saturées (`u64` pour un champ de log).
pub(crate) fn elapsed_ms(start: std::time::Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// For each clip, the index of the clip whose edit render it reuses.
///
/// Clips with the same source index and the same [`EditRecipe`] share one
/// render; the recipe is compared by its JSON serialization, so equal field
/// values make equal recipes whatever their construction. A clip without an
/// edit uses no render (`None`). A recipe that cannot be serialized never
/// shares a render, since its equality cannot be proven.
fn edit_render_groups(clips: &[ComposeClip]) -> Vec<Option<usize>> {
    let mut owners: HashMap<(usize, String), usize> = HashMap::new();
    let mut groups = Vec::with_capacity(clips.len());
    for (index, clip) in clips.iter().enumerate() {
        let Some(edit) = clip.edit.as_ref() else {
            groups.push(None);
            continue;
        };
        let owner = match serde_json::to_string(edit) {
            Ok(serialized) => *owners.entry((clip.source, serialized)).or_insert(index),
            Err(_) => index,
        };
        groups.push(Some(owner));
    }
    groups
}

/// The edit renders of [`edit_render_groups`]: each clip that renders its edit,
/// with every clip (itself included) that reads that render, in clip order.
fn edit_renders(groups: &[Option<usize>]) -> Vec<(usize, Vec<usize>)> {
    groups
        .iter()
        .enumerate()
        .filter(|(index, owner)| **owner == Some(*index))
        .map(|(index, _)| {
            let members = groups
                .iter()
                .enumerate()
                .filter(|(_, owner)| **owner == Some(index))
                .map(|(member, _)| member)
                .collect();
            (index, members)
        })
        .collect()
}

/// Checks that the file rendered from a clip's edit can feed its track.
///
/// The montage reads the picture of a video-track clip and the sound of an
/// audio-track clip; a rendered file without the expected stream would fail
/// inside ffmpeg with an unrelated message, so it is refused here with a
/// sentence for the user. A video produced with its sound is still valid on the
/// audio track, exactly like an unedited video source.
fn check_rendered_track(
    track: ComposeTrack,
    kind: MediaKind,
    with_audio: bool,
) -> Result<(), &'static str> {
    match track {
        ComposeTrack::Video if kind != MediaKind::Video => Err(
            "L’édition de ce clip ne produit pas de vidéo (fichier audio ou GIF) : elle ne peut pas rester sur la piste vidéo.",
        ),
        ComposeTrack::Audio if !with_audio => Err(
            "L’édition de ce clip ne produit pas de son : elle ne peut pas être posée sur la piste audio.",
        ),
        _ => Ok(()),
    }
}

/// Black borders of a stored video, read on its keyframes (see
/// `lc_media::crop`). A reading that fails or cannot decide keeps `known`, the
/// crop read before (on the first seconds of a stream); anything but a video
/// has none.
async fn stored_crop(
    config: &MediaConfig,
    stored: &lc_media::transcode::NormalizedMedia,
    known: Option<lc_domain::VideoCrop>,
) -> Option<lc_domain::VideoCrop> {
    if stored.kind != MediaKind::Video {
        return None;
    }
    let reading = lc_media::crop::detect_in_file(config, &stored.storage_path).await;
    if let Err(error) = &reading {
        tracing::warn!(error = %error.summary(), "lecture des bandes noires impossible");
    }
    crop_after_reading(reading.ok(), known)
}

/// The crop a stored file keeps after its reading (`None`: the reading
/// failed): a verdict replaces the crop read before, a doubt keeps it.
fn crop_after_reading(
    verdict: Option<CropVerdict>,
    known: Option<lc_domain::VideoCrop>,
) -> Option<lc_domain::VideoCrop> {
    match verdict {
        Some(CropVerdict::Cropped(crop)) => Some(crop),
        Some(CropVerdict::Uncropped) => None,
        Some(CropVerdict::Undecided) | None => known,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use lc_db::DbConfig;
    use lc_domain::entities::MediaAsset;
    use lc_domain::enums::{MediaKind, MediaStatus};
    use lc_domain::ids::MediaAssetId;
    use lc_domain::SystemClock;
    use lc_media::error::MediaErrorCode;
    use lc_media::source::source_hash;
    use time::{Duration, UtcDateTime};

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        db: Db,
        config: MediaConfig,
    }

    #[tokio::test]
    async fn a_stored_sound_has_no_crop_and_an_unread_video_keeps_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let stream = lc_domain::VideoCrop::new(3_406, 0, 3_437, 0);
        let stored = |kind| lc_media::transcode::NormalizedMedia {
            kind,
            mime: "video/mp4".into(),
            duration_sec: Some(6),
            duration_cs: Some(600),
            width: Some(720),
            height: Some(1280),
            is_vertical: true,
            // Nothing there: the reading fails.
            storage_path: dir.path().join("missing.mp4"),
            size_bytes: 0,
            has_audio: true,
            cover: None,
        };
        let config = MediaConfig::default();
        assert_eq!(
            stored_crop(&config, &stored(MediaKind::Audio), stream).await,
            None
        );
        assert_eq!(
            stored_crop(&config, &stored(MediaKind::Image), stream).await,
            None
        );
        assert_eq!(
            stored_crop(&config, &stored(MediaKind::Video), stream).await,
            stream
        );
    }

    #[test]
    fn a_stored_file_verdict_replaces_the_stream_crop_and_a_doubt_keeps_it() {
        let stream = lc_domain::VideoCrop::new(3_406, 0, 3_437, 0);
        let stored = lc_domain::VideoCrop::new(1_000, 500, 1_000, 500).unwrap();
        assert_eq!(
            crop_after_reading(Some(CropVerdict::Cropped(stored)), stream),
            Some(stored)
        );
        assert_eq!(
            crop_after_reading(Some(CropVerdict::Uncropped), stream),
            None
        );
        assert_eq!(
            crop_after_reading(Some(CropVerdict::Undecided), stream),
            stream
        );
        assert_eq!(crop_after_reading(None, stream), stream);
        assert_eq!(crop_after_reading(Some(CropVerdict::Undecided), None), None);
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("dossier temporaire");
        let mut config = MediaConfig::default();
        config.storage.directory = dir.path().join("media");
        Fixture {
            _dir: dir,
            db: Db::open_in_memory(&DbConfig::default())
                .await
                .expect("base de test"),
            config,
        }
    }

    async fn insert_ready_asset(
        fixture: &Fixture,
        source_url: &str,
        hash: &str,
        storage_path: &std::path::Path,
    ) -> MediaAsset {
        let now = UtcDateTime::now();
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: hash.to_owned(),
            source_url: source_url.to_owned(),
            source_title: None,
            kind: MediaKind::Video,
            mime: "video/mp4".into(),
            duration_sec: Some(5),
            duration_cs: Some(500),
            width: None,
            height: None,
            is_vertical: false,
            crop: None,
            storage_path: storage_path.to_string_lossy().into_owned(),
            size_bytes: 4,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: now,
            expires_at: now + Duration::hours(1),
            created_at: now,
        };
        fixture
            .db
            .media_assets()
            .insert(&asset)
            .await
            .expect("asset inséré");
        asset
    }

    /// The card of a played link keeps its link and its title: the stream is
    /// stored like an upload, whose identity must not replace the link's.
    #[tokio::test]
    async fn a_finished_stream_keeps_the_identity_of_its_link() {
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");
        let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let source = lc_media::source::MediaSource::from_raw(url).expect("source");
        let asset =
            assets::begin_processing(&fixture.db, &source, UtcDateTime::now(), Duration::hours(1))
                .await
                .expect("row");
        sqlx::query("UPDATE media_assets SET source_title = 'Le vrai titre' WHERE id = ?")
            .bind(asset.id.to_canonical())
            .execute(fixture.db.pool())
            .await
            .expect("title");
        let spool = fixture._dir.path().join("spool.png");
        std::fs::write(&spool, crate::media::progressive_tests::TINY_PNG).expect("spool");

        let ready = service
            .finish_progressive(asset.id, &spool, Some("image/png"))
            .await
            .expect("finished");

        assert!(ready.is_ready());
        assert_eq!(ready.source_url, source.canonical_url);
        assert_eq!(ready.source_hash, source.source_hash);
        assert_eq!(ready.source_title.as_deref(), Some("Le vrai titre"));
    }

    /// Runs the configured ffmpeg for a test file.
    fn make_with_ffmpeg(config: &MediaConfig, args: &[&str], output: &Path) {
        let status = std::process::Command::new(&config.tools.ffmpeg)
            .args(["-v", "error", "-y"])
            .args(args)
            .arg(output)
            .status()
            .expect("ffmpeg");
        assert!(status.success(), "{args:?}");
    }

    /// A streamed sound is stored as it was played (exact level) or rendered
    /// again (estimated level). Its output has no picture: the cover comes from
    /// the downloaded file, like in the classic ingestion.
    #[tokio::test]
    #[ignore = "needs ffmpeg"]
    async fn a_finalized_sound_keeps_its_link_and_its_cover() {
        use lc_media::transcode::AudioLevel;
        for (outcome, covered) in [
            (
                NormalizedOutcome::Exact {
                    level: AudioLevel::Keep,
                },
                true,
            ),
            (
                NormalizedOutcome::Estimated {
                    level: AudioLevel::Keep,
                },
                false,
            ),
        ] {
            let fixture = fixture().await;
            let dir = fixture._dir.path();
            let (main, output) = (dir.join("main.mp3"), dir.join("output.mp3"));
            let sine = ["-f", "lavfi", "-i", "sine=d=3"];
            make_with_ffmpeg(&fixture.config, &sine, &output);
            let picture = ["-f", "lavfi", "-i", "testsrc=s=160x120:d=1:r=1"];
            let cover = ["-c:v", "png", "-disposition:v:0", "attached_pic"];
            let args = if covered {
                [&sine[..], &picture, &["-map", "0:a", "-map", "1:v"], &cover].concat()
            } else {
                sine.to_vec()
            };
            make_with_ffmpeg(&fixture.config, &args, &main);
            let service = MediaService::new(
                fixture.config.clone(),
                fixture.db.clone(),
                Arc::new(SystemClock),
            )
            .expect("service");
            let source = lc_media::source::MediaSource::from_raw("https://example.com/song.mp3")
                .expect("source");
            let asset = assets::begin_processing(
                &fixture.db,
                &source,
                UtcDateTime::now(),
                Duration::hours(1),
            )
            .await
            .expect("row");
            let inputs = FinalizeInputs {
                output,
                main,
                audio: None,
            };

            let ready = service
                .finalize_progressive(asset.id, &inputs, &outcome, false)
                .await
                .expect("finalized");

            assert!(ready.is_ready());
            assert_eq!(ready.kind, MediaKind::Audio);
            assert_eq!(ready.source_url, source.canonical_url);
            assert!((295..=315).contains(&ready.duration_cs.unwrap_or(0)));
            let picture: Option<String> =
                sqlx::query_scalar("SELECT cover_asset_id FROM media_assets WHERE id = ?")
                    .bind(ready.id.to_canonical())
                    .fetch_one(fixture.db.pool())
                    .await
                    .expect("cover");
            assert_eq!(picture.is_some(), covered, "{outcome:?}");
        }
    }

    #[tokio::test]
    async fn cache_hit_does_not_call_the_pipeline() {
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        let url = "https://example.com/video-cache";
        let path = fixture._dir.path().join("cached.mp4");
        tokio::fs::write(&path, b"data")
            .await
            .expect("fichier de cache");
        let asset = insert_ready_asset(&fixture, url, &source_hash(url), &path).await;

        let ingested = service
            .ingest(Some(url), None, false)
            .await
            .expect("cache hit");
        assert_eq!(ingested.id, asset.id);
        assert_eq!(ingested.status, MediaStatus::Ready);
    }

    /// Journal de test : un writer en mémoire branché sur un subscriber local.
    #[derive(Clone, Default)]
    struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLog {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }

        /// Vide le journal (le reliquat d'un préchauffage ne doit pas être asserté).
        fn clear(&self) {
            self.0.lock().unwrap().clear();
        }
    }

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            match self.0.lock() {
                Ok(mut log) => {
                    log.extend_from_slice(buffer);
                    Ok(buffer.len())
                }
                Err(_) => Err(std::io::Error::other("journal de test empoisonné")),
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Installe un subscriber local qui écrit dans `captured`.
    ///
    /// Le test appelant doit préchauffer le site d'appel puis appeler
    /// `tracing::callsite::rebuild_interest_cache()` : `tracing` fige l'intérêt
    /// d'un site à sa première émission, et un autre test du binaire peut l'avoir
    /// émis sans subscriber avant que celui-ci soit posé.
    fn install_captured_subscriber(captured: &CapturedLog) -> tracing::subscriber::DefaultGuard {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    // Ce que protège ce test : un cache hit publie une ligne INFO qui porte le
    // décompte des durées et marque le cache ; sans elle, une ingestion
    // instantanée ne se distingue pas d'une ingestion lente dans les journaux.
    #[tokio::test(flavor = "current_thread")]
    async fn cache_hit_logs_the_serving_timings() {
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        let url = "https://example.com/video-cache-log";
        let path = fixture._dir.path().join("cached-log.mp4");
        tokio::fs::write(&path, b"data")
            .await
            .expect("fichier de cache");
        insert_ready_asset(&fixture, url, &source_hash(url), &path).await;

        let captured = CapturedLog::default();
        let _guard = install_captured_subscriber(&captured);

        // `tracing` fige l'intérêt d'un site d'appel à sa première émission : un
        // autre test du binaire a pu l'émettre sans subscriber et le figer à
        // « jamais ». Ce premier hit enregistre le site, le rebuild le réévalue
        // avec notre subscriber local, et le second est capturé quel que soit
        // l'ordre d'exécution des tests.
        service
            .ingest(Some(url), None, false)
            .await
            .expect("cache hit pour le préchauffage");
        tracing::callsite::rebuild_interest_cache();
        captured.clear();

        service
            .ingest(Some(url), None, false)
            .await
            .expect("cache hit");

        let log = captured.text();
        assert!(
            log.contains("ingestion : asset média servi depuis le cache"),
            "{log}"
        );
        assert!(log.contains("cache=\"hit\""), "{log}");
        assert!(log.contains("resolve_ms="), "{log}");
        assert!(log.contains("total_ms="), "{log}");
    }

    #[tokio::test]
    async fn force_refresh_bypasses_the_upload_cache() {
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        let digest = "a".repeat(64);
        let cache_key = format!("upload:sha256:{digest}");
        let cached_path = fixture._dir.path().join("cached.bin");
        tokio::fs::write(&cached_path, b"cached")
            .await
            .expect("fichier en cache");
        let asset =
            insert_ready_asset(&fixture, "upload:cached.bin", &cache_key, &cached_path).await;

        let missing = fixture._dir.path().join("missing.bin");
        let reused = service
            .ingest_file_with_cache(&missing, "missing.bin", Some("video/mp4"), &digest, false)
            .await
            .expect("cache hit");
        assert_eq!(reused.id, asset.id);

        let error = service
            .ingest_file_with_cache(&missing, "missing.bin", Some("video/mp4"), &digest, true)
            .await
            .expect_err("le contournement aurait dû relancer le pipeline");
        assert!(
            error.media_error().is_some(),
            "erreur média attendue : {error:?}"
        );
        // The refresh failed: the media it was meant to replace still plays.
        let stored = fixture
            .db
            .media_assets()
            .get_by_source_hash(&cache_key)
            .await
            .expect("lecture")
            .expect("asset existant");
        assert_eq!(stored.id, asset.id);
        assert_eq!(stored.status, MediaStatus::Ready);
    }

    /// A row deleted while its media was converted (an admin purge) gets a
    /// new one: published files never stay without a row pointing at them.
    #[tokio::test]
    async fn settle_gives_a_new_row_to_a_media_whose_row_is_gone() {
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");
        let digest = "b".repeat(64);
        let input = fixture._dir.path().join("vanished.png");
        std::fs::write(&input, crate::media::progressive_tests::TINY_PNG).expect("image");
        let source = MediaSource::from_upload("vanished.png", &digest);
        let staged = service
            .pipeline
            .stage_local_file_with_hash(&input, "vanished.png", Some("image/png"), &digest)
            .await
            .expect("conversion");
        let gone = MediaAssetId::new_v4();

        let (asset, _ingested) = service
            .settle(
                gone,
                &source,
                staged,
                UtcDateTime::now(),
                assets::cache_ttl(&fixture.config),
            )
            .await
            .expect("a new row");

        assert_ne!(asset.id, gone);
        assert_eq!(asset.status, MediaStatus::Ready);
        let row = fixture
            .db
            .media_assets()
            .get_by_source_hash(&source.source_hash)
            .await
            .expect("lecture")
            .expect("ligne recréée");
        assert_eq!(row.id, asset.id);
        assert_eq!(row.status, MediaStatus::Ready);
        assert_eq!(
            std::fs::read(&row.storage_path).ok().as_deref(),
            Some(crate::media::progressive_tests::TINY_PNG)
        );
    }

    /// What a test waits before it says that a future is stuck on a lock.
    const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

    /// The row of a short link that was not followed bears another hash than
    /// the media: `settle` writes it under its lock too, so a purge or
    /// another ingestion of that row never crosses the swap.
    #[tokio::test]
    async fn settle_waits_for_the_lock_of_a_row_of_another_hash() {
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");
        let digest = "c".repeat(64);
        let input = fixture._dir.path().join("crossed.png");
        std::fs::write(&input, crate::media::progressive_tests::TINY_PNG).expect("image");
        let staged = service
            .pipeline
            .stage_local_file_with_hash(&input, "crossed.png", Some("image/png"), &digest)
            .await
            .expect("conversion");
        let row_source = MediaSource::from_upload("row.png", &"d".repeat(64));
        let now = UtcDateTime::now();
        let ttl = assets::cache_ttl(&fixture.config);
        let row = assets::begin_processing(&fixture.db, &row_source, now, ttl)
            .await
            .expect("ligne");
        let busy = lock_source_hash(&row_source.source_hash).await;

        let settled = {
            let settling = service.settle(row.id, &row_source, staged, now, ttl);
            tokio::pin!(settling);
            let waits = tokio::time::timeout(LOCK_WAIT, &mut settling)
                .await
                .is_err();
            assert!(waits, "the row is written under its own lock");
            assert_eq!(status_of(&fixture, row.id).await, MediaStatus::Processing);
            drop(busy);
            settling.await
        };

        let (asset, _ingested) = settled.expect("settled");
        assert_eq!(asset.id, row.id);
        assert_eq!(asset.status, MediaStatus::Ready);
    }

    /// A failure is recorded under the lock of its source: it never removes
    /// the files another ingestion of the same media is publishing.
    #[tokio::test]
    async fn a_failure_waits_for_the_lock_of_its_source() {
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");
        let source = MediaSource::from_upload("late.png", &"e".repeat(64));
        let now = UtcDateTime::now();
        let ttl = assets::cache_ttl(&fixture.config);
        let row = assets::begin_processing(&fixture.db, &source, now, ttl)
            .await
            .expect("ligne");
        let error = MediaError::new(MediaErrorCode::DownloadFailed, "trop tard");
        let busy = lock_source_hash(&source.source_hash).await;

        {
            let failing = service.fail(row.id, &source.source_hash, &error, now);
            tokio::pin!(failing);
            let waits = tokio::time::timeout(LOCK_WAIT, &mut failing).await.is_err();
            assert!(waits, "the failure is recorded under the lock");
            assert_eq!(status_of(&fixture, row.id).await, MediaStatus::Processing);
            drop(busy);
            failing.await;
        }

        assert_eq!(status_of(&fixture, row.id).await, MediaStatus::Failed);
    }

    /// A live takes the place of its row under the lock of its source, like
    /// any other ingestion of it.
    #[tokio::test]
    async fn a_live_waits_for_the_lock_of_its_source() {
        let mut fixture = fixture().await;
        fixture.config.tools.ytdlp = fake_ytdlp("fake-ytdlp-probe-online");
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");
        let hash = source_hash("https://www.twitch.tv/lockedchannel");
        let busy = lock_source_hash(&hash).await;

        let ingestion = tokio::spawn(async move {
            service
                .ingest(Some("https://www.twitch.tv/lockedchannel"), None, false)
                .await
        });
        // The row of the live is written just before its lock is asked for.
        let assets = fixture.db.media_assets();
        let row = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if let Some(row) = assets.get_by_source_hash(&hash).await.expect("lecture") {
                    break row;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the row of the live");
        tokio::time::sleep(LOCK_WAIT).await;
        assert_eq!(status_of(&fixture, row.id).await, MediaStatus::Processing);
        assert!(!ingestion.is_finished());
        drop(busy);

        let asset = ingestion.await.expect("task").expect("direct en cours");
        assert_eq!(asset.id, row.id);
        assert_eq!(asset.kind, MediaKind::Live);
        assert_eq!(asset.status, MediaStatus::Ready);
    }

    /// Status of a row, read again from the database.
    async fn status_of(fixture: &Fixture, asset_id: MediaAssetId) -> MediaStatus {
        fixture
            .db
            .media_assets()
            .get(asset_id)
            .await
            .expect("lecture")
            .expect("ligne")
            .status
    }

    /// Hors lien court, l'identité écrite est celle de `MediaSource` : la
    /// résolution n'est tentée que pour `vm.tiktok.com` et consorts. Sinon une
    /// source locale (`file:`, `gtts:`) ou une URL canonique passerait par la
    /// garde d'ingestion, qui les refuse.
    #[tokio::test]
    async fn resolve_ingest_source_only_follows_short_links() {
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        for raw in [
            "https://www.tiktok.com/@alexandro.dance/video/7706300590749535495?_r=1&_t=ZG-9Beyix5zRNQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42",
            "file:/chemin/video.mp4",
        ] {
            let source = service
                .resolve_ingest_source(raw)
                .await
                .expect("source d'ingestion");
            assert_eq!(
                source,
                MediaSource::from_raw(raw).expect("source brute"),
                "identité brute conservée pour {raw}"
            );
        }
    }

    #[tokio::test]
    async fn pipeline_failure_marks_the_asset_failed() {
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        let raw = "file:/chemin/inexistant/lc-server-test.mp4";
        let result = service.ingest(None, Some(raw), true).await;
        assert!(result.is_err());

        let stored = fixture
            .db
            .media_assets()
            .get_by_source_hash(&source_hash(&lc_media::source::canonicalize_source_url(
                raw,
            )))
            .await
            .expect("lecture")
            .expect("asset créé");
        assert_eq!(stored.status, MediaStatus::Failed);
        let error = stored.error.expect("message d'erreur");
        assert!(error.starts_with('['), "erreur formatée legacy : {error}");
    }

    #[tokio::test]
    async fn force_refresh_failure_removes_partial_files() {
        // AUD-A2-007 / COR-15-5 : un rafraîchissement forcé qui échoue ne doit
        // pas laisser de variantes orphelines sur disque.
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        let raw = "file:/chemin/inexistant/lc-server-test-cleanup.mp4";
        let source = lc_media::source::MediaSource::from_raw(raw).expect("source");
        let variant = fixture
            .config
            .storage
            .directory
            .join(format!("{}.mp4", source.source_hash));
        tokio::fs::create_dir_all(&fixture.config.storage.directory)
            .await
            .expect("répertoire");
        tokio::fs::write(&variant, b"partiel")
            .await
            .expect("fichier partiel");

        let result = service.ingest(Some(raw), None, true).await;
        assert!(result.is_err());
        assert!(
            !tokio::fs::try_exists(&variant).await.expect("stat"),
            "la variante partielle aurait dû être supprimée"
        );
    }

    #[tokio::test]
    async fn missing_source_is_rejected() {
        let fixture = fixture().await;
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        let error = service
            .ingest(None, None, false)
            .await
            .expect_err("aucune source");
        let media = error.media_error().expect("erreur média");
        assert_eq!(media.code(), MediaErrorCode::UnsupportedSource);
    }

    /// yt-dlp test double shipped with the sources.
    fn fake_ytdlp(name: &str) -> std::path::PathBuf {
        let extension = if cfg!(windows) { "cmd" } else { "sh" };
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/media/fixtures")
            .join(format!("{name}.{extension}"))
    }

    #[tokio::test]
    async fn a_running_live_becomes_a_ready_live_asset() {
        let mut fixture = fixture().await;
        fixture.config.tools.ytdlp = fake_ytdlp("fake-ytdlp-probe-online");
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        let asset = service
            .ingest(
                Some("https://www.twitch.tv/SomeChannel?referrer=raid"),
                None,
                false,
            )
            .await
            .expect("direct en cours");
        assert_eq!(asset.kind, MediaKind::Live);
        assert_eq!(asset.status, MediaStatus::Ready);
        assert_eq!(asset.source_url, "https://www.twitch.tv/somechannel");
        assert_eq!(
            asset.source_hash,
            source_hash("https://www.twitch.tv/somechannel")
        );
        assert_eq!(asset.source_title.as_deref(), Some("lofi radio"));
        assert_eq!(asset.mime, "video/mp4");
        assert_eq!((asset.duration_sec, asset.duration_cs), (None, None));
        assert_eq!((asset.storage_path.as_str(), asset.size_bytes), ("", 0));
        let (status, _) = fixture
            .db
            .media_assets()
            .live_status(asset.id)
            .await
            .unwrap()
            .expect("statut du direct");
        assert_eq!(status, lc_domain::LiveStatus::Online);

        // Added again, about to expire: the same asset, probed again (never a
        // cache hit), kept for a whole cache period again.
        sqlx::query("UPDATE media_assets SET expires_at = ? WHERE id = ?")
            .bind((SystemClock.now() + time::Duration::minutes(1)).unix_timestamp() * 1_000)
            .bind(asset.id.to_canonical())
            .execute(fixture.db.pool())
            .await
            .unwrap();
        let again = service
            .ingest(Some("https://twitch.tv/somechannel"), None, false)
            .await
            .expect("direct toujours en cours");
        assert_eq!(again.id, asset.id);
        assert!(
            again.expires_at > SystemClock.now() + time::Duration::hours(1),
            "{:?}",
            again.expires_at
        );
    }

    /// A video link that fails for another reason is not taken for a live.
    #[tokio::test]
    async fn a_failed_video_link_keeps_its_own_error() {
        let mut fixture = fixture().await;
        fixture.config.tools.ytdlp = fake_ytdlp("fake-ytdlp-probe-offline");
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        let error = service
            .ingest(
                Some("https://www.youtube.com/watch?v=jfKfPfyJRdk"),
                None,
                false,
            )
            .await
            .expect_err("téléchargement en échec");
        let media = error.media_error().expect("erreur média");
        assert_ne!(media.code(), MediaErrorCode::LiveOffline, "{media:?}");
    }

    /// A video link that turns out to be a running live becomes a live.
    #[tokio::test]
    async fn a_video_link_of_a_running_live_becomes_a_live() {
        let mut fixture = fixture().await;
        fixture.config.tools.ytdlp = fake_ytdlp("fake-ytdlp-probe-online");
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        let asset = service
            .ingest(
                Some("https://www.youtube.com/watch?v=jfKfPfyJRdk"),
                None,
                false,
            )
            .await
            .expect("direct en cours");
        assert_eq!(asset.kind, MediaKind::Live);
        assert_eq!(asset.status, MediaStatus::Ready);
    }

    #[tokio::test]
    async fn an_offline_live_is_refused_and_creates_nothing() {
        let mut fixture = fixture().await;
        fixture.config.tools.ytdlp = fake_ytdlp("fake-ytdlp-probe-offline");
        let service = MediaService::new(
            fixture.config.clone(),
            fixture.db.clone(),
            Arc::new(SystemClock),
        )
        .expect("service");

        let error = service
            .ingest(Some("https://www.twitch.tv/somechannel"), None, false)
            .await
            .expect_err("direct hors ligne");
        let MediaServiceError::Media(media) = error else {
            panic!("erreur média attendue : {error:?}");
        };
        assert_eq!(media.code(), MediaErrorCode::LiveOffline);
        assert!(fixture
            .db
            .media_assets()
            .get_by_source_hash(&source_hash("https://www.twitch.tv/somechannel"))
            .await
            .unwrap()
            .is_none());
    }

    fn edited_clip(source: usize, edit: EditRecipe) -> ComposeClip {
        ComposeClip {
            source,
            edit: Some(edit),
            ..ComposeClip::default()
        }
    }

    #[test]
    fn clips_with_the_same_source_and_edit_share_one_render() {
        let mut later = edited_clip(0, EditRecipe::default());
        later.start_sec = 4.0;
        later.in_sec = 2.0;
        later.out_sec = 4.0;
        let groups = edit_render_groups(&[edited_clip(0, EditRecipe::default()), later]);
        assert_eq!(groups, vec![Some(0), Some(0)]);
    }

    #[test]
    fn the_same_edit_on_two_sources_uses_two_renders() {
        let groups = edit_render_groups(&[
            edited_clip(0, EditRecipe::default()),
            edited_clip(1, EditRecipe::default()),
        ]);
        assert_eq!(groups, vec![Some(0), Some(1)]);
    }

    #[test]
    fn two_edits_on_one_source_use_two_renders() {
        let faster = EditRecipe {
            speed: 2.0,
            ..EditRecipe::default()
        };
        let groups = edit_render_groups(&[
            edited_clip(0, EditRecipe::default()),
            edited_clip(0, faster),
        ]);
        assert_eq!(groups, vec![Some(0), Some(1)]);
    }

    #[test]
    fn clips_without_an_edit_use_no_render() {
        let plain = ComposeClip {
            source: 0,
            ..ComposeClip::default()
        };
        let groups = edit_render_groups(&[
            plain.clone(),
            edited_clip(2, EditRecipe::default()),
            plain,
            edited_clip(2, EditRecipe::default()),
        ]);
        assert_eq!(groups, vec![None, Some(1), None, Some(1)]);
    }

    #[test]
    fn each_edit_is_rendered_once_for_exactly_its_clips() {
        // Clip 1 and 3 share a render, clip 4 has its own, 0 and 2 none.
        let renders = edit_renders(&[None, Some(1), None, Some(1), Some(4)]);
        assert_eq!(renders, vec![(1, vec![1, 3]), (4, vec![4])]);
        assert!(edit_renders(&[None, None]).is_empty());
    }

    #[test]
    fn media_compose_edit_refuses_an_audio_output_on_a_video_track() {
        let error = check_rendered_track(ComposeTrack::Video, MediaKind::Audio, true)
            .expect_err("une sortie audio ne peut pas rester sur la piste vidéo");
        assert!(error.contains("piste vidéo"), "{error}");
        assert!(
            check_rendered_track(ComposeTrack::Video, MediaKind::Image, false).is_err(),
            "un GIF n’a pas de flux vidéo exploitable par le montage"
        );
        assert!(check_rendered_track(ComposeTrack::Video, MediaKind::Video, true).is_ok());
        assert!(check_rendered_track(ComposeTrack::Video, MediaKind::Video, false).is_ok());
    }

    #[test]
    fn media_compose_edit_refuses_a_silent_output_on_an_audio_track() {
        let error = check_rendered_track(ComposeTrack::Audio, MediaKind::Video, false)
            .expect_err("une vidéo sans son ne peut pas être posée sur la piste audio");
        assert!(error.contains("piste audio"), "{error}");
        assert!(
            check_rendered_track(ComposeTrack::Audio, MediaKind::Image, false).is_err(),
            "un GIF n’a pas de piste audio"
        );
        assert!(check_rendered_track(ComposeTrack::Audio, MediaKind::Audio, true).is_ok());
        // A video edited with its sound stays usable on A1, like any source.
        assert!(check_rendered_track(ComposeTrack::Audio, MediaKind::Video, true).is_ok());
    }
}
