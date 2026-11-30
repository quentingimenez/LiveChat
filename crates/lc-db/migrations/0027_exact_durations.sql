-- Chantier « durées exactes » : la seconde reste l'unité d'affichage et de
-- compatibilité, les centièmes de seconde deviennent l'unité de lecture.
-- `media_assets.duration_cs` = durée exacte du fichier servi ;
-- `playback_jobs.duration_cs` = durée réellement jouée (planifiée puis réelle).
ALTER TABLE media_assets ADD COLUMN duration_cs INTEGER
    CHECK (duration_cs IS NULL OR duration_cs > 0);

ALTER TABLE playback_jobs ADD COLUMN duration_cs INTEGER
    CHECK (duration_cs IS NULL OR duration_cs > 0);
