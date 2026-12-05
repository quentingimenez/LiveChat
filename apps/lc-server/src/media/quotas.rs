//! Budgets de stockage : cache non persistant et board média persistant.
//!
//! Le legacy distinguait deux budgets :
//!
//! - le cache (médias non épinglés) est évincé LRU quand une nouvelle ingestion
//!   dépasserait `MEDIA_CACHE_MAX_TOTAL_MB` ; les médias épinglés au board média
//!   ou référencés par un job `PENDING`/`PLAYING` sont protégés ;
//! - le board média ne s'évince jamais automatiquement : un ajout qui dépasserait
//!   `MEDIA_BOARD_MAX_TOTAL_MB` échoue en `BOARD_STORAGE_LIMIT_REACHED`.
//!
//! Les décisions pures (tri, plan d'éviction) viennent de
//! [`lc_media::cache`] ; ce module fournit les entrées d'éviction depuis SQLite
//! et applique le plan (suppression des fichiers puis des lignes).

use std::collections::HashSet;

use lc_db::{Db, DbError};
use lc_domain::enums::MediaStatus;
use lc_domain::ids::GuildId;
use lc_media::cache::{plan_cache_eviction, CacheEntry, CacheEvictionPlan};
use lc_media::config::MediaConfig;
use lc_media::error::{MediaError, MediaErrorCode};
use lc_media::ingest::try_lock_source_hash;
use lc_media::storage::MediaStorage;
use time::UtcDateTime;

use crate::media::assets::cache_entry;
use crate::media::errors::{MediaServiceError, MediaServiceResult};

const BYTES_PER_MEGABYTE: u64 = 1024 * 1024;

/// Construit les entrées d'éviction du cache depuis SQLite.
///
/// `pinned` = présent dans le board média (toutes guildes), `active` = référencé
/// par un job `PENDING`/`PLAYING`. Les repositories `lc-db` n'exposent pas de
/// requête « assets référencés » : on interroge directement le pool sur les
/// colonnes du schéma (documenté dans `docs/rust/server-ingest.md`).
pub async fn cache_entries(db: &Db) -> Result<Vec<CacheEntry>, DbError> {
    let assets = db
        .media_assets()
        .list_by_status(MediaStatus::Ready, 0)
        .await?;
    let pinned =
        query_asset_ids(db, "SELECT DISTINCT media_asset_id FROM media_board_items").await?;
    let active = query_asset_ids(
        db,
        "SELECT DISTINCT media_asset_id FROM playback_jobs \
          WHERE media_asset_id IS NOT NULL AND status IN ('PENDING', 'PLAYING')",
    )
    .await?;

    Ok(assets
        .iter()
        .map(|asset| {
            let id = asset.id.to_canonical();
            cache_entry(asset, pinned.contains(&id), active.contains(&id))
        })
        .collect())
}

/// Exécute une requête d'identifiants d'assets et retourne l'ensemble.
async fn query_asset_ids(db: &Db, sql: &str) -> Result<HashSet<String>, DbError> {
    let ids = sqlx::query_scalar::<_, String>(sql)
        .fetch_all(db.pool())
        .await?;
    Ok(ids.into_iter().collect())
}

