//! Persistance et cycle de vie des `MediaAsset`.
//!
//! Le legacy suivait un cycle explicite : ligne `PROCESSING` créée avant le
//! téléchargement, puis `READY` avec les métadonnées du fichier normalisé, ou
//! `FAILED` avec `"[CODE] message"` (tronqué à 500 caractères) et une expiration
//! courte. Ces fonctions reproduisent ce cycle au-dessus des repositories de
//! [`lc_db`].
//!
//! Deux mises à jour n'existent pas dans l'API `lc-db` (mise à jour complète de
//! l'asset prêt, suppression après éviction) : elles passent par des requêtes
//! SQL directes sur le pool, avec les mêmes colonnes que le schéma `lc-db`
//! (`crates/lc-db/migrations/0001_init.sql`). C'est documenté dans
//! `docs/rust/server-ingest.md`.

use lc_db::Db;
use lc_domain::entities::{MediaAsset, VideoCrop};
use lc_domain::enums::{MediaKind, MediaStatus};
use lc_domain::ids::MediaAssetId;
use lc_domain::time::datetime_to_ms;
use lc_media::cache::CacheEntry;
use lc_media::config::MediaConfig;
use lc_media::error::MediaError;
use lc_media::ingest::IngestedMedia;
use lc_media::source::MediaSource;
use lc_media::transcode::NormalizedCover;
use time::{Duration as TimeDuration, UtcDateTime};

use crate::media::display_duration::card_seconds;
use crate::media::errors::{MediaServiceError, MediaServiceResult};

/// Durée pendant laquelle un asset `FAILED`/`PROCESSING` abandonné est conservé
/// (`2 h` côté legacy avant purge du worker).
pub const STALE_PROCESSING_TTL: TimeDuration = TimeDuration::hours(2);

/// Durée de conservation d'un asset `FAILED` : elle laisse le temps au code
/// d'erreur d'être consulté sans hacher immédiatement le cache.
pub const FAILED_TTL: TimeDuration = TimeDuration::hours(1);

/// Durée d'épinglage d'un élément du board média (100 ans, comme le legacy).
pub const PINNED_TTL_DAYS: i64 = 36_500;

/// Champ `error` maximal du legacy (`meda_assets.error`), tronqué proprement.
pub const MAX_ERROR_CHARS: usize = 500;

/// Données d'un média prêt à être persisté en `READY`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyAsset {
    /// Empreinte de la source résolue.
    pub source_hash: String,
    /// URL canonique de la source résolue.
    pub source_url: String,
    /// Titre réel de la source (vidéo, tweet, nom de fichier…), si connu.
    pub source_title: Option<String>,
    /// Type média normalisé.
    pub kind: MediaKind,
    /// Type MIME du fichier persisté.
    pub mime: String,
    /// Durée en secondes (médias temporels uniquement), `ceil(duration_cs / 100)`.
    pub duration_sec: Option<i64>,
    /// Durée exacte en centièmes de seconde, telle que normalisée (absente
    /// pour une image ou une durée inconnue).
    pub duration_cs: Option<i64>,
    /// Largeur en pixels.
    pub width: Option<i64>,
    /// Hauteur en pixels.
    pub height: Option<i64>,
    /// Orientation verticale (vidéo portrait).
    pub is_vertical: bool,
    /// Black borders the players hide, read on the stored file by the caller
    /// (`None`: the whole picture is shown, or it is not a video).
    pub crop: Option<VideoCrop>,
    /// Le fichier a un son à jouer (`media_assets.has_audio`) : la soundboard
    /// des membres ne propose que ces médias.
    pub has_audio: bool,
    /// Chemin absolu du fichier normalisé.
    pub storage_path: String,
    /// Taille du fichier en octets.
    pub size_bytes: i64,
}

impl ReadyAsset {
    /// Extrait les champs persistables du résultat du pipeline.
    pub fn from_ingested(ingested: &IngestedMedia) -> Self {
        let normalized = &ingested.normalized;
        // Une carte de tweet est une image : sa durée de lecture dépend du
        // texte réellement rendu (tweet cité compris), que le pipeline a
        // mesuré. Le titre, lui, est tronqué et ne porte que le tweet
        // principal. Seules les cartes image sont concernées : une carte vidéo
        // garde la durée de sa vidéo.
        let duration_sec = normalized.duration_sec.or_else(|| {
            if normalized.kind == MediaKind::Image
                && lc_media::source::is_twitter_url(&ingested.source.canonical_url)
            {
                ingested.download.text_chars.map(card_seconds)
            } else {
                None
            }
        });
        Self {
            source_hash: ingested.source.source_hash.clone(),
            source_url: ingested.source.canonical_url.clone(),
            source_title: lc_media::title::source_title(
                &ingested.source,
                ingested.resolved.as_ref(),
                ingested.download.title.as_deref(),
            ),
            kind: normalized.kind,
            mime: normalized.mime.clone(),
            duration_sec,
            duration_cs: normalized.duration_cs,
            width: normalized.width.map(i64::from),
            height: normalized.height.map(i64::from),
            is_vertical: normalized.is_vertical,
            crop: None,
            has_audio: normalized.has_audio,
            storage_path: normalized.storage_path.to_string_lossy().into_owned(),
            size_bytes: i64::try_from(normalized.size_bytes).unwrap_or(i64::MAX),
        }
    }

    /// Taille en octets non signée (pour les budgets de cache).
    pub fn size_bytes_u64(&self) -> u64 {
        u64::try_from(self.size_bytes).unwrap_or(0)
    }
}

/// Conversion d'une durée de configuration en durée `time`, saturante.
pub fn cache_ttl(config: &MediaConfig) -> TimeDuration {
    TimeDuration::seconds(i64::try_from(config.storage.cache_ttl.as_secs()).unwrap_or(i64::MAX))
}

/// Returns the cached `READY` asset for this source, without touching it.
///
/// The same conditions as the legacy cache hit: `READY`, not expired, and the
/// file is still on disk. Shared by the download cache hit and the read-only
/// lookup route so they can never disagree.
async fn ready_cached_asset(
    db: &Db,
    source_hash: &str,
    now: UtcDateTime,
) -> MediaServiceResult<Option<MediaAsset>> {
    let assets = db.media_assets();
    let Some(asset) = assets.get_by_source_hash(source_hash).await? else {
        return Ok(None);
    };

    if !asset.is_ready() || asset.is_expired_at(now) {
        return Ok(None);
    }

    if !tokio::fs::try_exists(&asset.storage_path)
        .await
        .unwrap_or(false)
    {
        return Ok(None);
    }

    Ok(Some(asset))
}

/// Cherche un asset réutilisable pour cette empreinte de source.
///
/// Conditions identiques au legacy : statut `READY`, non expiré et fichier
/// toujours présent sur disque. Un asset réutilisé voit son expiration repoussée
/// (`touchMediaAsset`).
///
/// A forced refresh starts from it too: the row it keeps playing is touched
/// like a cache hit, so it is the last media the cache would evict and it does
/// not expire while the new one is made.
pub async fn find_reusable(
    db: &Db,
    config: &MediaConfig,
    source_hash: &str,
    now: UtcDateTime,
) -> MediaServiceResult<Option<MediaAsset>> {
    let Some(asset) = ready_cached_asset(db, source_hash, now).await? else {
        return Ok(None);
    };

    // La nouvelle expiration ne raccourcit jamais celle déjà accordée.
    let next_expiry = (now + cache_ttl(config)).max(asset.expires_at);
    db.media_assets()
        .touch_last_accessed(asset.id, now, next_expiry)
        .await?;

    Ok(db.media_assets().get(asset.id).await?)
}

