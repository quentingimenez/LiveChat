-- Migration 0031 — personal soundboard of each member.
--
-- A member keeps one soundboard: sounds picked from their guild's board, that
-- their overlay plays locally into their microphone and headset (never
-- through the guild queue). It is stored here so it follows the member on
-- every device, like favorites.
--
--   * `soundboard_categories`: the member's categories, in their order, each
--     with an optional global shortcut that plays one of its sounds at random;
--   * `soundboard_entries`: the board items picked, with their category (NULL
--     when unsorted or when the category is deleted), their order, their
--     volume in percent of the original level (0..200) and an optional global
--     shortcut.
--
-- A member's sounds and categories go with the member, and a sound goes with
-- its board item.
--
-- A shortcut is the overlay's accelerator text. It is compared without ASCII
-- case (`COLLATE NOCASE`) and is unique per member across both tables: each
-- partial unique index guards its own table, the repository checks the other
-- one inside the same write transaction.

CREATE TABLE soundboard_categories (
    id                 TEXT    PRIMARY KEY,
    member_id          TEXT    NOT NULL REFERENCES guild_members (id) ON DELETE CASCADE,
    name               TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
    position           INTEGER NOT NULL,
    random_accelerator TEXT    COLLATE NOCASE
        CHECK (random_accelerator IS NULL OR length(random_accelerator) BETWEEN 1 AND 64),
    created_at         INTEGER NOT NULL,
    UNIQUE (member_id, name)
) STRICT;

CREATE UNIQUE INDEX idx_soundboard_categories_accelerator
    ON soundboard_categories (member_id, random_accelerator)
    WHERE random_accelerator IS NOT NULL;

CREATE TABLE soundboard_entries (
    member_id   TEXT    NOT NULL REFERENCES guild_members (id) ON DELETE CASCADE,
    item_id     TEXT    NOT NULL REFERENCES media_board_items (id) ON DELETE CASCADE,
    category_id TEXT    REFERENCES soundboard_categories (id) ON DELETE SET NULL,
    position    INTEGER NOT NULL,
    volume      INTEGER NOT NULL DEFAULT 100 CHECK (volume BETWEEN 0 AND 200),
    accelerator TEXT    COLLATE NOCASE
        CHECK (accelerator IS NULL OR length(accelerator) BETWEEN 1 AND 64),
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (member_id, item_id)
) STRICT;

CREATE UNIQUE INDEX idx_soundboard_entries_accelerator
    ON soundboard_entries (member_id, accelerator)
    WHERE accelerator IS NOT NULL;

-- Deleting a board item or a category looks its sounds up by these columns.
CREATE INDEX idx_soundboard_entries_item ON soundboard_entries (item_id);
CREATE INDEX idx_soundboard_entries_category ON soundboard_entries (category_id);
