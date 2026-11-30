//! Flux progressifs : un MP4 direct est lisible avant la fin de son
//! téléchargement.
//!
//! Le registre garde, par asset, la source en cours de flux et les métadonnées
//! lues dans son en-tête (`mvhd`). C'est ce qui permet de créer le job de
//! lecture — donc d'envoyer la trame `play` à l'overlay — dès que le serveur a
//! de quoi démarrer le média, et de servir les octets déjà reçus au fil de
//! l'eau. La normalisation complète suit ensuite en tâche détachée
//! ([`MediaService::finish_progressive`]), pour que le média finisse `READY`
//! dans le cache et redevienne un média ordinaire.
//!
//! Ce mode est volontairement limité aux sources HTTP directes dont le MP4 est
//! lisible en flux (`moov` avant `mdat`) : YouTube produit deux flux DASH à
//! muxer, et un MP4 qui place `moov` en fin de fichier ne peut pas commencer à
//! jouer avant la fin du téléchargement. Dans ces cas, `start` échoue et
//! l'ingestion classique reprend son cours.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use lc_domain::{GuildId, MediaAsset, MediaAssetId, MediaKind};
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::stream::{ProgressiveHead, ProgressiveStream};
use time::UtcDateTime;
use tokio::sync::RwLock;

use super::assets;
use super::errors::MediaServiceError;
use super::service::MediaService;
use super::MediaServiceResult;

/// Nombre maximal de flux simultanés. Un flux occupe un spool disque et une
/// connexion : au-delà, on refuse poliment plutôt que de laisser la machine
/// saturer.
pub const MAX_PROGRESSIVE_STREAMS: usize = 32;

/// Sous-répertoire du stockage média où vivent les spools progressifs.
pub const PROGRESSIVE_SPOOL_DIR: &str = "progressive";

/// Source d'un flux déjà ouvert, réduite à ce dont le serveur a besoin.
///
/// Le trait existe pour que les tests puissent fournir une source en mémoire
/// sans réseau (le garde SSRF de `lc-media` refuse loopback).
#[async_trait]
pub trait ProgressiveSource: Send + Sync {
    /// Métadonnées lues dans l'en-tête du média.
    fn head(&self) -> &ProgressiveHead;
    /// Fichier spool où le flux écrit les octets reçus.
    fn spool_path(&self) -> &Path;
    /// Octets déjà écrits dans le spool.
    fn received_bytes(&self) -> u64;
    /// Vrai quand la source a fini d'écrire (succès ou échec).
    fn is_finished(&self) -> bool;
    /// Lit au plus `max` octets à `offset`, en attendant qu'ils arrivent.
    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>>;
    /// Attend la fin du flux et renvoie la taille totale.
    async fn finish(&self) -> MediaResult<u64>;
    /// Coupe la pompe et supprime le spool au mieux.
    fn abort(&self);
}

#[async_trait]
impl ProgressiveSource for ProgressiveStream {
    fn head(&self) -> &ProgressiveHead {
        ProgressiveStream::head(self)
    }

    fn spool_path(&self) -> &Path {
        ProgressiveStream::spool_path(self)
    }

    fn received_bytes(&self) -> u64 {
        ProgressiveStream::received_bytes(self)
    }

    fn is_finished(&self) -> bool {
        ProgressiveStream::is_finished(self)
    }

    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        ProgressiveStream::read_at(self, offset, max).await
    }

    async fn finish(&self) -> MediaResult<u64> {
        ProgressiveStream::finish(self).await
    }

    fn abort(&self) {
        ProgressiveStream::abort(self);
    }
}

/// Résultat du démarrage d'un flux pour une ingestion.
pub enum ProgressiveStart {
    /// Le média est déjà dans le cache : rien à diffuser, l'asset `READY` est
    /// rendu pour que l'ingestion classique le présente sans le retélécharger.
    Cached(MediaAsset),
    /// Un flux est ouvert : `asset` est la ligne `PROCESSING` à faire jouer.
    Streaming {
        asset: MediaAsset,
        head: ProgressiveHead,
    },
}

/// Entrée du registre pour un asset en cours de flux.
struct Entry {
    /// Guilde à prévenir quand le média devient `READY`.
    guild_id: GuildId,
    source: Arc<dyn ProgressiveSource>,
    duration_cs: Option<i64>,
    kind: MediaKind,
}

/// Flux sorti du registre, prêt pour la phase de fin.
pub struct Taken {
    pub guild_id: GuildId,
    pub source: Arc<dyn ProgressiveSource>,
    pub kind: MediaKind,
    pub duration_cs: Option<i64>,
}

/// Registre des flux progressifs en cours (un par asset).
#[derive(Default)]
pub struct ProgressiveRegistry {
    entries: RwLock<HashMap<MediaAssetId, Entry>>,
}

