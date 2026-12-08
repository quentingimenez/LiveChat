//! Contrat d'ouverture de la base : migration, idempotence, pragmas,
//! intégrité référentielle et vérification de version.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use lc_db::{Db, DbConfig, DbError, SCHEMA_VERSION};
use lc_domain::{MediaAssetId, MediaBoardItemId};
use sqlx::Row;

/// Vérifie qu'un index existe sur `table`, non unique, non partiel, avec
/// exactement `columns` dans l'ordre. Un homonyme incorrect fait échouer.
async fn assert_index_definition(db: &Db, table: &str, index: &str, columns: &[&str]) {
    let entries = sqlx::query(&format!("PRAGMA index_list('{table}')"))
        .fetch_all(db.pool())
        .await
        .unwrap();
    let entry = entries
        .iter()
        .find(|row| row.get::<String, _>("name") == index)
        .unwrap_or_else(|| panic!("index `{index}` absent de `{table}`"));
    assert_eq!(
        entry.get::<i64, _>("unique"),
        0,
        "`{index}` ne doit pas être unique"
    );
    assert_eq!(
        entry.get::<i64, _>("partial"),
        0,
        "`{index}` ne doit pas être partiel"
    );
    assert_eq!(
        entry.get::<String, _>("origin"),
        "c",
        "`{index}` doit être créé par un CREATE INDEX"
    );

    let infos = sqlx::query(&format!("PRAGMA index_info('{index}')"))
        .fetch_all(db.pool())
        .await
        .unwrap();
    let actual: Vec<String> = infos
        .iter()
        .map(|row| row.get::<String, _>("name"))
        .collect();
    let expected: Vec<String> = columns.iter().map(|column| (*column).to_owned()).collect();
    assert_eq!(actual, expected, "colonnes de `{index}`");
}

#[tokio::test]
async fn migration_fraiche_puis_idempotente() {
    let (db, dir) = common::temp_db().await;
    let path = dir.path().join("livechat.db");

    assert_eq!(
        db.get_metadata("schema_version").await.unwrap().as_deref(),
        Some(SCHEMA_VERSION)
    );

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master \
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name <> '_sqlx_migrations' \
         ORDER BY name",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    for expected in [
        "admin_audit",
        "admin_sessions",
        "app_metadata",
        "discord_link_codes",
        "guild_ban_devices",
        "guild_bans",
        "guild_invites",
        "guild_members",
        "guild_upload_cache",
        "guilds",
        "ingest_clients",
        "media_assets",
        "media_board_favorites",
        "media_board_items",
        "overlay_clients",
        "pairing_codes",
        "playback_jobs",
        "role_rights",
        "server_flags",
        "soundboard_categories",
        "soundboard_entries",
    ] {
        assert!(
            tables.iter().any(|table| table == expected),
            "table `{expected}` absente (tables : {tables:?})"
        );
    }
    assert_eq!(tables.len(), 21, "tables inattendues : {tables:?}");

    // L'invariant « un seul PLAYING par guilde » est porté par un index unique
    // partiel créé par la migration 0002.
    let index_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
         AND name = 'idx_playback_jobs_single_playing'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(
        index_count, 1,
        "la migration 0002 doit créer l'index unique partiel de l'invariant PLAYING"
    );

    // La migration 0022 est déjà appliquée par des bases existantes : son
    // checksum SQLx est épinglé ici pour qu'une réécriture échoue dès les
    // tests, sans attendre un `VersionMismatch(22)` sur une base existante.
    let checksum: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = 22")
            .fetch_one(db.pool())
            .await
            .unwrap();
    let checksum: String = checksum.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        checksum, "bac7d91e4f6e4bc9eda46b3217a204af2ae85ee88b3057a6af57a42e5a450c0a4137e7a13ceebb16dbb046e045296d9f",
        "la migration 0022 ne doit jamais être réécrite"
    );

    // Les deux index de 0022 doivent avoir la définition attendue : un index
    // homonyme incorrect (mauvaises colonnes, unique ou partiel) est rejeté.
    assert_index_definition(
        &db,
        "media_assets",
        "idx_media_assets_cover_asset",
        &["cover_asset_id"],
    )
    .await;
    assert_index_definition(
        &db,
        "media_board_items",
        "idx_media_board_items_artwork_asset",
        &["artwork_asset_id"],
    )
    .await;

    // Relancer les migrations ne rejoue rien et ne casse rien.
    db.migrate().await.unwrap();
    db.migrate().await.unwrap();
    assert_eq!(
        db.get_metadata("schema_version").await.unwrap().as_deref(),
        Some(SCHEMA_VERSION)
    );

    // Rouvrir une base existante réapplique zéro migration et retrouve la version.
    let reopened = Db::open(&path, &DbConfig::default()).await.unwrap();
    assert_eq!(
        reopened
            .get_metadata("schema_version")
            .await
            .unwrap()
            .as_deref(),
        Some(SCHEMA_VERSION)
    );
}