/// `true` when a reusable copy of this source is in the cache.
///
/// This is the read-only probe behind `POST /overlay/media-board/cache`: it
/// checks exactly what a non-forced ingestion would reuse, but never extends
/// the cache lifetime (a lookup must not keep a media alive).
pub async fn is_cached(db: &Db, source_hash: &str, now: UtcDateTime) -> MediaServiceResult<bool> {
    Ok(ready_cached_asset(db, source_hash, now).await?.is_some())
}

/// Crée (ou réarme) la ligne `PROCESSING` d'une ingestion.
///
/// L'identifiant est conservé si une ligne existe déjà pour la même empreinte de
/// source ; la ligne est remise en `PROCESSING`. L'échéance n'est jamais
/// raccourcie : une ré-ingestion concurrente ne doit pas retirer l'épinglage
/// d'un média présent au board.
pub async fn begin_processing(
    db: &Db,
    source: &MediaSource,
    now: UtcDateTime,
    ttl: TimeDuration,
) -> MediaServiceResult<MediaAsset> {
    let assets = db.media_assets();
    let expires_at = now + ttl;

    if let Some(existing) = assets.get_by_source_hash(&source.source_hash).await? {
        sqlx::query(
            "UPDATE media_assets \
                SET source_url = ?, status = 'PROCESSING', error = NULL, \
                    last_accessed_at = ?, expires_at = MAX(expires_at, ?) \
              WHERE id = ?",
        )
        .bind(source.canonical_url.as_str())
        .bind(datetime_to_ms(now))
        .bind(datetime_to_ms(expires_at))
        .bind(existing.id.to_canonical())
        .execute(db.pool())
        .await
        .map_err(lc_db::DbError::from)?;

        return Ok(assets.get(existing.id).await?.unwrap_or(existing));
    }

    let asset = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: source.source_hash.clone(),
        source_url: source.canonical_url.clone(),
        // Le titre source n'est connu qu'une fois le pipeline terminé : il est
        // écrit par `mark_ready`.
        source_title: None,
        // Le legacy créait la ligne provisoire en `VIDEO` /
        // `application/octet-stream` avant correction par le pipeline.
        kind: MediaKind::Video,
        mime: "application/octet-stream".to_owned(),
        duration_sec: None,
        duration_cs: None,
        width: None,
        height: None,
        is_vertical: false,
        crop: None,
        storage_path: String::new(),
        size_bytes: 0,
        status: MediaStatus::Processing,
        error: None,
        last_accessed_at: now,
        expires_at,
        created_at: now,
    };

    match assets.insert(&asset).await {
        Ok(()) => Ok(asset),
        // Course entre deux ingestions concurrentes de la même source : la
        // ligne gagnante est réutilisée.
        Err(error) if error.is_unique_violation() => {
            if let Some(existing) = assets.get_by_source_hash(&source.source_hash).await? {
                return Ok(existing);
            }
            Err(MediaServiceError::Database(error))
        }
        Err(error) => Err(MediaServiceError::Database(error)),
    }
}

/// Changes the key of a row; returns `false` when another row has it, or when
/// the row is gone.
///
/// A row that holds the key without any use left (failed, or expired before
/// the purge) gives it up for a key of its own: otherwise the same content
/// would be converted a second time.
pub async fn rekey(
    db: &Db,
    asset_id: MediaAssetId,
    source_hash: &str,
    now: UtcDateTime,
) -> MediaServiceResult<bool> {
    sqlx::query(
        "UPDATE media_assets SET source_hash = 'stale:' || id \
          WHERE source_hash = ? AND id <> ? \
            AND (status = 'FAILED' OR (status = 'READY' AND expires_at <= ?))",
    )
    .bind(source_hash)
    .bind(asset_id.to_canonical())
    .bind(datetime_to_ms(now))
    .execute(db.pool())
    .await
    .map_err(lc_db::DbError::from)?;
    let updated = sqlx::query("UPDATE OR IGNORE media_assets SET source_hash = ? WHERE id = ?")
        .bind(source_hash)
        .bind(asset_id.to_canonical())
        .execute(db.pool())
        .await
        .map_err(lc_db::DbError::from)?;
    Ok(updated.rows_affected() > 0)
}

/// Passe un asset en `READY` avec les métadonnées du fichier normalisé.
///
/// L'identité de la ligne (`source_hash`) reste celle fixée par
/// [`begin_processing`] : elle n'est jamais réécrite. Le pipeline résout parfois
/// la source en une autre URL que celle écrite par l'appelant (lien court
/// TikTok `vm.tiktok.com` → `/@…/video/<id>`) ; recopier l'empreinte résolue
/// heurtait la contrainte `UNIQUE` dès que le même média existait déjà sous sa
/// forme canonique, et `/ingest` répondait 500. Seule `source_url` suit l'URL
/// canonique résolue.
///
/// L'échéance ne remplace que si elle est plus lointaine (`MAX`) : le `now`
/// d'une ingestion qui a démarré avant l'épinglage du board ne doit pas écraser
/// l'échéance à 100 ans posée entre-temps.
pub async fn mark_ready(
    db: &Db,
    asset_id: MediaAssetId,
    ready: &ReadyAsset,
    now: UtcDateTime,
    ttl: TimeDuration,
) -> MediaServiceResult<MediaAsset> {
    let [crop_top, crop_right, crop_bottom, crop_left] = lc_db::crop_columns(ready.crop);
    sqlx::query(
        "UPDATE media_assets \
            SET source_url = ?, source_title = COALESCE(?, source_title), kind = ?, mime = ?, \
                duration_sec = ?, duration_cs = ?, width = ?, height = ?, is_vertical = ?, \
                crop_top = ?, crop_right = ?, crop_bottom = ?, crop_left = ?, \
                has_audio = ?, storage_path = ?, \
                size_bytes = ?, status = 'READY', error = NULL, last_accessed_at = ?, \
                expires_at = MAX(expires_at, ?) \
          WHERE id = ?",
    )
    .bind(ready.source_url.as_str())
    .bind(ready.source_title.as_deref())
    .bind(ready.kind.as_db_str())
    .bind(ready.mime.as_str())
    .bind(ready.duration_sec)
    .bind(ready.duration_cs)
    .bind(ready.width)
    .bind(ready.height)
    .bind(i64::from(ready.is_vertical))
    .bind(crop_top)
    .bind(crop_right)
    .bind(crop_bottom)
    .bind(crop_left)
    .bind(i64::from(ready.has_audio))
    .bind(ready.storage_path.as_str())
    .bind(ready.size_bytes)
    .bind(datetime_to_ms(now))
    .bind(datetime_to_ms(now + ttl))
    .bind(asset_id.to_canonical())
    .execute(db.pool())
    .await
    .map_err(lc_db::DbError::from)?;

    let assets = db.media_assets();
    assets.get(asset_id).await?.ok_or_else(|| {
        MediaServiceError::Database(lc_db::DbError::Domain(lc_domain::DomainError::not_found(
            "media_assets",
            asset_id.to_string(),
        )))
    })
}

/// What a probe of a running live tells about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveDetails {
    /// Canonical link of the live.
    pub source_url: String,
    /// Title of the live, if any.
    pub title: Option<String>,
    /// Picture size of the relayed stream, if known.
    pub width: Option<i64>,
    /// Picture height of the relayed stream, if known.
    pub height: Option<i64>,
}