/// Held while a cache budget is applied, evictions included. Nothing is
/// waited for under it (the locks of the evicted media are only tried), so
/// it never blocks behind a conversion.
static CACHE_BUDGET: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Applique le budget du cache avant de persister un nouveau média.
///
/// `required_bytes` est la taille du fichier normalisé, `exclude_source_hash`
/// l'empreinte du média en cours d'ingestion (jamais évincé). En cas de budget
/// insuffisant, renvoie `CACHE_STORAGE_LIMIT_REACHED` (422 côté route).
///
/// The media being ingested is not counted either: a forced refresh keeps its
/// row `READY` while it runs, and the new file replaces the one counted there.
///
/// A media whose source lock is held is never evicted, like an active one: an
/// ingestion of it is under way (a forced refresh keeps its row `READY`) or a
/// purge has it. The lock of each evicted media is held while it goes.
///
/// One budget is applied at a time ([`CACHE_BUDGET`]): two media settled
/// together would plan to evict the same one, and the second would be
/// refused room that the first is making.
pub async fn enforce_cache_budget(
    db: &Db,
    storage: &MediaStorage,
    config: &MediaConfig,
    required_bytes: u64,
    exclude_source_hash: Option<&str>,
) -> MediaServiceResult<()> {
    let _budget = CACHE_BUDGET.lock().await;
    let mut entries = cache_entries(db).await?;
    entries.retain(|entry| exclude_source_hash != Some(entry.key.as_str()));
    let (plan, _evicted_locks) = loop {
        let plan = plan_cache_eviction(
            &entries,
            required_bytes,
            config.storage.cache_max_total_bytes,
            exclude_source_hash,
        );
        if !plan.has_capacity {
            return Err(MediaServiceError::Media(cache_limit_error(&plan)));
        }
        let mut locks = Vec::with_capacity(plan.evicted_keys.len());
        let mut busy = Vec::new();
        for key in &plan.evicted_keys {
            match try_lock_source_hash(key) {
                Some(lock) => locks.push(lock),
                None => busy.push(key.as_str()),
            }
        }
        if busy.is_empty() {
            break (plan, locks);
        }
        // Each pass protects at least one more media: the loop ends.
        for entry in &mut entries {
            if busy.contains(&entry.key.as_str()) {
                entry.active = true;
            }
        }
    };

    for key in &plan.evicted_keys {
        let Some(asset) = db.media_assets().get_by_source_hash(key).await? else {
            continue;
        };

        // Supprime les variantes `<root>/<hash>.*` puis, en dernier recours, le
        // chemin persisté (qui peut être hors racine si la configuration a
        // changé entre deux démarrages).
        storage.remove_variants(&asset.source_hash)?;
        if !asset.storage_path.is_empty() {
            storage.remove_path(std::path::Path::new(&asset.storage_path))?;
        }

        sqlx::query("DELETE FROM media_assets WHERE id = ?")
            .bind(asset.id.to_canonical())
            .execute(db.pool())
            .await
            .map_err(DbError::from)?;

        tracing::info!(
            source_hash = %asset.source_hash,
            size_bytes = asset.size_bytes,
            "asset média évincé du cache"
        );
    }

    Ok(())
}

/// Construit l'erreur legacy de dépassement du cache.
fn cache_limit_error(plan: &CacheEvictionPlan) -> MediaError {
    MediaError::new(
        MediaErrorCode::CacheStorageLimitReached,
        format!(
            "Cache storage limit reached ({used}/{max} MB). Unable to store {missing} MB more.",
            used = bytes_to_megabytes(plan.total_before_bytes),
            max = bytes_to_megabytes(plan.max_total_bytes),
            missing = bytes_to_megabytes(plan.missing_bytes()),
        ),
    )
}

/// Somme des tailles des médias du board média d'une guilde.
pub async fn board_usage_bytes(db: &Db, guild_id: &GuildId) -> Result<i64, DbError> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COALESCE(SUM(assets.size_bytes), 0) \
           FROM media_board_items AS items \
           JOIN media_assets AS assets ON assets.id = items.media_asset_id \
          WHERE items.guild_id = ?",
    )
    .bind(guild_id.as_str())
    .fetch_one(db.pool())
    .await
    .map_err(DbError::from)
}

/// Vérifie que le board média de la guilde peut accueillir un média.
///
/// The per-guild `guilds.board_quota_mb` override (migration 0011) replaces the
/// server-wide `MEDIA_BOARD_MAX_TOTAL_MB` when it is set; a guild without a
/// settings row keeps the server limit.
pub async fn ensure_board_capacity(
    db: &Db,
    config: &MediaConfig,
    guild_id: &GuildId,
    requested_bytes: i64,
) -> MediaServiceResult<()> {
    let current = board_usage_bytes(db, guild_id).await?;
    let max = board_limit_bytes(db, config, guild_id).await?;

    if requested_bytes > 0 && current.saturating_add(requested_bytes) > max {
        return Err(MediaServiceError::Media(board_limit_error(
            current,
            max,
            requested_bytes,
        )));
    }

    Ok(())
}

/// Storage limit of a guild's board, in bytes.
async fn board_limit_bytes(
    db: &Db,
    config: &MediaConfig,
    guild_id: &GuildId,
) -> Result<i64, DbError> {
    Ok(match db.guilds().board_quota_mb(guild_id).await? {
        Some(quota_mb) => {
            let megabytes = u64::try_from(quota_mb).unwrap_or(1).max(1);
            i64::try_from(megabytes.saturating_mul(BYTES_PER_MEGABYTE)).unwrap_or(i64::MAX)
        }
        None => i64::try_from(config.storage.board_max_total_bytes).unwrap_or(i64::MAX),
    })
}

/// Whether what a guild's board already holds is over its limit.
///
/// A stream joins the board before its size is known: this is its check, once
/// the size is written.
pub async fn board_is_over_limit(
    db: &Db,
    config: &MediaConfig,
    guild_id: &GuildId,
) -> MediaServiceResult<bool> {
    Ok(board_usage_bytes(db, guild_id).await? > board_limit_bytes(db, config, guild_id).await?)
}