/// Remplace l'index de couverture de 0022 par `create` sur une base migrée.
/// Une seule connexion : le DROP et le CREATE doivent voir le même schéma.
async fn base_avec_index_redefini(create: &str) -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("livechat.db");
    let db = Db::open(&path, &DbConfig::default().with_max_connections(1))
        .await
        .unwrap();
    sqlx::query("DROP INDEX idx_media_assets_cover_asset")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(create).execute(db.pool()).await.unwrap();
    (dir, db)
}

/// Le contrôle de définition rejette un homonyme aux mauvaises colonnes, comme
/// le permettrait `IF NOT EXISTS` si un index de même nom préexistait.
#[tokio::test]
#[should_panic(expected = "colonnes de `idx_media_assets_cover_asset`")]
async fn index_homonyme_incorrect_est_detecte() {
    let (_dir, db) = base_avec_index_redefini(
        "CREATE INDEX idx_media_assets_cover_asset ON media_assets (mime)",
    )
    .await;

    assert_index_definition(
        &db,
        "media_assets",
        "idx_media_assets_cover_asset",
        &["cover_asset_id"],
    )
    .await;
}

/// Un index homonyme `UNIQUE` est rejeté même si ses colonnes sont bonnes.
#[tokio::test]
#[should_panic(expected = "`idx_media_assets_cover_asset` ne doit pas être unique")]
async fn index_homonyme_unique_est_detecte() {
    let (_dir, db) = base_avec_index_redefini(
        "CREATE UNIQUE INDEX idx_media_assets_cover_asset ON media_assets (cover_asset_id)",
    )
    .await;

    assert_index_definition(
        &db,
        "media_assets",
        "idx_media_assets_cover_asset",
        &["cover_asset_id"],
    )
    .await;
}

/// Un index homonyme partiel est rejeté même si ses colonnes sont bonnes.
#[tokio::test]
#[should_panic(expected = "`idx_media_assets_cover_asset` ne doit pas être partiel")]
async fn index_homonyme_partiel_est_detecte() {
    let (_dir, db) = base_avec_index_redefini(
        "CREATE INDEX idx_media_assets_cover_asset ON media_assets (cover_asset_id) \
         WHERE cover_asset_id IS NOT NULL",
    )
    .await;

    assert_index_definition(
        &db,
        "media_assets",
        "idx_media_assets_cover_asset",
        &["cover_asset_id"],
    )
    .await;
}

#[tokio::test]
async fn pragmas_du_contrat_sont_actifs() {
    let (db, _dir) = common::temp_db().await;

    let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(foreign_keys, 1);

    let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(busy_timeout, 5_000);

    // `synchronous = NORMAL` (1) et non FULL (2).
    let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(synchronous, 1);
}

#[tokio::test]
async fn version_de_schema_inattendue_detectee() {
    let (db, _dir) = common::temp_db().await;

    db.set_metadata("schema_version", "2.9.9").await.unwrap();
    let error = db.ensure_schema_version().await.unwrap_err();
    match error {
        DbError::SchemaVersion { expected, found } => {
            assert_eq!(expected, SCHEMA_VERSION);
            assert_eq!(found, "2.9.9");
        }
        other => panic!("erreur inattendue : {other}"),
    }

    sqlx::query("DELETE FROM app_metadata WHERE key = 'schema_version'")
        .execute(db.pool())
        .await
        .unwrap();
    let error = db.ensure_schema_version().await.unwrap_err();
    match error {
        DbError::SchemaVersion { expected, found } => {
            assert_eq!(expected, SCHEMA_VERSION);
            assert_eq!(found, "<absente>");
        }
        other => panic!("erreur inattendue : {other}"),
    }
}

