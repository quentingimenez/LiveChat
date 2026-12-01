-- Migration 0028 — live streams (TikTok, YouTube, Twitch).
--
-- A live is a media asset of kind `LIVE`: no stored file (`storage_path` is
-- empty, `size_bytes` 0) and no length, the server relays the stream while it
-- lasts. Two columns keep what the last check of the platform said:
--   * `live_status`: `ONLINE` or `OFFLINE` (NULL for every other kind);
--   * `live_checked_at`: when that check ran (ms epoch).
--
-- SQLite cannot alter a CHECK constraint, and rebuilding `media_assets` is not
-- possible here: sqlx runs every SQLite migration inside one transaction,
-- where `PRAGMA foreign_keys = OFF` is a no-op, so dropping the table would
-- cascade into `media_board_items` and renaming it would repoint every
-- foreign key at the old copy. The `kind` CHECK is therefore relaxed in place
-- with the procedure SQLite documents for loosening a constraint
-- (lang_altertable.html, "simpler procedure"): no row moves, every stored
-- value already satisfies the wider set.
--
-- 1. The columns are added first, while the stored definition still matches
--    the parsed schema (ADD COLUMN edits the stored text at a parsed offset).

ALTER TABLE media_assets ADD COLUMN live_status TEXT
    CHECK (live_status IS NULL OR live_status IN ('ONLINE', 'OFFLINE'));

ALTER TABLE media_assets ADD COLUMN live_checked_at INTEGER;

-- 2. The stored definition gains `'LIVE'`, then this connection reloads it.

PRAGMA writable_schema = ON;

UPDATE sqlite_schema
   SET sql = replace(
       sql,
       'CHECK (kind IN (''IMAGE'', ''AUDIO'', ''VIDEO''))',
       'CHECK (kind IN (''IMAGE'', ''AUDIO'', ''VIDEO'', ''LIVE''))'
   )
 WHERE type = 'table' AND name = 'media_assets';

PRAGMA writable_schema = RESET;

-- 3. Guard: if the stored text did not contain the expected constraint, the
--    replace was a no-op and the migration must fail (and roll back) rather
--    than be recorded as applied.

CREATE TEMP TABLE migration_0028_guard (applied INTEGER NOT NULL CHECK (applied = 1));

INSERT INTO migration_0028_guard (applied)
SELECT COUNT(*) FROM sqlite_schema
 WHERE type = 'table' AND name = 'media_assets'
   AND sql LIKE '%CHECK (kind IN (''IMAGE'', ''AUDIO'', ''VIDEO'', ''LIVE''))%';

DROP TABLE migration_0028_guard;

-- 4. A regular schema change bumps the schema cookie, so every other open
--    connection reloads the relaxed definition before its next statement.
--    The index also serves the lookups of the lives to relay or refresh.

CREATE INDEX idx_media_assets_kind ON media_assets (kind);
