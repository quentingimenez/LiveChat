-- Migration 0030 — black borders of a video, hidden by the players.
--
-- Many videos (TikToks above all) carry black bands around their picture. The
-- server finds them with ffmpeg's `cropdetect` and the players cut them off at
-- display: the file itself is never cropped, so a copied stream stays copied.
--
-- Each column is a part of a side of the picture, in ten-thousandths:
-- `crop_top` and `crop_bottom` of its height, `crop_left` and `crop_right` of
-- its width. All four are NULL when nothing is hidden (every row written before
-- this migration, every image and sound).

ALTER TABLE media_assets ADD COLUMN crop_top INTEGER
    CHECK (crop_top IS NULL OR crop_top BETWEEN 0 AND 10000);

ALTER TABLE media_assets ADD COLUMN crop_right INTEGER
    CHECK (crop_right IS NULL OR crop_right BETWEEN 0 AND 10000);

ALTER TABLE media_assets ADD COLUMN crop_bottom INTEGER
    CHECK (crop_bottom IS NULL OR crop_bottom BETWEEN 0 AND 10000);

ALTER TABLE media_assets ADD COLUMN crop_left INTEGER
    CHECK (crop_left IS NULL OR crop_left BETWEEN 0 AND 10000);