#[tokio::test]
async fn violation_de_cle_etrangere_rejetee() {
    let (db, _dir) = common::temp_db().await;

    let error = sqlx::query(
        "INSERT INTO media_board_items (id, guild_id, media_asset_id, created_at) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(MediaBoardItemId::new_v4().to_canonical())
    .bind("123456789012345678")
    .bind(MediaAssetId::new_v4().to_canonical())
    .bind(common::NOW_MS)
    .execute(db.pool())
    .await
    .unwrap_err();

    let error = DbError::from(error);
    assert!(
        error.is_foreign_key_violation(),
        "la FK media_asset_id aurait dû être refusée : {error}"
    );
}

#[tokio::test]
async fn violation_de_contrainte_check_rejetee() {
    let (db, _dir) = common::temp_db().await;

    let error = sqlx::query(
        "INSERT INTO media_assets ( \
            id, source_hash, source_url, kind, mime, storage_path, \
            last_accessed_at, expires_at, created_at \
         ) VALUES (?, ?, ?, 'GIF', 'image/gif', 'x', 0, 0, 0)",
    )
    .bind(MediaAssetId::new_v4().to_canonical())
    .bind("check-hash")
    .bind("https://example.test/x.gif")
    .execute(db.pool())
    .await
    .unwrap_err();
    assert!(
        DbError::from(error).is_check_violation(),
        "kind='GIF' viole le CHECK du contrat"
    );

    let error = sqlx::query(
        "INSERT INTO media_assets ( \
            id, source_hash, source_url, kind, mime, is_vertical, storage_path, \
            last_accessed_at, expires_at, created_at \
         ) VALUES (?, ?, ?, 'IMAGE', 'image/png', 2, 'x', 0, 0, 0)",
    )
    .bind(MediaAssetId::new_v4().to_canonical())
    .bind("check-hash-2")
    .bind("https://example.test/y.png")
    .execute(db.pool())
    .await
    .unwrap_err();
    assert!(
        DbError::from(error).is_check_violation(),
        "is_vertical=2 viole le CHECK 0/1"
    );
}

#[tokio::test]
async fn pairing_code_admin_flag_default_and_check() {
    let (db, _dir) = common::temp_db().await;

    // La colonne ajoutée par la migration 0007 est optionnelle à l'insertion
    // (DEFAULT 0) et contrainte à 0/1.
    sqlx::query(
        "INSERT INTO pairing_codes ( \
            code, guild_id, mode, created_by_discord_user_id, created_at \
         ) VALUES ('DEF001', '123456789012345678', 'NORMAL', '42', ?)",
    )
    .bind(common::NOW_MS)
    .execute(db.pool())
    .await
    .unwrap();
    let grants_admin: i64 =
        sqlx::query_scalar("SELECT grants_admin FROM pairing_codes WHERE code = 'DEF001'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(grants_admin, 0, "DEFAULT 0 de grants_admin");

    let error = sqlx::query(
        "INSERT INTO pairing_codes ( \
            code, guild_id, mode, grants_admin, created_by_discord_user_id, created_at \
         ) VALUES ('BAD001', '123456789012345678', 'NORMAL', 2, '42', ?)",
    )
    .bind(common::NOW_MS)
    .execute(db.pool())
    .await
    .unwrap_err();
    assert!(
        DbError::from(error).is_check_violation(),
        "grants_admin=2 doit violer le CHECK"
    );
}

#[tokio::test]
async fn dossier_parent_cree_et_urls_acceptees() {
    let dir = tempfile::tempdir().unwrap();

    // `open` crée les dossiers parents.
    let nested = dir.path().join("data").join("nested").join("livechat.db");
    let db = Db::open(&nested, &DbConfig::default()).await.unwrap();
    assert!(nested.exists(), "le fichier SQLite n'a pas été créé");
    db.close().await;

    // `connect` accepte une URL `file:` façon Prisma et crée aussi le dossier.
    let url_path = dir
        .path()
        .join("url")
        .join("prisma-style")
        .join("livechat.db");
    let url = format!("file:{}", url_path.display());
    let db = Db::connect(&url, &DbConfig::default()).await.unwrap();
    assert!(
        url_path.exists(),
        "le fichier SQLite n'a pas été créé via URL"
    );
    assert_eq!(
        db.get_metadata("schema_version").await.unwrap().as_deref(),
        Some(SCHEMA_VERSION)
    );
}

#[tokio::test]
async fn base_en_memoire_utilisable() {
    let db = common::memory_db().await;
    assert_eq!(
        db.get_metadata("schema_version").await.unwrap().as_deref(),
        Some(SCHEMA_VERSION)
    );
    assert_eq!(db.config().max_connections, 1);
}

/// Opens `dir/livechat.db` migrated up to `last_version` only (the embedded
/// migrations after it are left for [`Db::open`]), on one connection with the
/// production foreign key setting.
async fn pool_at_version(dir: &tempfile::TempDir, last_version: u32) -> sqlx::SqlitePool {
    let path = dir.path().join("livechat.db");
    let all_migrations = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let old_migrations = dir.path().join(format!("migrations-{last_version:04}"));
    std::fs::create_dir(&old_migrations).unwrap();
    for version in 1..=last_version {
        let prefix = format!("{version:04}_");
        let file = std::fs::read_dir(&all_migrations)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&prefix))
            })
            .unwrap_or_else(|| panic!("migration {prefix}* introuvable"));
        std::fs::copy(&file, old_migrations.join(file.file_name().unwrap())).unwrap();
    }
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::migrate::Migrator::new(old_migrations.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    pool
}

