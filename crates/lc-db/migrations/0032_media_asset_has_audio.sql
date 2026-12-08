-- Migration 0032 — whether a media has a sound to play.
--
-- A member's soundboard offers every board media that has a sound (docs/rust/
-- server-overlay.md §7.7). The kind alone does not tell: a video may carry no
-- audio track (a GIF converted to MP4, a screen capture). The pipeline now
-- records it when a media becomes READY.
--
--   * 1: the file has a sound (every audio, a video with an audio track);
--   * 0: it has none (every image, a silent video);
--   * NULL: not known yet: a media still being processed, a live (no file),
--     or a video stored before this migration, which the server probes once
--     at startup (`media::backfill`).
--
-- An audio always has a sound and an image never does, so those READY rows are
-- settled here; only the videos wait for the probe.

ALTER TABLE media_assets ADD COLUMN has_audio INTEGER
    CHECK (has_audio IS NULL OR has_audio IN (0, 1));

UPDATE media_assets SET has_audio = 1 WHERE kind = 'AUDIO' AND status = 'READY';
UPDATE media_assets SET has_audio = 0 WHERE kind = 'IMAGE' AND status = 'READY';