/// Turns an asset into a running live, `READY`: kind `LIVE`, no file, no
/// length, status `ONLINE` checked at `now`.
///
/// Like [`mark_ready`], the identity (`source_hash`) is kept and the expiry
/// is only ever pushed back.
pub async fn mark_live(
    db: &Db,
    asset_id: MediaAssetId,
    live: &LiveDetails,
    now: UtcDateTime,
    ttl: TimeDuration,
) -> MediaServiceResult<MediaAsset> {
    let is_vertical =
        matches!((live.width, live.height), (Some(width), Some(height)) if height > width);
    sqlx::query(
        "UPDATE media_assets \
            SET source_url = ?, source_title = ?, kind = 'LIVE', mime = 'video/mp4', \
                duration_sec = NULL, duration_cs = NULL, width = ?, height = ?, is_vertical = ?, \
                storage_path = '', size_bytes = 0, status = 'READY', error = NULL, \
                live_status = 'ONLINE', live_checked_at = ?, last_accessed_at = ?, \
                expires_at = MAX(expires_at, ?) \
          WHERE id = ?",
    )
    .bind(live.source_url.as_str())
    .bind(live.title.as_deref())
    .bind(live.width)
    .bind(live.height)
    .bind(i64::from(is_vertical))
    .bind(datetime_to_ms(now))
    .bind(datetime_to_ms(now))
    .bind(datetime_to_ms(now + ttl))
    .bind(asset_id.to_canonical())
    .execute(db.pool())
    .await
    .map_err(lc_db::DbError::from)?;

    db.media_assets().get(asset_id).await?.ok_or_else(|| {
        MediaServiceError::Database(lc_db::DbError::Domain(lc_domain::DomainError::not_found(
            "media_assets",
            asset_id.to_string(),
        )))
    })
}

/// Reporte sur la ligne `PROCESSING` les métadonnées de l'en-tête d'un flux
/// progressif ([`lc_media::progressive_head::ProgressiveHead`]).
///
/// La durée vient de `mvhd` : sans elle le job de lecture prendrait la durée
/// par défaut de la guilde, et l'overlay afficherait une barre fausse pendant
/// toute la lecture. La colonne `duration_cs` n'accepte que `NULL` ou `> 0`
/// (migration 0027), d'où le filtre. Les dimensions ne sont écrites que
/// lorsqu'elles sont connues ; `is_vertical` en découle.
pub async fn update_progressive_metadata(
    db: &Db,
    asset_id: MediaAssetId,
    head: &lc_media::progressive_head::ProgressiveHead,
    now: UtcDateTime,
) -> MediaServiceResult<()> {
    let duration_cs = head.duration_cs.filter(|value| *value > 0);
    let duration_sec = duration_cs.map(|centiseconds| (centiseconds + 99) / 100);
    let is_vertical = match (head.width, head.height) {
        (Some(width), Some(height)) => i64::from(width > 0 && height > 0 && width < height),
        _ => 0,
    };
    let size_bytes = head
        .total_bytes
        .and_then(|bytes| i64::try_from(bytes).ok())
        .unwrap_or(0);

    let kind = if head.content_type.starts_with("audio/") {
        MediaKind::Audio
    } else {
        MediaKind::Video
    };
    // A sound has no picture to crop.
    let crop = head.crop.filter(|_| kind == MediaKind::Video);
    let [crop_top, crop_right, crop_bottom, crop_left] = lc_db::crop_columns(crop);

    sqlx::query(
        "UPDATE media_assets \
            SET kind = ?, mime = ?, duration_cs = ?, duration_sec = ?, width = ?, height = ?, \
                is_vertical = ?, crop_top = ?, crop_right = ?, crop_bottom = ?, crop_left = ?, \
                size_bytes = ?, last_accessed_at = ? \
          WHERE id = ?",
    )
    .bind(kind.as_db_str())
    .bind(head.content_type.as_str())
    .bind(duration_cs)
    .bind(duration_sec)
    .bind(head.width)
    .bind(head.height)
    .bind(is_vertical)
    .bind(crop_top)
    .bind(crop_right)
    .bind(crop_bottom)
    .bind(crop_left)
    .bind(size_bytes)
    .bind(datetime_to_ms(now))
    .bind(asset_id.to_canonical())
    .execute(db.pool())
    .await
    .map_err(lc_db::DbError::from)?;

    Ok(())
}

/// Records the title of a streamed link, found while it plays.
pub async fn set_source_title(
    db: &Db,
    asset_id: MediaAssetId,
    title: &str,
) -> MediaServiceResult<()> {
    sqlx::query("UPDATE media_assets SET source_title = ? WHERE id = ?")
        .bind(title)
        .bind(asset_id.to_canonical())
        .execute(db.pool())
        .await
        .map_err(lc_db::DbError::from)?;
    Ok(())
}

/// Gives an untitled board item the title of the link it shows; a typed title
/// stays.
///
/// Returns whether the item changed.
pub async fn title_untitled_item(
    db: &Db,
    item_id: lc_domain::MediaBoardItemId,
    asset_id: MediaAssetId,
    title: &str,
) -> MediaServiceResult<bool> {
    let updated = sqlx::query(
        "UPDATE media_board_items SET title = ? \
          WHERE id = ? AND media_asset_id = ? AND title IS NULL",
    )
    .bind(title)
    .bind(item_id.to_canonical())
    .bind(asset_id.to_canonical())
    .execute(db.pool())
    .await
    .map_err(lc_db::DbError::from)?;
    Ok(updated.rows_affected() > 0)
}

/// Épingle un asset `READY` (expiration à 100 ans) pour sa présence au board.
///
/// Parité legacy `ensurePinnedExpiry` : seules les échéances plus courtes sont
/// repoussées, un asset déjà épinglé n'est pas réécrit inutilement. La mise à
/// jour est conditionnée à `READY` pour ne jamais épingler un asset en échec.
pub async fn pin(
    db: &Db,
    asset_id: MediaAssetId,
    now: UtcDateTime,
) -> MediaServiceResult<MediaAsset> {
    let mut connection = db.pool().acquire().await.map_err(lc_db::DbError::from)?;
    pin_on(&mut connection, asset_id, now).await?;
    // Release the connection before reading through the pool: a test pool has
    // one connection, and `get` would otherwise wait for it forever.
    drop(connection);

    let assets = db.media_assets();
    assets.get(asset_id).await?.ok_or_else(|| {
        MediaServiceError::Database(lc_db::DbError::Domain(lc_domain::DomainError::not_found(
            "media_assets",
            asset_id.to_string(),
        )))
    })
}

/// Same pin, when a card shows the media.
///
/// Both at once: the media of a card deleted meanwhile is not kept.
pub async fn pin_if_on_board(
    db: &Db,
    asset_id: MediaAssetId,
    now: UtcDateTime,
) -> MediaServiceResult<()> {
    let expiry = pinned_expiry(now);
    sqlx::query(
        "UPDATE media_assets \
            SET last_accessed_at = ?, expires_at = ? \
          WHERE (id = ? OR id = (SELECT cover_asset_id FROM media_assets WHERE id = ?)) \
            AND status = 'READY' AND expires_at < ? \
            AND EXISTS (SELECT 1 FROM media_board_items WHERE media_asset_id = ?)",
    )
    .bind(datetime_to_ms(now))
    .bind(datetime_to_ms(expiry))
    .bind(asset_id.to_canonical())
    .bind(asset_id.to_canonical())
    .bind(datetime_to_ms(expiry))
    .bind(asset_id.to_canonical())
    .execute(db.pool())
    .await
    .map_err(lc_db::DbError::from)?;
    Ok(())
}