#[tokio::test]
async fn migration_0020_vers_0021_ajoute_les_appareils_sans_perdre_les_clients() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("livechat.db");

    // Base au schéma 0020, avec un client existant.
    let pool = pool_at_version(&dir, 20).await;
    sqlx::query(
        "INSERT INTO overlay_clients ( \
            id, guild_id, label, token_hash, session_mode, default_author_name, \
            default_author_image, created_by_discord_user_id, last_seen_at, \
            created_at, revoked_at \
         ) VALUES ('client-avant-0021', '123456789012345678', 'PC', 'hash', \
            'NORMAL', NULL, NULL, NULL, NULL, ?, NULL)",
    )
    .bind(common::NOW_MS)
    .execute(&pool)
    .await
    .unwrap();
    let before: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('overlay_clients')")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(!before.iter().any(|name| name == "device_hash"));
    pool.close().await;

    // Ouvre la même base avec les migrations embarquées : seule 0021 manque.
    let db = Db::open(&path, &DbConfig::default()).await.unwrap();

    let device_hash: Option<String> = sqlx::query_scalar(
        "SELECT device_hash FROM overlay_clients WHERE id = 'client-avant-0021'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(
        device_hash.is_none(),
        "la ligne existante obtient device_hash NULL"
    );

    let strict: i64 = sqlx::query_scalar(
        "SELECT \"strict\" FROM pragma_table_list WHERE name = 'guild_ban_devices'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(strict, 1, "guild_ban_devices doit être STRICT");

    sqlx::query(
        "INSERT INTO guild_bans ( \
            id, guild_id, member_id, discord_user_id, display_name, avatar, \
            banned_by, created_at \
         ) VALUES ('ban-0021', '123456789012345678', NULL, '777', 'Exilé', \
            NULL, NULL, ?)",
    )
    .bind(common::NOW_MS)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO guild_ban_devices (ban_id, guild_id, device_hash, created_at) \
         VALUES ('ban-0021', '123456789012345678', 'empreinte', ?)",
    )
    .bind(common::NOW_MS)
    .execute(db.pool())
    .await
    .unwrap();

    // La cascade de 0021 supprime les appareils avec leur ban.
    sqlx::query("DELETE FROM guild_bans WHERE id = 'ban-0021'")
        .execute(db.pool())
        .await
        .unwrap();
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM guild_ban_devices")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(remaining, 0, "la cascade doit supprimer les appareils");

    let violations = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(db.pool())
        .await
        .unwrap();
    assert!(violations.is_empty(), "PRAGMA foreign_key_check non vide");
}