impl ProgressiveRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Nombre de flux ouverts (tests et diagnostic).
    pub async fn len(&self) -> usize {
        self.entries.read().await.len()
    }

    /// Vrai quand aucun flux n'est ouvert.
    pub async fn is_empty(&self) -> bool {
        self.entries.read().await.is_empty()
    }

    /// Démarre un flux pour `raw` si la source s'y prête.
    ///
    /// Un asset déjà en cache est rendu tel quel ([`ProgressiveStart::Cached`]) :
    /// le chemin classique s'en occupe sans retélécharger. Une source qui ne se
    /// prête pas au flux (YouTube, HTML, `moov` en fin) renvoie une erreur : à
    /// l'appelant de retomber sur l'ingestion complète.
    pub async fn start(
        &self,
        service: &MediaService,
        raw: &str,
        guild_id: &GuildId,
        now: UtcDateTime,
    ) -> MediaServiceResult<ProgressiveStart> {
        let config = service.config();
        let ttl = assets::cache_ttl(config);
        let source = service.resolve_ingest_source(raw).await?;

        if let Some(cached) =
            assets::find_reusable(service.db(), config, &source.source_hash, now).await?
        {
            return Ok(ProgressiveStart::Cached(cached));
        }

        if self.entries.read().await.len() >= MAX_PROGRESSIVE_STREAMS {
            return Err(MediaServiceError::Media(MediaError::new(
                MediaErrorCode::UnsupportedSource,
                "trop de flux progressifs simultanés",
            )));
        }

        let spool_dir = service.storage().root().join(PROGRESSIVE_SPOOL_DIR);
        let stream = ProgressiveStream::open(config, raw, &spool_dir).await?;
        let head = stream.head().clone();

        let asset = assets::begin_processing(service.db(), &source, now, ttl).await?;
        assets::update_progressive_metadata(service.db(), asset.id, &head, now).await?;
        // La ligne relue porte la durée : la trame `play` peut partir sans
        // attendre la normalisation.
        let asset = service
            .db()
            .media_assets()
            .get(asset.id)
            .await?
            .unwrap_or(asset);

        let kind = asset.kind;
        let duration_cs = head.duration_cs.filter(|value| *value > 0);
        self.entries.write().await.insert(
            asset.id,
            Entry {
                guild_id: guild_id.clone(),
                source: Arc::new(stream),
                duration_cs,
                kind,
            },
        );

        Ok(ProgressiveStart::Streaming { asset, head })
    }

    /// Source d'un flux actif (clone du `Arc`) pour le servir.
    pub async fn source(&self, asset_id: &MediaAssetId) -> Option<Arc<dyn ProgressiveSource>> {
        self.entries
            .read()
            .await
            .get(asset_id)
            .map(|entry| Arc::clone(&entry.source))
    }

    /// Vrai tant qu'un flux existe pour cet asset.
    pub async fn is_active(&self, asset_id: &MediaAssetId) -> bool {
        self.entries.read().await.contains_key(asset_id)
    }

    /// Durée lue dans l'en-tête du flux, si elle est connue.
    pub async fn duration_cs(&self, asset_id: &MediaAssetId) -> Option<i64> {
        self.entries
            .read()
            .await
            .get(asset_id)
            .and_then(|entry| entry.duration_cs)
    }

    /// Guilde à prévenir quand ce flux devient `READY`.
    ///
    /// Le flux reste dans le registre pendant sa phase de fin : la route média
    /// doit continuer à servir le spool tant que la normalisation n'a pas
    /// produit le fichier final (lire l'entrée ne la retire pas).
    pub async fn guild_of(&self, asset_id: &MediaAssetId) -> Option<GuildId> {
        self.entries
            .read()
            .await
            .get(asset_id)
            .map(|entry| entry.guild_id.clone())
    }

    /// Lit des octets d'un flux actif, sans bloquer s'il a déjà disparu.
    pub async fn read_at(
        &self,
        asset_id: &MediaAssetId,
        offset: u64,
        max: usize,
    ) -> Option<MediaResult<Vec<u8>>> {
        let source = self.source(asset_id).await?;
        Some(source.read_at(offset, max).await)
    }

    /// Retire le flux du registre et le rend à la phase de fin.
    pub async fn take(&self, asset_id: &MediaAssetId) -> Option<Taken> {
        let entry = self.entries.write().await.remove(asset_id)?;
        Some(Taken {
            guild_id: entry.guild_id,
            source: entry.source,
            kind: entry.kind,
            duration_cs: entry.duration_cs,
        })
    }

    /// Abandonne un flux et supprime son spool.
    pub async fn close(&self, asset_id: &MediaAssetId) {
        if let Some(taken) = self.take(asset_id).await {
            taken.source.abort();
        }
    }

    /// Insère un flux de test, sans base ni réseau.
    #[cfg(test)]
    pub(crate) async fn insert_for_test(
        &self,
        asset_id: MediaAssetId,
        guild_id: GuildId,
        source: Arc<dyn ProgressiveSource>,
        duration_cs: Option<i64>,
    ) {
        self.entries.write().await.insert(
            asset_id,
            Entry {
                guild_id,
                source,
                duration_cs,
                kind: MediaKind::Video,
            },
        );
    }
}