/// Rewrites the display source of an asset without touching its identity.
///
/// An edited media is keyed by the hash of its rendered bytes, but it still
/// comes from the URL the user imported: the board keeps that URL so the card
/// can be found again from its source. The caller owns the transaction, like
/// [`pin_on`].
pub(crate) async fn set_source_url_on(
    connection: &mut sqlx::SqliteConnection,
    asset_id: MediaAssetId,
    source_url: &str,
) -> lc_db::DbResult<()> {
    sqlx::query("UPDATE media_assets SET source_url = ? WHERE id = ?")
        .bind(source_url)
        .bind(asset_id.to_canonical())
        .execute(&mut *connection)
        .await
        .map_err(lc_db::DbError::from)?;
    Ok(())
}

/// Same pin on the connection of an already open transaction.
///
/// The caller owns that transaction: pinning on the same connection as the
/// board write keeps a refused ingestion from pinning its asset, and a pin
/// failure rolls the write back.
pub(crate) async fn pin_on(
    connection: &mut sqlx::SqliteConnection,
    asset_id: MediaAssetId,
    now: UtcDateTime,
) -> lc_db::DbResult<()> {
    let expiry = pinned_expiry(now);
    // The embedded cover (album art) is shown with the audio: pinned with it.
    sqlx::query(
        "UPDATE media_assets \
            SET last_accessed_at = ?, expires_at = ? \
          WHERE (id = ? OR id = (SELECT cover_asset_id FROM media_assets WHERE id = ?)) \
            AND status = 'READY' AND expires_at < ?",
    )
    .bind(datetime_to_ms(now))
    .bind(datetime_to_ms(expiry))
    .bind(asset_id.to_canonical())
    .bind(asset_id.to_canonical())
    .bind(datetime_to_ms(expiry))
    .execute(&mut *connection)
    .await
    .map_err(lc_db::DbError::from)?;
    Ok(())
}

/// Repins everything a board shows: its media, their embedded covers and the
/// artworks set on their cards.
///
/// A board pin is a 100-year expiry. Before [`mark_ready`] kept the later
/// deadline, an ingestion that started before the pin could overwrite it with
/// the cache TTL: the media stayed on the board but became unreadable once the
/// TTL elapsed. This start-up pass repairs those rows.
pub async fn repin_board_assets(db: &Db, now: UtcDateTime) -> MediaServiceResult<usize> {
    let expiry = pinned_expiry(now);
    // The covers are pinned through the (media or artwork) asset they belong to,
    // exactly like [`pin`] does for one asset.
    let result = sqlx::query(
        "UPDATE media_assets \
            SET last_accessed_at = ?, expires_at = ? \
          WHERE status = 'READY' AND expires_at < ? \
            AND (id IN (SELECT media_asset_id FROM media_board_items) \
              OR id IN (SELECT artwork_asset_id FROM media_board_items \
                         WHERE artwork_asset_id IS NOT NULL) \
              OR id IN (SELECT cover_asset_id FROM media_assets \
                         WHERE id IN (SELECT media_asset_id FROM media_board_items \
                                       UNION \
                                      SELECT artwork_asset_id FROM media_board_items \
                                       WHERE artwork_asset_id IS NOT NULL)))",
    )
    .bind(datetime_to_ms(now))
    .bind(datetime_to_ms(expiry))
    .bind(datetime_to_ms(expiry))
    .execute(db.pool())
    .await
    .map_err(lc_db::DbError::from)?;

    Ok(usize::try_from(result.rows_affected()).unwrap_or(usize::MAX))
}

/// Stores the embedded cover of an audio file as its own `READY` image asset
/// and records it on the audio asset (`media_assets.cover_asset_id`).
///
/// The cover asset's key is the audio's source hash plus `#cover`, so a new
/// ingestion of the same source updates it in place. It expires with the
/// audio asset ([`pin`] pins both).
pub async fn attach_cover(
    db: &Db,
    audio: &MediaAsset,
    cover: &NormalizedCover,
    now: UtcDateTime,
) -> MediaServiceResult<MediaAssetId> {
    let assets = db.media_assets();
    let source_hash = format!("{}#cover", audio.source_hash);
    let source_url = format!("{}#cover", audio.source_url);
    let width = cover.width.map(i64::from);
    let height = cover.height.map(i64::from);
    let is_vertical = matches!((width, height), (Some(width), Some(height)) if height > width);
    let storage_path = cover.storage_path.to_string_lossy().into_owned();
    let size_bytes = i64::try_from(cover.size_bytes).unwrap_or(i64::MAX);
    let cover_id = if let Some(existing) = assets.get_by_source_hash(&source_hash).await? {
        sqlx::query(
            "UPDATE media_assets \
                SET source_url = ?, kind = 'IMAGE', mime = ?, duration_sec = NULL, \
                    duration_cs = NULL, width = ?, height = ?, is_vertical = ?, \
                    storage_path = ?, size_bytes = ?, \
                    status = 'READY', error = NULL, last_accessed_at = ?, expires_at = ? \
              WHERE id = ?",
        )
        .bind(source_url.as_str())
        .bind(cover.mime.as_str())
        .bind(width)
        .bind(height)
        .bind(i64::from(is_vertical))
        .bind(storage_path.as_str())
        .bind(size_bytes)
        .bind(datetime_to_ms(now))
        .bind(datetime_to_ms(audio.expires_at))
        .bind(existing.id.to_canonical())
        .execute(db.pool())
        .await
        .map_err(lc_db::DbError::from)?;
        existing.id
    } else {
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash,
            source_url,
            source_title: None,
            kind: MediaKind::Image,
            mime: cover.mime.clone(),
            duration_sec: None,
            duration_cs: None,
            width,
            height,
            is_vertical,
            crop: None,
            storage_path,
            size_bytes,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: now,
            expires_at: audio.expires_at,
            created_at: now,
        };
        assets.insert(&asset).await?;
        asset.id
    };
    assets.set_cover(audio.id, Some(cover_id)).await?;
    Ok(cover_id)
}

/// Passe un asset `PROCESSING` en `FAILED` avec `"[CODE] message"` et une
/// expiration courte ; rend `true` s'il l'a fait.
///
/// A row that is not `PROCESSING` any more is left as it is: another
/// ingestion of the same media may have made it playable meanwhile, and a late
/// failure must not break the cards that show it.
pub async fn mark_failed(
    db: &Db,
    asset_id: MediaAssetId,
    error: &MediaError,
    now: UtcDateTime,
) -> MediaServiceResult<bool> {
    let detail = failure_detail(error);

    let updated = sqlx::query(
        "UPDATE media_assets \
            SET status = 'FAILED', error = ?, last_accessed_at = ?, expires_at = ? \
          WHERE id = ? AND status = 'PROCESSING'",
    )
    .bind(detail)
    .bind(datetime_to_ms(now))
    .bind(datetime_to_ms(now + FAILED_TTL))
    .bind(asset_id.to_canonical())
    .execute(db.pool())
    .await
    .map_err(lc_db::DbError::from)?;

    Ok(updated.rows_affected() > 0)
}

/// Texte persisté dans `media_assets.error` : `"[CODE] message"` tronqué à 500
/// caractères (comme le legacy).
pub fn failure_detail(error: &MediaError) -> String {
    let raw = format!("[{}] {}", error.code().as_str(), error.message());
    if raw.chars().count() <= MAX_ERROR_CHARS {
        return raw;
    }

    raw.chars().take(MAX_ERROR_CHARS).collect()
}

/// Construit l'entrée de cache correspondant à un asset.
pub fn cache_entry(asset: &MediaAsset, pinned: bool, active: bool) -> CacheEntry {
    CacheEntry {
        key: asset.source_hash.clone(),
        size_bytes: u64::try_from(asset.size_bytes).unwrap_or(0),
        last_accessed_ms: datetime_to_ms(asset.last_accessed_at),
        created_at_ms: datetime_to_ms(asset.created_at),
        pinned,
        active,
        stale: false,
    }
}