/// Construit l'erreur legacy de dépassement du board média.
fn board_limit_error(current: i64, max: i64, requested: i64) -> MediaError {
    MediaError::new(
        MediaErrorCode::BoardStorageLimitReached,
        format!(
            "Persistent media board storage limit reached ({current}/{max} MB). \
             Requested media: {requested} MB. Remove older board media first.",
            current = bytes_to_megabytes(u64::try_from(current).unwrap_or(0)),
            max = bytes_to_megabytes(u64::try_from(max).unwrap_or(0)),
            requested = bytes_to_megabytes(u64::try_from(requested).unwrap_or(0)),
        ),
    )
}

/// Conversion octets → mégaoctets arrondis (messages d'erreur legacy).
fn bytes_to_megabytes(bytes: u64) -> u64 {
    bytes / BYTES_PER_MEGABYTE
}

/// Récupère les assets prêts dont l'expiration est dépassée ou dont le fichier
/// n'existe plus (worker de purge Phase 5b, exposé pour les tests).
pub async fn purge_candidates(
    db: &Db,
    config: &MediaConfig,
    now: UtcDateTime,
) -> MediaServiceResult<Vec<String>> {
    let entries = cache_entries(db).await?;
    let ttl_ms = i64::try_from(config.storage.cache_ttl.as_millis()).unwrap_or(i64::MAX);
    Ok(lc_media::cache::purge_candidates(
        &entries,
        lc_domain::time::datetime_to_ms(now),
        ttl_ms,
    ))
}

/// Évince explicitement une liste d'empreintes (utilisé par les tests et la
/// purge de Phase 5b).
pub async fn evict_source_hashes(
    db: &Db,
    storage: &MediaStorage,
    source_hashes: &[String],
) -> MediaServiceResult<usize> {
    let mut evicted = 0;
    for hash in source_hashes {
        let Some(asset) = db.media_assets().get_by_source_hash(hash).await? else {
            continue;
        };
        storage.remove_variants(&asset.source_hash)?;
        if !asset.storage_path.is_empty() {
            storage.remove_path(std::path::Path::new(&asset.storage_path))?;
        }
        sqlx::query("DELETE FROM media_assets WHERE id = ?")
            .bind(asset.id.to_canonical())
            .execute(db.pool())
            .await
            .map_err(DbError::from)?;
        evicted += 1;
    }
    Ok(evicted)
}

