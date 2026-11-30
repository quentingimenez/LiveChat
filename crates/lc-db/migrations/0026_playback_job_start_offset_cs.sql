-- Offset de départ précis (centièmes de seconde) porté par un job.
-- NULL = pas de précision supplémentaire ; `resume_offset_sec` reste l'offset
-- de scheduling en secondes entières. Les médias ne sont jamais découpés.
ALTER TABLE playback_jobs ADD COLUMN start_offset_cs INTEGER
    CHECK (start_offset_cs IS NULL OR start_offset_cs >= 0);