/// Échéance d'épinglage d'un élément du board média (100 ans).
pub fn pinned_expiry(now: UtcDateTime) -> UtcDateTime {
    now + TimeDuration::days(PINNED_TTL_DAYS)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::path::PathBuf;

    use lc_db::DbConfig;
    use lc_domain::entities::MediaBoardItem;
    use lc_domain::ids::{GuildId, MediaAssetId, MediaBoardItemId};
    use lc_media::download::DownloadResult;
    use lc_media::error::MediaErrorCode;
    use lc_media::resolve::ResolvedMedia;
    use lc_media::source::SourceKind;
    use lc_media::transcode::NormalizedMedia;
    use time::Duration;

    use super::*;

    async fn database() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().expect("dossier temporaire");
        let db = Db::open(dir.path().join("test.db"), &DbConfig::default())
            .await
            .expect("base de test");
        (dir, db)
    }

    fn config() -> MediaConfig {
        MediaConfig::default()
    }

    /// Horodatage de test aligné sur la précision du schéma (millisecondes) :
    /// SQLite stocke les dates en millisecondes, comparer avec des nanosecondes
    /// fait échouer les assertions d'aller-retour.
    fn test_now() -> UtcDateTime {
        lc_domain::ms_to_datetime(lc_domain::now_ms()).expect("date courante valide")
    }

    fn source(url: &str) -> MediaSource {
        MediaSource::from_raw(url).expect("source valide")
    }

    fn ingested(url: &str, file: PathBuf) -> IngestedMedia {
        let source = source(url);
        IngestedMedia {
            source: source.clone(),
            resolved: Some(ResolvedMedia {
                source_kind: SourceKind::DirectMedia,
                canonical_url: source.canonical_url.clone(),
                source_hash: source.source_hash,
                title: Some("titre".into()),
                author: None,
                duration_sec: Some(42.0),
                width: Some(1280),
                height: Some(720),
                is_vertical: false,
                kind: Some(MediaKind::Video),
                tweet_card: None,
                syndication: None,
                media_url: None,
                mime: Some("video/mp4".into()),
                thumbnail_url: None,
            }),
            download: DownloadResult {
                path: file.clone(),
                kind: Some(MediaKind::Video),
                mime: Some("video/mp4".into()),
                size_bytes: 1_234,
                source_url: url.to_owned(),
                title: None,
                text_chars: None,
            },
            normalized: NormalizedMedia {
                kind: MediaKind::Video,
                mime: "video/mp4".into(),
                duration_sec: Some(42),
                duration_cs: Some(4200),
                width: Some(1280),
                height: Some(720),
                is_vertical: false,
                storage_path: file,
                size_bytes: 1_234,
                has_audio: true,
                cover: None,
            },
        }
    }

    #[test]
    fn tweet_card_reading_duration_uses_the_rendered_text_length() {
        let mut input = ingested(
            "https://twitter.com/jack/status/20",
            PathBuf::from("/tmp/tweet-card.png"),
        );
        input.normalized.kind = MediaKind::Image;
        input.normalized.mime = "image/png".into();
        input.normalized.duration_sec = None;
        input.normalized.duration_cs = None;
        input.download.kind = Some(MediaKind::Image);
        input.download.text_chars = Some(240);

        let ready = ReadyAsset::from_ingested(&input);
        assert_eq!(ready.kind, MediaKind::Image);
        assert_eq!(ready.duration_sec, Some(30));
        assert_eq!(ready.duration_cs, None);
    }

    #[test]
    fn non_card_ingests_keep_their_media_duration() {
        let mut input = ingested(
            "https://twitter.com/jack/status/20",
            PathBuf::from("/tmp/tweet-card.mp4"),
        );
        input.download.text_chars = Some(240);

        let ready = ReadyAsset::from_ingested(&input);
        assert_eq!(ready.kind, MediaKind::Video);
        assert_eq!(ready.duration_sec, Some(42));
        assert_eq!(ready.duration_cs, Some(4200));

        // Une image hors Twitter ne devient pas une carte texte.
        let mut image = ingested(
            "https://example.com/photo.png",
            PathBuf::from("/tmp/photo.png"),
        );
        image.normalized.kind = MediaKind::Image;
        image.normalized.duration_sec = None;
        image.normalized.duration_cs = None;
        image.download.text_chars = Some(240);
        let ready = ReadyAsset::from_ingested(&image);
        assert_eq!(ready.duration_sec, None);
        assert_eq!(ready.duration_cs, None);
    }

    // Ce que protège ce test : la durée exacte normalisée arrive en base par
    // `mark_ready` (les deux colonnes cohérentes), et se relit telle quelle.
    /// A key belongs to one row: the second one keeps its own.
    #[tokio::test]
    async fn a_row_takes_a_free_key_only() {
        let (_dir, db) = database().await;
        let now = test_now();
        let ttl = Duration::hours(1);
        let first = begin_processing(&db, &source("https://example.test/a.mp4"), now, ttl)
            .await
            .expect("first row");
        let second = begin_processing(&db, &source("https://example.test/b.mp4"), now, ttl)
            .await
            .expect("second row");

        assert!(rekey(&db, first.id, "free", now).await.expect("free key"));
        assert!(!rekey(&db, second.id, "free", now).await.expect("taken key"));
        assert!(!rekey(&db, MediaAssetId::new_v4(), "other", now)
            .await
            .expect("no row"));

        let rows = db.media_assets();
        assert_eq!(
            rows.get(first.id).await.unwrap().unwrap().source_hash,
            "free"
        );
        assert_eq!(
            rows.get(second.id).await.unwrap().unwrap().source_hash,
            second.source_hash
        );
    }

    #[tokio::test]
    async fn mark_ready_stores_the_exact_duration_in_centiseconds() {
        let (_dir, db) = database().await;
        let source = source("https://example.com/video.mp4");
        let now = test_now();
        let processing = begin_processing(&db, &source, now, cache_ttl(&config()))
            .await
            .expect("ligne PROCESSING");

        let mut input = ingested("https://example.com/video.mp4", PathBuf::from("/tmp/v.mp4"));
        input.normalized.duration_sec = Some(7);
        input.normalized.duration_cs = Some(601);
        let ready = ReadyAsset::from_ingested(&input);
        let asset = mark_ready(&db, processing.id, &ready, now, cache_ttl(&config()))
            .await
            .expect("ligne READY");

        assert_eq!(asset.duration_cs, Some(601));
        assert_eq!(asset.duration_sec, Some(7));
    }

    /// A media is born with its sound unknown and becomes `READY` with the
    /// pipeline's verdict, silent or not: the soundboard offers only the media
    /// that have a sound.
    #[tokio::test]
    async fn a_ready_media_records_whether_it_has_a_sound() {
        let (_dir, db) = database().await;
        let source = source("https://example.com/clip.mp4");
        let now = test_now();
        let processing = begin_processing(&db, &source, now, cache_ttl(&config()))
            .await
            .expect("ligne PROCESSING");
        assert_eq!(
            db.media_assets().has_audio(processing.id).await.unwrap(),
            None
        );

        let mut input = ingested("https://example.com/clip.mp4", PathBuf::from("/tmp/v.mp4"));
        input.normalized.has_audio = false;
        assert!(!ReadyAsset::from_ingested(&input).has_audio);
        input.normalized.has_audio = true;
        let mut ready = ReadyAsset::from_ingested(&input);
        assert!(
            ready.has_audio,
            "the verdict of the pipeline is carried over"
        );
        for has_audio in [false, true, false] {
            ready.has_audio = has_audio;
            mark_ready(&db, processing.id, &ready, now, cache_ttl(&config()))
                .await
                .expect("ligne READY");
            assert_eq!(
                db.media_assets().has_audio(processing.id).await.unwrap(),
                Some(has_audio)
            );
        }
    }

    /// The crop read on the stored file replaces the one read on the first
    /// seconds of the stream, a whole picture included.
    #[tokio::test]
    async fn the_stream_crop_then_the_stored_file_crop_are_written() {
        let (_dir, db) = database().await;
        let source = source("https://example.com/video.mp4");
        let now = test_now();
        let processing = begin_processing(&db, &source, now, cache_ttl(&config()))
            .await
            .expect("ligne PROCESSING");
        let letterbox = VideoCrop::new(3_406, 0, 3_406, 0);
        let head = lc_media::progressive_head::ProgressiveHead {
            content_type: "video/mp4".to_owned(),
            duration_cs: Some(601),
            width: Some(720),
            height: Some(1280),
            crop: letterbox,
            ..Default::default()
        };
        update_progressive_metadata(&db, processing.id, &head, now)
            .await
            .expect("en-tête");
        let streamed = db.media_assets().get(processing.id).await.unwrap().unwrap();
        assert_eq!(streamed.crop, letterbox);

        let input = ingested("https://example.com/video.mp4", PathBuf::from("/tmp/v.mp4"));
        let mut ready = ReadyAsset::from_ingested(&input);
        ready.crop = VideoCrop::new(3_398, 0, 3_398, 0);
        let asset = mark_ready(&db, processing.id, &ready, now, cache_ttl(&config()))
            .await
            .expect("ligne READY");
        assert_eq!(asset.crop, ready.crop);

        ready.crop = None;
        let asset = mark_ready(&db, processing.id, &ready, now, cache_ttl(&config()))
            .await
            .expect("ligne READY");
        assert_eq!(asset.crop, None);
    }

    /// A sound never takes a crop, even if its header carried one.
    #[tokio::test]
    async fn a_sound_stream_writes_no_crop() {
        let (_dir, db) = database().await;
        let source = source("https://example.com/song.mp3");
        let now = test_now();
        let processing = begin_processing(&db, &source, now, cache_ttl(&config()))
            .await
            .expect("ligne PROCESSING");
        let head = lc_media::progressive_head::ProgressiveHead {
            content_type: "audio/mpeg".to_owned(),
            duration_cs: Some(601),
            crop: VideoCrop::new(3_406, 0, 3_406, 0),
            ..Default::default()
        };
        update_progressive_metadata(&db, processing.id, &head, now)
            .await
            .expect("en-tête");
        let streamed = db.media_assets().get(processing.id).await.unwrap().unwrap();
        assert_eq!(streamed.kind, MediaKind::Audio);
        assert_eq!(streamed.crop, None);
    }

    #[tokio::test]
    async fn processing_then_ready_roundtrip() {
        let (_dir, db) = database().await;
        let source = source("https://example.com/video.mp4");
        let now = test_now();

        let processing = begin_processing(&db, &source, now, cache_ttl(&config()))
            .await
            .expect("ligne PROCESSING");
        assert_eq!(processing.status, MediaStatus::Processing);
        assert_eq!(processing.source_hash, source.source_hash);
        assert_eq!(processing.kind, MediaKind::Video);

        let file = PathBuf::from("/tmp/video.mp4");
        let ready = ReadyAsset::from_ingested(&ingested("https://example.com/video.mp4", file));
        let asset = mark_ready(&db, processing.id, &ready, now, cache_ttl(&config()))
            .await
            .expect("ligne READY");

        assert_eq!(asset.status, MediaStatus::Ready);
        assert_eq!(asset.kind, MediaKind::Video);
        assert_eq!(asset.mime, "video/mp4");
        assert_eq!(asset.duration_sec, Some(42));
        assert_eq!(asset.duration_cs, Some(4200));
        assert_eq!(asset.width, Some(1280));
        assert_eq!(asset.height, Some(720));
        assert_eq!(asset.size_bytes, 1_234);
        assert_eq!(asset.storage_path, "/tmp/video.mp4");
        // Source directe : le titre est le nom de fichier de l'URL.
        assert_eq!(asset.source_title.as_deref(), Some("video"));
        assert!(asset.error.is_none());
        assert!(asset.is_ready());
    }

    /// Le pipeline résout un lien court en son URL canonique : l'empreinte
    /// résolue ne doit jamais être recopiée sur la ligne créée pour le lien
    /// court, sinon la même vidéo déjà ingérée sous sa forme canonique fait
    /// échouer l'ingestion (violation `UNIQUE`, 500 sur `/ingest` pour un
    /// partage `vm.tiktok.com`).
    #[tokio::test]
    async fn mark_ready_keeps_the_identity_of_the_processing_row() {
        let (_dir, db) = database().await;
        let now = test_now();
        let canonical = source("https://www.tiktok.com/@alexandro.dance/video/7706300590749535495");
        let short = source("https://vm.tiktok.com/ZGdXTEuAQ/");
        assert_ne!(
            short.source_hash, canonical.source_hash,
            "le lien court garde sa propre identité tant qu'il n'est pas suivi"
        );

        // La même vidéo est déjà en cache sous son URL canonique.
        let existing = begin_processing(&db, &canonical, now, cache_ttl(&config()))
            .await
            .expect("ligne canonique");
        let processing = begin_processing(&db, &short, now, cache_ttl(&config()))
            .await
            .expect("ligne du lien court");

        // Le pipeline a suivi le lien court : l'asset prêt porte l'empreinte
        // canonique, celle de la ligne déjà présente.
        let ready = ReadyAsset::from_ingested(&ingested(
            "https://www.tiktok.com/@alexandro.dance/video/7706300590749535495",
            PathBuf::from("/tmp/video.mp4"),
        ));
        assert_eq!(ready.source_hash, existing.source_hash);

        let asset = mark_ready(&db, processing.id, &ready, now, cache_ttl(&config()))
            .await
            .expect(
                "la ligne du lien court est mise à jour sans revendiquer l'empreinte canonique",
            );

        assert_eq!(asset.id, processing.id);
        assert_eq!(asset.source_hash, short.source_hash);
        assert_eq!(asset.source_url, canonical.canonical_url);
        assert!(asset.is_ready());
        // La ligne canonique n'a pas bougé.
        let untouched = db
            .media_assets()
            .get(existing.id)
            .await
            .expect("lecture")
            .expect("ligne canonique");
        assert_eq!(untouched.source_hash, ready.source_hash);
    }

    #[tokio::test]
    async fn begin_processing_reuses_existing_row() {
        let (_dir, db) = database().await;
        let source = source("https://example.com/reuse.mp4");
        let now = test_now();

        let first = begin_processing(&db, &source, now, TimeDuration::hours(1))
            .await
            .expect("première ligne");
        let second = begin_processing(&db, &source, now, TimeDuration::hours(2))
            .await
            .expect("seconde ligne");

        assert_eq!(first.id, second.id);
        assert_eq!(second.status, MediaStatus::Processing);
        assert_eq!(second.expires_at, now + TimeDuration::hours(2));
    }

    /// The cache TTL of a re-ingestion must never shorten a board pin: the card
    /// would stay listed but the media would answer 404 once the TTL elapsed.
    #[tokio::test]
    async fn mark_ready_never_shortens_a_pinned_expiry() {
        let (_dir, db) = database().await;
        let now = test_now();
        let source = source("https://example.com/pinned.mp4");
        let ready = ReadyAsset::from_ingested(&ingested(
            "https://example.com/pinned.mp4",
            PathBuf::from("/tmp/pinned.mp4"),
        ));
        let processing = begin_processing(&db, &source, now, cache_ttl(&config()))
            .await
            .expect("ligne");
        mark_ready(&db, processing.id, &ready, now, cache_ttl(&config()))
            .await
            .expect("READY");
        let pinned = pin(&db, processing.id, now).await.expect("épinglage");
        assert_eq!(pinned.expires_at, pinned_expiry(now));

        // Une ré-ingestion qui a démarré avant l'épinglage termine après lui.
        let later = now + TimeDuration::hours(6);
        let after = mark_ready(&db, processing.id, &ready, later, cache_ttl(&config()))
            .await
            .expect("seconde ingestion");
        assert_eq!(
            after.expires_at,
            pinned_expiry(now),
            "l'échéance épinglée doit survivre à la ré-ingestion"
        );
    }

    /// Same invariant on the way in: rearming the row `PROCESSING` keeps the
    /// later deadline.
    #[tokio::test]
    async fn begin_processing_never_shortens_a_pinned_expiry() {
        let (_dir, db) = database().await;
        let now = test_now();
        let source = source("https://example.com/rearmed.mp4");
        let ready = ReadyAsset::from_ingested(&ingested(
            "https://example.com/rearmed.mp4",
            PathBuf::from("/tmp/rearmed.mp4"),
        ));
        let processing = begin_processing(&db, &source, now, cache_ttl(&config()))
            .await
            .expect("ligne");
        mark_ready(&db, processing.id, &ready, now, cache_ttl(&config()))
            .await
            .expect("READY");
        pin(&db, processing.id, now).await.expect("épinglage");

        begin_processing(
            &db,
            &source,
            now + TimeDuration::hours(6),
            cache_ttl(&config()),
        )
        .await
        .expect("réarme");
        let stored = db
            .media_assets()
            .get(processing.id)
            .await
            .expect("lecture")
            .expect("asset présent");
        assert_eq!(stored.expires_at, pinned_expiry(now));
    }

    /// The title found while a link plays only fills a card that has none, and
    /// the answer tells whether the board must be told.
    #[tokio::test]
    async fn the_title_of_a_link_never_replaces_the_one_of_its_card() {
        let (_dir, db) = database().await;
        let now = test_now();
        let asset = begin_processing(
            &db,
            &source("https://example.com/titled.mp4"),
            now,
            cache_ttl(&config()),
        )
        .await
        .expect("asset");
        for (guild, typed, changed, kept) in [
            ("123456789012345678", Some("typed"), false, "typed"),
            ("223456789012345678", None, true, "found"),
        ] {
            let item = MediaBoardItem {
                id: MediaBoardItemId::new_v4(),
                guild_id: GuildId::parse(guild).expect("guild"),
                media_asset_id: asset.id,
                title: typed.map(str::to_owned),
                message: None,
                created_by_discord_user_id: None,
                created_by_name: None,
                created_at: now,
                artwork_asset_id: None,
                artwork_on_overlay: false,
                display_duration_sec: None,
                display_scale_percent: None,
                start_offset_cs: None,
            };
            db.media_board().create(&item).await.expect("card");
            // The title of the media it showed before.
            let replaced = MediaAssetId::new_v4();
            assert!(!title_untitled_item(&db, item.id, replaced, "old")
                .await
                .expect("update"));
            let updated = title_untitled_item(&db, item.id, asset.id, "found")
                .await
                .expect("update");
            assert_eq!(updated, changed, "{typed:?}");
            let stored = db.media_board().get(item.id).await.expect("read");
            assert_eq!(stored.expect("card").title.as_deref(), Some(kept));
            // A second title changes nothing any more.
            assert!(!title_untitled_item(&db, item.id, asset.id, "later")
                .await
                .expect("update"));
        }
        let unknown = MediaBoardItemId::new_v4();
        assert!(!title_untitled_item(&db, unknown, asset.id, "found")
            .await
            .expect("update"));
    }

    /// A start-up pass repairs the board rows an older build left with a short
    /// expiry (the media stayed on the board but was refused once expired).
    #[tokio::test]
    async fn repin_board_assets_restores_a_pin_lost_to_a_concurrent_ingestion() {
        let (_dir, db) = database().await;
        let now = test_now();
        let assets = db.media_assets();
        let source = source("https://example.com/board.mp4");
        let processing = begin_processing(&db, &source, now, cache_ttl(&config()))
            .await
            .expect("ligne");
        let ready = ReadyAsset::from_ingested(&ingested(
            "https://example.com/board.mp4",
            PathBuf::from("/tmp/board.mp4"),
        ));
        let video = mark_ready(&db, processing.id, &ready, now, cache_ttl(&config()))
            .await
            .expect("READY");

        let cover = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: format!("{}#cover", video.source_hash),
            source_url: format!("{}#cover", video.source_url),
            source_title: None,
            kind: MediaKind::Image,
            mime: "image/jpeg".to_owned(),
            duration_sec: None,
            duration_cs: None,
            width: Some(320),
            height: Some(240),
            is_vertical: false,
            crop: None,
            storage_path: "/tmp/board.cover.jpg".to_owned(),
            size_bytes: 12,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: now,
            expires_at: now + TimeDuration::hours(1),
            created_at: now,
        };
        assets.insert(&cover).await.expect("image");
        assets
            .set_cover(video.id, Some(cover.id))
            .await
            .expect("liaison");

        db.media_board()
            .create(&MediaBoardItem {
                id: MediaBoardItemId::new_v4(),
                guild_id: GuildId::parse("123456789012345678").expect("guilde"),
                media_asset_id: video.id,
                title: None,
                message: None,
                created_by_discord_user_id: None,
                created_by_name: None,
                created_at: now,
                artwork_asset_id: None,
                artwork_on_overlay: false,
                display_duration_sec: None,
                display_scale_percent: None,
                start_offset_cs: None,
            })
            .await
            .expect("élément de board");

        // État laissé par la course : la vidéo et son image ont le TTL de cache.
        for id in [video.id, cover.id] {
            sqlx::query("UPDATE media_assets SET expires_at = ? WHERE id = ?")
                .bind(datetime_to_ms(now + TimeDuration::hours(12)))
                .bind(id.to_canonical())
                .execute(db.pool())
                .await
                .expect("échéance courte");
        }

        let repaired = repin_board_assets(&db, now).await.expect("réparation");
        assert_eq!(repaired, 2, "la vidéo et son image sont réépinglées");
        assert_eq!(
            assets
                .get(video.id)
                .await
                .expect("lecture")
                .expect("vidéo")
                .expires_at,
            pinned_expiry(now)
        );
        assert_eq!(
            assets
                .get(cover.id)
                .await
                .expect("lecture")
                .expect("image")
                .expires_at,
            pinned_expiry(now)
        );
    }

    #[tokio::test]
    async fn failed_assets_carry_code_and_message() {
        let (_dir, db) = database().await;
        let source = source("https://example.com/broken.mp4");
        let now = test_now();
        let asset = begin_processing(&db, &source, now, TimeDuration::hours(1))
            .await
            .expect("ligne PROCESSING");

        let error = MediaError::new(
            MediaErrorCode::DownloadFailed,
            "échec du téléchargement de la source",
        );
        let failed = mark_failed(&db, asset.id, &error, now)
            .await
            .expect("marquage FAILED");

        assert!(failed);
        let stored = db
            .media_assets()
            .get(asset.id)
            .await
            .expect("lecture")
            .expect("asset présent");
        assert_eq!(stored.status, MediaStatus::Failed);
        assert_eq!(
            stored.error.as_deref(),
            Some("[DOWNLOAD_FAILED] échec du téléchargement de la source")
        );
        assert_eq!(stored.expires_at, now + FAILED_TTL);
    }

    /// A failure that comes late never breaks a row another ingestion made
    /// playable meanwhile.
    #[tokio::test]
    async fn a_failure_only_fails_a_row_still_processing() {
        let (dir, db) = database().await;
        let source = source("https://example.com/twice.mp4");
        let now = test_now();
        let ttl = TimeDuration::hours(1);
        let asset = begin_processing(&db, &source, now, ttl)
            .await
            .expect("ligne PROCESSING");
        let path = dir.path().join("twice.mp4");
        let ready = ReadyAsset {
            source_hash: source.source_hash.clone(),
            source_url: source.canonical_url.clone(),
            source_title: None,
            kind: MediaKind::Video,
            mime: "video/mp4".to_owned(),
            duration_sec: Some(1),
            duration_cs: Some(100),
            width: None,
            height: None,
            is_vertical: false,
            crop: None,
            has_audio: true,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: 5,
        };
        mark_ready(&db, asset.id, &ready, now, ttl)
            .await
            .expect("READY");
        let error = MediaError::new(MediaErrorCode::DownloadFailed, "trop tard");

        let failed = mark_failed(&db, asset.id, &error, now)
            .await
            .expect("lecture");

        assert!(!failed);
        let stored = db.media_assets().get(asset.id).await.unwrap().unwrap();
        assert_eq!(stored.status, MediaStatus::Ready);
        assert_eq!(stored.error, None);
        assert_eq!(stored.storage_path, ready.storage_path);
    }

    #[tokio::test]
    async fn failure_detail_is_truncated_to_500_chars() {
        let long = "é".repeat(900);
        let error = MediaError::new(MediaErrorCode::InvalidMedia, long);
        let detail = failure_detail(&error);

        assert!(detail.starts_with("[INVALID_MEDIA] é"));
        assert_eq!(detail.chars().count(), MAX_ERROR_CHARS);
        assert!(!detail.contains('\u{0}'));
    }

    #[tokio::test]
    async fn find_reusable_requires_ready_file_and_freshness() {
        let (dir, db) = database().await;
        let now = test_now();
        let path = dir.path().join("cached.mp4");
        tokio::fs::write(&path, b"media")
            .await
            .expect("écriture fichier");
        let source = source("https://example.com/cached.mp4");

        let asset = begin_processing(&db, &source, now, TimeDuration::hours(1))
            .await
            .expect("ligne");
        let ready = ReadyAsset {
            source_hash: source.source_hash.clone(),
            source_url: source.canonical_url.clone(),
            source_title: Some("Clip en cache".into()),
            kind: MediaKind::Video,
            mime: "video/mp4".into(),
            duration_sec: Some(10),
            duration_cs: Some(1000),
            width: None,
            height: None,
            is_vertical: false,
            crop: None,
            has_audio: true,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: 5,
        };
        mark_ready(&db, asset.id, &ready, now, TimeDuration::hours(1))
            .await
            .expect("READY");

        let reused = find_reusable(&db, &config(), &source.source_hash, now)
            .await
            .expect("recherche")
            .expect("asset réutilisable");
        assert_eq!(reused.id, asset.id);
        // Un hit de cache garde le titre source écrit au passage READY.
        assert_eq!(reused.source_title.as_deref(), Some("Clip en cache"));

        // Fichier absent : pas de réutilisation.
        tokio::fs::remove_file(&path).await.expect("suppression");
        assert!(find_reusable(&db, &config(), &source.source_hash, now)
            .await
            .expect("recherche")
            .is_none());

        // Fichier présent mais asset expiré : pas de réutilisation. La première
        // recherche a repoussé l'expiration à `now + cache_ttl`, on va au-delà.
        tokio::fs::write(&path, b"media").await.expect("écriture");
        let later = now + cache_ttl(&config()) + TimeDuration::hours(1);
        assert!(find_reusable(&db, &config(), &source.source_hash, later)
            .await
            .expect("recherche")
            .is_none());
    }

    /// A live has no file: it is never served from the cache, so every
    /// ingestion of its link checks again that it still runs.
    #[tokio::test]
    async fn a_live_is_never_a_cache_hit() {
        let (_dir, db) = database().await;
        let now = test_now();
        let ttl = TimeDuration::hours(1);
        let source = source("https://www.youtube.com/watch?v=liveNow");
        let asset = begin_processing(&db, &source, now, ttl)
            .await
            .expect("ligne");
        let live = LiveDetails {
            source_url: source.canonical_url.clone(),
            title: None,
            width: None,
            height: None,
        };
        let stored = mark_live(&db, asset.id, &live, now, ttl)
            .await
            .expect("direct");
        assert_eq!(stored.status, MediaStatus::Ready);
        assert_eq!(stored.storage_path, "");

        assert!(!is_cached(&db, &source.source_hash, now)
            .await
            .expect("lookup"));
    }

    #[tokio::test]
    async fn is_cached_reads_ready_files_without_extending_the_cache() {
        let (dir, db) = database().await;
        let now = test_now();
        let path = dir.path().join("lookup.mp4");
        tokio::fs::write(&path, b"media")
            .await
            .expect("écriture fichier");
        let source = source("https://example.com/lookup.mp4");
        let asset = begin_processing(&db, &source, now, TimeDuration::hours(1))
            .await
            .expect("ligne");
        let ready = ReadyAsset {
            source_hash: source.source_hash.clone(),
            source_url: source.canonical_url.clone(),
            source_title: None,
            kind: MediaKind::Video,
            mime: "video/mp4".into(),
            duration_sec: Some(10),
            duration_cs: Some(1000),
            width: None,
            height: None,
            is_vertical: false,
            crop: None,
            has_audio: true,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: 5,
        };
        mark_ready(&db, asset.id, &ready, now, TimeDuration::hours(1))
            .await
            .expect("READY");
        let before = db
            .media_assets()
            .get(asset.id)
            .await
            .expect("lecture")
            .expect("asset présent");

        assert!(is_cached(&db, &source.source_hash, now)
            .await
            .expect("lookup"));

        // A lookup is a read: it must not keep a media alive.
        let after = db
            .media_assets()
            .get(asset.id)
            .await
            .expect("lecture")
            .expect("asset présent");
        assert_eq!(before.expires_at, after.expires_at);
        assert_eq!(before.last_accessed_at, after.last_accessed_at);

        // Missing file, then expired asset: both are cache misses.
        tokio::fs::remove_file(&path).await.expect("suppression");
        assert!(!is_cached(&db, &source.source_hash, now)
            .await
            .expect("lookup"));
        tokio::fs::write(&path, b"media").await.expect("écriture");
        let later = now + TimeDuration::hours(2);
        assert!(!is_cached(&db, &source.source_hash, later)
            .await
            .expect("lookup"));
    }

    #[test]
    fn cache_entry_matches_asset_fields() {
        let now = test_now();
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: "hash".into(),
            source_url: "https://example.com".into(),
            source_title: None,
            kind: MediaKind::Image,
            mime: "image/jpeg".into(),
            duration_sec: None,
            duration_cs: None,
            width: None,
            height: None,
            is_vertical: false,
            crop: None,
            storage_path: String::new(),
            size_bytes: 512,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: now,
            expires_at: now + Duration::hours(1),
            created_at: now - Duration::minutes(2),
        };

        let entry = cache_entry(&asset, true, false);
        assert_eq!(entry.key, "hash");
        assert_eq!(entry.size_bytes, 512);
        assert!(entry.pinned);
        assert!(!entry.active);
        assert!(!entry.is_evictable());
    }

    #[test]
    fn pinned_expiry_is_far_future() {
        let now = test_now();
        assert_eq!(
            pinned_expiry(now),
            now + TimeDuration::days(PINNED_TTL_DAYS)
        );
    }
}
