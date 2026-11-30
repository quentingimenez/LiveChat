-- Offset de départ choisi pour un média du board, en centièmes de seconde.
-- NULL = lecture depuis le début ; 0 est une valeur valide (début explicite).
-- Le média n'est pas découpé : l'offset ne s'applique qu'à l'envoi sur les overlays.
ALTER TABLE media_board_items ADD COLUMN start_offset_cs INTEGER
    CHECK (start_offset_cs IS NULL OR start_offset_cs >= 0);
