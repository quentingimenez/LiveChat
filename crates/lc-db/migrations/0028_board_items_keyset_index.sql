-- Migration 0028 — index keyset de la liste du board média.
--
-- La liste pagine désormais par (created_at DESC, id ASC) : l'index composite
-- (guild_id, created_at DESC, id) couvre le filtre de guilde, l'ordre et le
-- curseur. L'ancien index (guild_id, created_at) ne servait qu'à cette liste.
DROP INDEX idx_media_board_items_guild_created;

CREATE INDEX idx_media_board_items_guild_created_id
    ON media_board_items (guild_id, created_at DESC, id);