/// Columns copied by migration 0029, in a stable order for comparisons.
const MEDIA_ASSET_COLUMNS: &str = "id, source_hash, source_url, kind, mime, duration_sec, \
    width, height, is_vertical, storage_path, size_bytes, status, error, last_accessed_at, \
    expires_at, created_at, cover_asset_id, source_title, duration_cs";

/// Every `media_assets` row rendered as text, ordered by id.
async fn media_asset_rows(pool: &sqlx::SqlitePool) -> Vec<String> {
    sqlx::query_scalar(&format!(
        "SELECT json_array({MEDIA_ASSET_COLUMNS}) FROM media_assets ORDER BY id"
    ))
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn migration_0029_accepte_les_lives_sans_perdre_le_board_ni_la_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("livechat.db");

    // Base au schéma 0028 : une vidéo avec sa pochette (auto-référence), un
    // élément de board avec image, une entrée de file qui joue la vidéo.
    let pool = pool_at_version(&dir, 28).await;
    for (id, kind, cover, title, duration_cs) in [
        ("cover-0027", "IMAGE", None, None, None),
        (
            "video-0027",
            "VIDEO",
            Some("cover-0027"),
            Some("Clip"),
            Some(640),
        ),
        ("audio-0027", "AUDIO", None, None, Some(1_234)),
    ] {
        sqlx::query(
            "INSERT INTO media_assets ( \
                id, source_hash, source_url, kind, mime, duration_sec, width, height, \
                is_vertical, storage_path, size_bytes, status, error, last_accessed_at, \
                expires_at, created_at, cover_asset_id, source_title, duration_cs \
             ) VALUES (?, 'hash-' || ?, 'https://example.test/' || ?, ?, 'video/mp4', 7, \
                1280, 720, 0, 'media/' || ?, 2048, 'READY', NULL, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .bind(kind)
        .bind(id)
        .bind(common::NOW_MS)
        .bind(common::NOW_MS + 3_600_000)
        .bind(common::NOW_MS)
        .bind(cover)
        .bind(title)
        .bind(duration_cs)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO media_board_items ( \
            id, guild_id, media_asset_id, title, created_at, artwork_asset_id, \
            artwork_on_overlay, display_duration_sec, display_scale_percent, start_offset_cs \
         ) VALUES ('item-0027', '123456789012345678', 'video-0027', 'Mon clip', ?, \
            'cover-0027', 1, 12, 150, 250)",
    )
    .bind(common::NOW_MS)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO playback_jobs ( \
            id, guild_id, media_asset_id, duration_sec, submission_date, execution_date, \
            scheduled_at, duration_cs \
         ) VALUES ('job-0027', '123456789012345678', 'audio-0027', 13, ?, ?, ?, 1234)",
    )
    .bind(common::NOW_MS)
    .bind(common::NOW_MS)
    .bind(common::NOW_MS)
    .execute(&pool)
    .await
    .unwrap();
    let assets_before = media_asset_rows(&pool).await;
    assert_eq!(assets_before.len(), 3);
    // This connection stays open across the migration with the old schema
    // cached: it must see the relaxed CHECK afterwards (schema cookie bump).
    let stale_connection = pool;

    // Ouvre la même base avec les migrations embarquées : seule 0029 manque.
    let db = Db::open(&path, &DbConfig::default()).await.unwrap();

    assert_eq!(
        media_asset_rows(db.pool()).await,
        assets_before,
        "chaque média garde ses valeurs, pochette comprise"
    );
    let item: (
        String,
        Option<String>,
        i64,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT media_asset_id, artwork_asset_id, artwork_on_overlay, \
                    display_duration_sec, display_scale_percent, start_offset_cs \
             FROM media_board_items WHERE id = 'item-0027'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(
        item,
        (
            "video-0027".to_owned(),
            Some("cover-0027".to_owned()),
            1,
            Some(12),
            Some(150),
            Some(250)
        ),
        "l'élément du board survit à la migration de media_assets"
    );
    let job_media: Option<String> =
        sqlx::query_scalar("SELECT media_asset_id FROM playback_jobs WHERE id = 'job-0027'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(job_media.as_deref(), Some("audio-0027"));

    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(integrity, "ok");
    let guard_left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_temp_schema WHERE name = 'migration_0029_guard'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(guard_left, 0, "la table de garde est supprimée");
    let strict: i64 =
        sqlx::query_scalar("SELECT \"strict\" FROM pragma_table_list WHERE name = 'media_assets'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(strict, 1, "media_assets reste STRICT");
    for index in [
        "idx_media_assets_expires_at",
        "idx_media_assets_status",
        "idx_media_assets_cover_asset",
        "idx_media_assets_kind",
    ] {
        let found: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_index_list('media_assets') WHERE name = ?",
        )
        .bind(index)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(found, 1, "index {index} présent");
    }
    for child in ["media_board_items", "playback_jobs", "media_assets"] {
        let parents: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT DISTINCT \"table\" FROM pragma_foreign_key_list('{child}') \
             WHERE \"from\" IN ('media_asset_id', 'artwork_asset_id', 'cover_asset_id')"
        ))
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(parents, ["media_assets"], "clés de {child}");
    }
    let writable_schema: i64 = sqlx::query_scalar("PRAGMA writable_schema")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(writable_schema, 0, "writable_schema est refermé");

    // Un live est accepté, un genre inconnu et un statut inconnu refusés.
    let insert_live = |kind: &'static str, status: Option<&'static str>| {
        sqlx::query(
            "INSERT INTO media_assets ( \
                id, source_hash, source_url, kind, mime, storage_path, size_bytes, status, \
                last_accessed_at, expires_at, created_at, live_status, live_checked_at \
             ) VALUES (lower(hex(randomblob(8))), lower(hex(randomblob(8))), \
                'https://www.twitch.tv/streamer', ?, 'video/mp4', '', 0, 'READY', ?, ?, ?, ?, ?)",
        )
        .bind(kind)
        .bind(common::NOW_MS)
        .bind(common::NOW_MS)
        .bind(common::NOW_MS)
        .bind(status)
        .bind(common::NOW_MS)
    };
    insert_live("LIVE", Some("ONLINE"))
        .execute(db.pool())
        .await
        .expect("un live en ligne est accepté");
    insert_live("LIVE", Some("OFFLINE"))
        .execute(db.pool())
        .await
        .expect("un live hors ligne est accepté");
    insert_live("LIVE", None)
        .execute(&stale_connection)
        .await
        .expect("une connexion ouverte avant la migration voit le CHECK élargi");
    stale_connection.close().await;
    assert!(insert_live("GIF", None).execute(db.pool()).await.is_err());
    assert!(insert_live("LIVE", Some("PAUSED"))
        .execute(db.pool())
        .await
        .is_err());

    // Les actions des clés étrangères vers la nouvelle table fonctionnent.
    sqlx::query("DELETE FROM media_assets WHERE id = 'cover-0027'")
        .execute(db.pool())
        .await
        .unwrap();
    let cover: Option<String> =
        sqlx::query_scalar("SELECT cover_asset_id FROM media_assets WHERE id = 'video-0027'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(cover, None, "ON DELETE SET NULL de la pochette");
    sqlx::query("DELETE FROM media_assets WHERE id = 'video-0027'")
        .execute(db.pool())
        .await
        .unwrap();
    let items: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_board_items")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(items, 0, "ON DELETE CASCADE du board");
    sqlx::query("DELETE FROM media_assets WHERE id = 'audio-0027'")
        .execute(db.pool())
        .await
        .unwrap();
    let job_media: Option<String> =
        sqlx::query_scalar("SELECT media_asset_id FROM playback_jobs WHERE id = 'job-0027'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(job_media, None, "ON DELETE SET NULL de la file");

    let violations = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(db.pool())
        .await
        .unwrap();
    assert!(violations.is_empty(), "PRAGMA foreign_key_check non vide");
}

/// `(unique, partial)` flags of an index of `table`, `None` when it is absent.
async fn index_flags(db: &Db, table: &str, index: &str) -> Option<(i64, i64)> {
    sqlx::query_as(&format!(
        "SELECT \"unique\", partial FROM pragma_index_list('{table}') WHERE name = ?"
    ))
    .bind(index)
    .fetch_optional(db.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn migration_0031_ajoute_la_soundboard_sans_toucher_au_board() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("livechat.db");

    // Base au schéma 0030 : un membre, un son sur le board, un favori.
    let pool = pool_at_version(&dir, 30).await;
    sqlx::query(
        "INSERT INTO guild_members (id, guild_id, display_name, role, created_at) \
         VALUES ('member-0031', '123456789012345678', 'Alice', 'MEMBER', ?)",
    )
    .bind(common::NOW_MS)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media_assets ( \
            id, source_hash, source_url, kind, mime, storage_path, size_bytes, status, \
            last_accessed_at, expires_at, created_at \
         ) VALUES ('audio-0031', 'hash-0031', 'https://example.test/son', 'AUDIO', \
            'audio/mpeg', 'media/son', 10, 'READY', ?, ?, ?)",
    )
    .bind(common::NOW_MS)
    .bind(common::NOW_MS)
    .bind(common::NOW_MS)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media_board_items (id, guild_id, media_asset_id, title, created_at) \
         VALUES ('item-0031', '123456789012345678', 'audio-0031', 'Son', ?)",
    )
    .bind(common::NOW_MS)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media_board_favorites (member_id, item_id, created_at) \
         VALUES ('member-0031', 'item-0031', ?)",
    )
    .bind(common::NOW_MS)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    // Ouvre la même base avec les migrations embarquées : seule 0031 manque.
    let db = Db::open(&path, &DbConfig::default()).await.unwrap();
    let favorite: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_board_favorites \
         WHERE member_id = 'member-0031' AND item_id = 'item-0031'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(favorite, 1, "le board et les favoris survivent à 0031");

    for table in ["soundboard_categories", "soundboard_entries"] {
        let strict: i64 =
            sqlx::query_scalar("SELECT \"strict\" FROM pragma_table_list WHERE name = ?")
                .bind(table)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(strict, 1, "{table} doit être STRICT");
    }
    // Shortcuts: one partial unique index per table.
    assert_eq!(
        index_flags(
            &db,
            "soundboard_entries",
            "idx_soundboard_entries_accelerator"
        )
        .await,
        Some((1, 1))
    );
    assert_eq!(
        index_flags(
            &db,
            "soundboard_categories",
            "idx_soundboard_categories_accelerator"
        )
        .await,
        Some((1, 1))
    );
    // Cascades from a board item or a category go through these indexes.
    assert_index_definition(
        &db,
        "soundboard_entries",
        "idx_soundboard_entries_item",
        &["item_id"],
    )
    .await;
    assert_index_definition(
        &db,
        "soundboard_entries",
        "idx_soundboard_entries_category",
        &["category_id"],
    )
    .await;

    let insert_category = |id: &'static str, name: String, accelerator: Option<&'static str>| {
        sqlx::query(
            "INSERT INTO soundboard_categories \
                (id, member_id, name, position, random_accelerator, created_at) \
             VALUES (?, 'member-0031', ?, 0, ?, ?)",
        )
        .bind(id)
        .bind(name)
        .bind(accelerator)
        .bind(common::NOW_MS)
    };
    insert_category("cat-1", "Memes".to_owned(), Some("Ctrl+K"))
        .execute(db.pool())
        .await
        .unwrap();
    // A shortcut is compared without ASCII case.
    let error = insert_category("cat-2", "Autres".to_owned(), Some("ctrl+k"))
        .execute(db.pool())
        .await
        .unwrap_err();
    assert!(DbError::from(error).is_unique_violation());
    let error = insert_category("cat-3", "Memes".to_owned(), None)
        .execute(db.pool())
        .await
        .unwrap_err();
    assert!(
        DbError::from(error).is_unique_violation(),
        "a name once per member"
    );
    for (id, name, accelerator) in [
        ("cat-4", String::new(), None),
        ("cat-5", "x".repeat(65), None),
        ("cat-6", "Vide".to_owned(), Some("")),
    ] {
        let error = insert_category(id, name, accelerator)
            .execute(db.pool())
            .await
            .unwrap_err();
        assert!(DbError::from(error).is_check_violation(), "{id}");
    }
    insert_category("cat-7", "x".repeat(64), Some("Ctrl+L"))
        .execute(db.pool())
        .await
        .expect("64 characters fit");

    let insert_entry = |volume: i64, accelerator: Option<&'static str>| {
        sqlx::query(
            "INSERT INTO soundboard_entries \
                (member_id, item_id, category_id, position, volume, accelerator, created_at) \
             VALUES ('member-0031', 'item-0031', 'cat-1', 0, ?, ?, ?)",
        )
        .bind(volume)
        .bind(accelerator)
        .bind(common::NOW_MS)
    };
    for volume in [-1, 201] {
        let error = insert_entry(volume, None)
            .execute(db.pool())
            .await
            .unwrap_err();
        assert!(DbError::from(error).is_check_violation(), "volume {volume}");
    }
    insert_entry(200, Some("Ctrl+S"))
        .execute(db.pool())
        .await
        .expect("200 % is the loudest volume");
    sqlx::query("DELETE FROM soundboard_entries")
        .execute(db.pool())
        .await
        .unwrap();
    let volume: i64 = sqlx::query_scalar(
        "INSERT INTO soundboard_entries (member_id, item_id, category_id, position, created_at) \
         VALUES ('member-0031', 'item-0031', 'cat-1', 0, 0) RETURNING volume",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(
        volume, 100,
        "a sound plays at its original level by default"
    );

    // The category goes, its sound stays unsorted; the item goes, its sound too.
    sqlx::query("DELETE FROM soundboard_categories WHERE id = 'cat-1'")
        .execute(db.pool())
        .await
        .unwrap();
    let category: Option<String> = sqlx::query_scalar(
        "SELECT category_id FROM soundboard_entries WHERE item_id = 'item-0031'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(category, None);
    sqlx::query("DELETE FROM media_board_items WHERE id = 'item-0031'")
        .execute(db.pool())
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM soundboard_entries")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(left, 0);

    let violations = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(db.pool())
        .await
        .unwrap();
    assert!(violations.is_empty(), "PRAGMA foreign_key_check non vide");
}

#[tokio::test]
async fn migration_0032_settles_the_sound_of_audios_and_images_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("livechat.db");

    // Base au schéma 0031 : un média de chaque sorte, prêt, et un audio en cours.
    let pool = pool_at_version(&dir, 31).await;
    for (id, kind, status) in [
        ("audio-0032", "AUDIO", "READY"),
        ("image-0032", "IMAGE", "READY"),
        ("video-0032", "VIDEO", "READY"),
        ("audio-en-cours-0032", "AUDIO", "PROCESSING"),
        ("audio-echec-0032", "AUDIO", "FAILED"),
    ] {
        sqlx::query(
            "INSERT INTO media_assets ( \
                id, source_hash, source_url, kind, mime, storage_path, size_bytes, status, \
                last_accessed_at, expires_at, created_at \
             ) VALUES (?1, ?1, 'https://example.test/x', ?2, 'application/octet-stream', \
                'media/x', 10, ?3, ?4, ?4, ?4)",
        )
        .bind(id)
        .bind(kind)
        .bind(status)
        .bind(common::NOW_MS)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;

    // Ouvre la même base avec les migrations embarquées : seule 0032 manque.
    let db = Db::open(&path, &DbConfig::default()).await.unwrap();
    for (id, expected) in [
        ("audio-0032", Some(1)),
        ("image-0032", Some(0)),
        // A video waits for the probe; a media not ready waits for its end.
        ("video-0032", None),
        ("audio-en-cours-0032", None),
        ("audio-echec-0032", None),
    ] {
        let has_audio: Option<i64> =
            sqlx::query_scalar("SELECT has_audio FROM media_assets WHERE id = ?")
                .bind(id)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(has_audio, expected, "{id}");
    }

    // The column only holds a verdict: 0, 1 or nothing.
    let refused = sqlx::query("UPDATE media_assets SET has_audio = 2 WHERE id = 'video-0032'")
        .execute(db.pool())
        .await;
    assert!(refused.is_err(), "CHECK (has_audio IN (0, 1))");
}