/// Taille d'un asset déjà persisté, en octets non signés.
pub fn asset_size_bytes(asset: &lc_domain::entities::MediaAsset) -> u64 {
    u64::try_from(asset.size_bytes).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use lc_db::DbConfig;
    use lc_domain::entities::{MediaAsset, PlaybackJob};
    use lc_domain::enums::{JobStatus, MediaKind};
    use lc_domain::ids::{GuildId, MediaAssetId, PlaybackJobId};
    use lc_domain::time::datetime_to_ms;
    use lc_media::storage::MediaStorage;
    use time::Duration;
    use uuid::Uuid;

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        db: Db,
        storage: MediaStorage,
        config: MediaConfig,
        now: UtcDateTime,
    }

    async fn fixture(cache_max_bytes: u64, board_max_bytes: u64) -> Fixture {
        let dir = tempfile::tempdir().expect("dossier temporaire");
        let db = Db::open(dir.path().join("test.db"), &DbConfig::default())
            .await
            .expect("base de test");
        let mut config = MediaConfig::default();
        config.storage.directory = dir.path().join("media");
        config.storage.cache_max_total_bytes = cache_max_bytes;
        config.storage.board_max_total_bytes = board_max_bytes;
        let storage = MediaStorage::new(&config.storage);
        storage.ensure().expect("racine de stockage");
        Fixture {
            _dir: dir,
            db,
            storage,
            config,
            now: UtcDateTime::now(),
        }
    }

    async fn insert_asset(
        db: &Db,
        dir: &std::path::Path,
        hash: &str,
        size: i64,
        last_accessed_at: UtcDateTime,
    ) -> MediaAsset {
        let path = dir.join(format!("{hash}.mp4"));
        tokio::fs::write(&path, vec![0_u8; usize::try_from(size).unwrap()])
            .await
            .expect("fichier média");
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: hash.to_owned(),
            source_url: format!("https://example.com/{hash}"),
            source_title: None,
            kind: MediaKind::Video,
            mime: "video/mp4".into(),
            duration_sec: Some(5),
            duration_cs: Some(500),
            width: None,
            height: None,
            is_vertical: false,
            crop: None,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: size,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at,
            expires_at: last_accessed_at + Duration::hours(1),
            created_at: last_accessed_at - Duration::minutes(1),
        };
        db.media_assets()
            .insert(&asset)
            .await
            .expect("asset inséré");
        asset
    }

    #[tokio::test]
    async fn evicts_least_recently_used_asset_to_make_room() {
        let fixture = fixture(10, 1_000).await;
        let dir = fixture.config.storage.directory.clone();
        let older = fixture.now - Duration::hours(2);
        let recent = fixture.now - Duration::minutes(5);

        let first = insert_asset(&fixture.db, &dir, "hash-old", 6, older).await;
        let second = insert_asset(&fixture.db, &dir, "hash-new", 6, recent).await;

        // 6 + 6 > 10 : le plus ancien doit être évincé.
        enforce_cache_budget(&fixture.db, &fixture.storage, &fixture.config, 0, None)
            .await
            .expect("budget respecté");

        assert!(fixture
            .db
            .media_assets()
            .get(first.id)
            .await
            .expect("lecture")
            .is_none());
        assert!(fixture
            .db
            .media_assets()
            .get(second.id)
            .await
            .expect("lecture")
            .is_some());
    }

    /// A media an ingestion is writing (its source lock is held) is passed
    /// over: the next least recently used one goes instead.
    #[tokio::test]
    async fn a_media_being_ingested_is_not_evicted() {
        let fixture = fixture(10, 1_000).await;
        let dir = fixture.config.storage.directory.clone();
        let older = fixture.now - Duration::hours(2);
        let recent = fixture.now - Duration::minutes(5);
        let busy = insert_asset(&fixture.db, &dir, "quotas-busy-lru", 6, older).await;
        let free = insert_asset(&fixture.db, &dir, "quotas-free-mru", 6, recent).await;
        let _ingestion = lc_media::ingest::lock_source_hash(&busy.source_hash).await;

        enforce_cache_budget(&fixture.db, &fixture.storage, &fixture.config, 0, None)
            .await
            .expect("room made");

        let assets = fixture.db.media_assets();
        assert!(assets.get(busy.id).await.expect("lecture").is_some());
        assert!(tokio::fs::try_exists(&busy.storage_path).await.unwrap());
        assert!(assets.get(free.id).await.expect("lecture").is_none());
    }

    /// With only media being ingested to evict, the budget refuses, like
    /// with active ones.
    #[tokio::test]
    async fn media_being_ingested_cannot_make_room() {
        let fixture = fixture(10, 1_000).await;
        let dir = fixture.config.storage.directory.clone();
        let busy = insert_asset(&fixture.db, &dir, "quotas-busy-only", 6, fixture.now).await;
        let _ingestion = lc_media::ingest::lock_source_hash(&busy.source_hash).await;

        let error = enforce_cache_budget(&fixture.db, &fixture.storage, &fixture.config, 6, None)
            .await
            .expect_err("nothing can be evicted");

        assert_eq!(
            error.media_error().map(MediaError::code),
            Some(MediaErrorCode::CacheStorageLimitReached)
        );
        assert!(fixture
            .db
            .media_assets()
            .get(busy.id)
            .await
            .expect("lecture")
            .is_some());
    }

    /// The media being replaced leaves the count, the others stay in it.
    /// Two budgets are never applied at once: the second waits for the
    /// evictions of the first, then counts what is left.
    #[tokio::test]
    async fn a_budget_waits_for_the_one_being_applied() {
        let fixture = fixture(10, 1_000).await;
        let dir = fixture.config.storage.directory.clone();
        let old = insert_asset(&fixture.db, &dir, "quotas-serial", 6, fixture.now).await;
        let other_budget = CACHE_BUDGET.lock().await;

        {
            let enforcing =
                enforce_cache_budget(&fixture.db, &fixture.storage, &fixture.config, 6, None);
            tokio::pin!(enforcing);
            let waits = tokio::time::timeout(std::time::Duration::from_millis(50), &mut enforcing)
                .await
                .is_err();
            assert!(waits, "one budget at a time");
            let assets = fixture.db.media_assets();
            assert!(assets.get(old.id).await.expect("lecture").is_some());
            drop(other_budget);
            enforcing.await.expect("room made");
        }

        let assets = fixture.db.media_assets();
        assert!(assets.get(old.id).await.expect("lecture").is_none());
    }

    #[tokio::test]
    async fn only_the_replaced_media_leaves_the_count() {
        let fixture = fixture(10, 1_000).await;
        let dir = fixture.config.storage.directory.clone();
        let replaced = insert_asset(&fixture.db, &dir, "quotas-replaced", 6, fixture.now).await;
        let other = insert_asset(
            &fixture.db,
            &dir,
            "quotas-other",
            6,
            fixture.now - Duration::hours(1),
        )
        .await;

        // 6 (other) + 6 (new file) > 10: the other one goes, the replaced one
        // is not counted.
        enforce_cache_budget(
            &fixture.db,
            &fixture.storage,
            &fixture.config,
            6,
            Some(replaced.source_hash.as_str()),
        )
        .await
        .expect("room made");

        let assets = fixture.db.media_assets();
        assert!(assets.get(other.id).await.expect("lecture").is_none());
        assert!(assets.get(replaced.id).await.expect("lecture").is_some());
    }

    #[tokio::test]
    async fn active_assets_are_not_evicted_and_budget_fails() {
        let fixture = fixture(10, 1_000).await;
        let dir = fixture.config.storage.directory.clone();
        let asset = insert_asset(&fixture.db, &dir, "hash-active", 6, fixture.now).await;

        // Un job PENDING référence l'asset : il est protégé de l'éviction mais
        // reste compté dans le total du cache non persistant.
        let guild = GuildId::parse("123456789012345678").expect("guilde");
        let job = PlaybackJob {
            id: PlaybackJobId::new_v4(),
            guild_id: guild,
            media_asset_id: Some(asset.id),
            text: None,
            show_text: false,
            author_name: None,
            author_image: None,
            duration_sec: 5,
            duration_cs: Some(500),
            source: lc_domain::enums::JobSource::Board,
            status: JobStatus::Pending,
            resume_offset_sec: 0,
            start_offset_cs: None,
            last_playback_state_at: None,
            submission_date: fixture.now,
            execution_date: fixture.now,
            scheduled_at: fixture.now,
            started_at: None,
            finished_at: None,
        };
        fixture
            .db
            .playback_jobs()
            .create(&job)
            .await
            .expect("job inséré");

        let error = enforce_cache_budget(&fixture.db, &fixture.storage, &fixture.config, 6, None)
            .await
            .expect_err("budget insuffisant : l'asset actif ne peut pas être évincé");

        let media = error.media_error().expect("erreur média");
        assert_eq!(media.code(), MediaErrorCode::CacheStorageLimitReached);
        assert!(media.message().contains("Cache storage limit reached"));
        assert!(fixture
            .db
            .media_assets()
            .get(asset.id)
            .await
            .expect("lecture")
            .is_some());
    }

    #[tokio::test]
    async fn board_capacity_is_enforced_per_guild() {
        let fixture = fixture(1_000, 10).await;
        let dir = fixture.config.storage.directory.clone();
        let asset = insert_asset(&fixture.db, &dir, "hash-board", 20, fixture.now).await;
        let guild = GuildId::parse("123456789012345678").expect("guilde");

        // Guilde vide : tout passe.
        ensure_board_capacity(&fixture.db, &fixture.config, &guild, 5)
            .await
            .expect("guilde vide");

        // Un élément de 20 octets occupe déjà plus que le budget de 10 octets.
        sqlx::query(
            "INSERT INTO media_board_items (id, guild_id, media_asset_id, created_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(guild.as_str())
        .bind(asset.id.to_canonical())
        .bind(datetime_to_ms(fixture.now))
        .execute(fixture.db.pool())
        .await
        .expect("élément de board");

        let error = ensure_board_capacity(&fixture.db, &fixture.config, &guild, 5)
            .await
            .expect_err("budget board insuffisant");
        let media = error.media_error().expect("erreur média");
        assert_eq!(media.code(), MediaErrorCode::BoardStorageLimitReached);
        assert!(media
            .message()
            .contains("Persistent media board storage limit reached"));

        // The per-guild quota overrides the (tiny) server limit.
        fixture
            .db
            .guilds()
            .set_board_quota_mb(&guild, Some(10))
            .await
            .expect("quota de guilde");
        ensure_board_capacity(&fixture.db, &fixture.config, &guild, 2 * 1024 * 1024)
            .await
            .expect("le quota de guilde accepte 2 Mio");

        fixture
            .db
            .guilds()
            .set_board_quota_mb(&guild, Some(1))
            .await
            .expect("quota de guilde réduit");
        let error = ensure_board_capacity(&fixture.db, &fixture.config, &guild, 2 * 1024 * 1024)
            .await
            .expect_err("le quota de guilde refuse 2 Mio");
        let media = error.media_error().expect("erreur média");
        assert_eq!(media.code(), MediaErrorCode::BoardStorageLimitReached);
    }
}
