# Volume des sons dans le micro : suivre la voix, dB, vu-mètre — plan d'implémentation

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** les sons de la soundboard arrivent dans le micro à un écart réglable de la voix
de l'utilisateur, apprise en fond (mode « Suivre ma voix »), ou à un gain fixe en dB (mode
« Fixe »), avec un vu-mètre voix / soundboard dans les paramètres.

**Architecture:** la partie pure (volume BS.1770, niveaux, politique de gain) vit dans
`lc-audio` et dans `soundboard/engine.rs` ; un fil de l'overlay lit la copie de la voix
que l'APO écrit dans la section partagée (comme la piste A1 de l'enregistreur) ; le moteur
publie le niveau de ce qu'il injecte ; la page lit les niveaux par une commande interrogée
toutes les 50 ms.

**Tech Stack:** Rust (lc-audio, lc-mic-ring, lc-win-audio, Tauri), JS de l'overlay
(`node:test`).

**Spec:** `docs/superpowers/specs/2026-12-08-soundboard-mic-meter-design.md`

## Global Constraints

- Volume des sons normalisés par le serveur : −18 LUFS intégrés (`MEDIA_AUDIO_LOUDNORM_I`).
- Gain d'injection borné à +12 dB (`lc_mic_ring::MAX_GAIN` = 4.0, `lc_audio::mixer::MAX_GAIN`).
- Mode « Suivre ma voix » : écart −20…+12 dB, défaut 0 dB ; voix inconnue → gain 0 dB.
- Mode « Fixe » : −40…+12 dB par pas de 1 dB, ou muet. Casque : −40…+6 dB ou muet.
- Voix : BS.1770 (filtre K, blocs 400 ms, pas 100 ms, porte −70 LUFS puis −10 LU), fenêtre
  des 180 dernières secondes de parole retenue, estimation publiée après 20 s de parole.
- Estimation enregistrée quand elle bouge d'au moins 0,5 dB, au plus une fois par minute,
  et à l'arrêt de l'overlay.
- Jamais d'audio de la voix gardé : seul le chiffre `voiceLufs`.
- Le micro n'est ouvert par l'overlay que pendant le test du vu-mètre (2 min au plus).
- Pas de compatibilité avec les anciens réglages au-delà d'une conversion à la lecture.
- Textes de la page en français, code et commentaires en anglais ; tests Rust et JS lancés
  dans Coder (`projet run`), jamais de bind `0.0.0.0` ni de fenêtre Windows dans un test.

## Review Focus

- Le son de la soundboard entendu par le micro (haut-parleurs, casque qui fuit) ne doit pas
  être appris comme la voix : les blocs pendant lesquels un son est audible sont ignorés
  (test dans la tâche 5).
- Premier démarrage, micro LiveChat absent ou personne au micro : gain 0 dB en mode voix,
  aucune erreur ; la page le dit (tâches 3 et 7).
- Ancien réglage `micVolume: 0` : il reste muet en mode « Fixe » après conversion (tâche 2).
- Vu-mètre et enregistreur de replay en même temps : les deux lecteurs de la copie de la
  voix reçoivent les mêmes échantillons (tâche 5).
- Une estimation qui oscille autour d'un seuil ne doit pas réécrire les réglages à chaque
  lecture (tâche 5, seuil 0,5 dB et limite d'une minute).

---

### Task 1: volume BS.1770 et niveaux (lc-audio)

**Files:**
- Create: `crates/lc-audio/src/loudness.rs`, `crates/lc-audio/src/levels.rs`
- Modify: `crates/lc-audio/src/lib.rs` (modules publics)
- Test: `crates/lc-audio/tests/loudness.rs`, proptest dans `crates/lc-audio/tests/properties.rs`

**Interfaces:**
- Produces:
  - `pub const SOUND_MIC_LUFS: f32` — volume, mesuré par ce module, d'un son normalisé
    tel que l'engine l'envoie au micro (épinglé par le test sur la fixture).
  - `pub struct KWeighting` ; `KWeighting::new(rate: u32) -> KWeighting` ;
    `fn process(&mut self, x: f32) -> f32` (coefficients BS.1770 recalculés pour `rate`,
    formules de libebur128).
  - `pub struct VoiceLoudness` ; `VoiceLoudness::new(rate: u32)` ;
    `fn push(&mut self, mono: &[f32], counted: bool)` (`counted == false` : le bloc est
    filtré mais n'entre pas dans la fenêtre) ; `fn estimate(&self) -> Option<f32>` ;
    `fn speech_seconds(&self) -> f32`.
  - `pub fn rms_dbfs(samples: &[f32]) -> Option<f32>` (`None` sous −90 dBFS ou vide).
  - `pub struct LevelCell` (un `AtomicU32`, `NaN` = aucun) ; `LevelCell::default()` ;
    `fn store(&self, dbfs: Option<f32>)` ; `fn load(&self) -> Option<f32>`.

- [ ] **Step 1: tests qui échouent**
  - `sine_1khz_at_minus_20_dbfs_peak_reads_minus_23_lufs` : amplitude 0.1, 48 kHz, 30 s →
    `estimate()` dans −23.0 ± 0.2.
  - `same_reading_at_44100_and_48000` : même sinus aux deux taux, écart < 0.1 LU.
  - `silence_gives_no_estimate` et `less_than_20_s_of_speech_gives_none` (19 s → `None`,
    21 s → `Some`).
  - `silences_between_phrases_do_not_lower_the_estimate` : 30 s de sinus haché par 50 %
    de silence = sinus continu ± 0.3 LU.
  - `uncounted_blocks_are_left_out` : 30 s à −23 comptées, puis 30 s 10 dB plus fortes
    poussées avec `counted = false` → toujours −23 ± 0.2.
  - `the_window_forgets_speech_older_than_180_s` : 200 s à −30 puis 200 s à −20 → −20 ± 0.3.
  - `normalized_fixture_reaches_the_mic_at_sound_mic_lufs` : décoder la fixture de
    `crates/lc-audio/tests/fixtures`, la passer par le même chemin que le micro (mix mono,
    `MicResampler` à 48 kHz), mesurer → `SOUND_MIC_LUFS` ± 0.5.
  - `rms_dbfs` : plein échelle carré → 0.0 ± 0.01 ; vide et silence → `None`.
  - propriété : `rms_dbfs(x · g) - rms_dbfs(x) == 20·log10(g)` ± 0.01 ; `LevelCell`
    rend ce qu'on lui donne, `None` compris.
- [ ] **Step 2:** `projet run "cargo nextest run -p lc-audio --offline"` → échec (modules absents).
- [ ] **Step 3:** implémenter ; la fenêtre garde les volumes moyens des blocs comptés
  retenus par la porte absolue (`VecDeque` de 1800 blocs au plus), porte relative au calcul.
- [ ] **Step 4:** même commande → vert.
- [ ] **Step 5:** commit `feat(audio): measure voice loudness and block levels`.

### Task 2: réglages en dB et modes (config + settings_set)

**Files:**
- Modify: `apps/lc-overlay/src/config.rs:249-320,1085-1115` et ses tests ;
  `apps/lc-overlay/src/settings.rs:707-790` et ses tests ; `apps/lc-overlay/dev/board-mock.js:204`

**Interfaces:**
- Produces, dans `config.rs` :
  - `pub enum MicLevelMode { Voice, Fixed }` (serde `"voice"` / `"fixed"`, défaut `Voice`).
  - Champs de `SoundboardSettings` (camelCase) : `mic_mode: MicLevelMode`,
    `mic_offset_db: i32` (−20…12, défaut 0), `mic_gain_db: Option<i32>` (−40…12, `None`
    muet, défaut `Some(0)`), `monitor_gain_db: Option<i32>` (−40…6, défaut `Some(0)`),
    `voice_lufs: Option<f32>` (−70…0, défaut `None`). `mic_volume` et `monitor_volume`
    disparaissent ; `Eq` est retiré des dérivés qui ne le supportent plus.
  - `pub fn percent_to_db(percent: u32) -> Option<i32>` (0 → `None`, sinon
    `round(20·log10(p/100))` borné à la plage du champ).
  - Constantes `MIN_GAIN_DB = -40`, `MAX_MIC_GAIN_DB = 12`, `MAX_MONITOR_GAIN_DB = 6`,
    `MIN_OFFSET_DB = -20`, `MAX_OFFSET_DB = 12`.

- [ ] **Step 1: tests qui échouent** (config.rs / settings.rs) :
  - défauts : mode voix, écart 0, gains `Some(0)`, voix `None`.
  - `old_percent_settings_are_converted_once` : `{"micVolume":200,"monitorVolume":50}`
    → `mic_gain_db == Some(6)`, `monitor_gain_db == Some(-6)` ; `{"micVolume":0}` →
    `None` ; le fichier réécrit ne contient plus `micVolume`.
  - champs hors bornes ou de mauvais type → défaut et avertissement `soundboard.<champ>`.
  - `settings_set` : `micMode`, `micOffsetDb`, `micGainDb` (`null` = muet), `monitorGainDb`
    acceptés dans leurs bornes ; 13, −41, 2.5 refusés avec le nom du champ ; `voiceLufs`
    refusé (seul le fil de la voix l'écrit).
- [ ] **Step 2:** `projet run "cargo nextest run -p lc-overlay --offline -E 'test(/config|settings/)'"` → échec.
- [ ] **Step 3:** implémenter ; garder le style de lecture champ par champ de `config.rs`.
- [ ] **Step 4:** même commande → vert.
- [ ] **Step 5:** commit `feat(overlay): store soundboard volumes in dB with a voice mode`.

### Task 3: politique de gain (engine.rs)

**Files:**
- Modify: `apps/lc-overlay/src/soundboard/engine.rs:50-80` et ses tests (`~897-915`)

**Interfaces:**
- Consumes: champs de la tâche 2, `SOUND_MIC_LUFS` (tâche 1).
- Produces: `pub fn mic_gain_db(settings: &SoundboardSettings) -> Option<f32>`
  (`None` = muet) ; `pub fn db_to_gain(db: Option<f32>) -> f32` ;
  `EngineConfig::from_settings` utilise les deux pour `mic_gain` et `monitor_gain`.

- [ ] **Step 1: tests qui échouent** :
  - `voice_mode_without_voice_is_0_db` ; `voice_mode_follows_the_voice` :
    voix −24, écart 0 → `-24 - SOUND_MIC_LUFS` ; écart +6 → +6 de plus.
  - `voice_mode_is_capped_at_12_db` (voix −5, écart +12 → 12.0).
  - `fixed_mode_ignores_the_voice` (voix −40, gain fixe −6 → −6) ; fixe muet → gain 0.0.
  - `db_to_gain(Some(0.0)) == 1.0`, `Some(12.0)` ≈ 3.981, `None` → 0.0.
- [ ] **Step 2:** `projet run "cargo nextest run -p lc-overlay --offline -E 'test(/engine/)'"` → échec.
- [ ] **Step 3:** implémenter ; supprimer `gain_of`.
- [ ] **Step 4:** même commande → vert.
- [ ] **Step 5:** commit `feat(overlay): derive the microphone gain from the voice or a fixed dB`.

### Task 4: niveau de ce que le moteur injecte

**Files:**
- Modify: `crates/lc-audio/src/engine.rs` (`Core`, `tick`) ; `apps/lc-overlay/src/soundboard/engine.rs`
  (garder l'`Arc<LevelCell>`) ; `apps/lc-overlay/src/soundboard/mod.rs` (l'exposer dans
  `SoundboardState`, avec `is_audible() -> bool`)
- Test: `crates/lc-audio/tests/engine.rs` (ou le fichier de tests du `Core` existant)

**Interfaces:**
- Consumes: `LevelCell`, `rms_dbfs` (tâche 1).
- Produces: `Core::sound_level(&self) -> Arc<LevelCell>` (rms du bloc mixé du tick × gain
  micro, `None` hors son) ; `SoundboardState::sound_level() -> Arc<LevelCell>` ;
  `SoundboardState::is_audible() -> bool` (un son audible dans le micro, traîne comprise).

- [ ] **Step 1: tests qui échouent** : un clip constant à 0.5 avec `mic_gain` 2.0 → niveau
  ≈ 0 dBFS pendant le son ; après la fin et la traîne → `None` ; `mic_gain` 0.0 → `None`.
- [ ] **Step 2:** `projet run "cargo nextest run -p lc-audio --offline"` → échec.
- [ ] **Step 3:** implémenter (calcul sur `self.mixed`, aucune allocation dans `tick` :
  le test `no_alloc` existant doit rester vert).
- [ ] **Step 4:** `projet run "cargo nextest run -p lc-audio -p lc-mic-ring --offline"` → vert.
- [ ] **Step 5:** commit `feat(audio): publish the level of the sounds sent to the microphone`.

### Task 5: le fil qui apprend la voix

**Files:**
- Create: `apps/lc-overlay/src/soundboard/voice.rs` (pur + fil `cfg(windows)`)
- Modify: `apps/lc-overlay/src/soundboard/mod.rs` (démarrage dans `init`, arrêt avec le moteur)

**Interfaces:**
- Consumes: `VoiceLoudness`, `LevelCell`, `rms_dbfs` (1) ; `SoundboardState::is_audible` (4) ;
  `lc_win_audio::link::MicLink`, `lc_mic_ring::read_tap` ; enregistrement des réglages
  comme le fait `settings_set` (même verrou, même sauvegarde, puis `Command::Configure`).
- Produces:
  - `pub struct VoiceTracker` (pur) : `fn read(&mut self, samples: &[f32], rate: u32, lost: u64, audible: bool, now_ms: u64)` ;
    `fn level(&self) -> Option<f32>` (rms des 100 dernières ms) ;
    `fn to_save(&mut self, saved: Option<f32>, now_ms: u64) -> Option<f32>` (estimation
    à enregistrer : écart ≥ 0.5 dB et 60 s depuis la dernière, ou `force` à l'arrêt via
    `fn final_save(&self, saved: Option<f32>) -> Option<f32>`).
  - `SoundboardState::voice_level() -> Arc<LevelCell>`.
  - Le fil : `MicLink::open` réessayé toutes les 2 s, lecture toutes les 100 ms,
    `tap.rate` nouveau ou `lost > 0` → nouveau `VoiceLoudness` pour le filtre mais fenêtre
    gardée (implémenter `VoiceLoudness::set_rate`).

- [ ] **Step 1: tests qui échouent** (dans `voice.rs`) :
  - `sound_audible_blocks_are_not_learned` : 30 s de voix −30 puis 30 s à −10 avec
    `audible = true` → estimation −30 ± 0.3.
  - `first_estimate_is_saved_then_only_on_a_half_db_change_after_a_minute`.
  - `an_estimate_hovering_around_the_threshold_is_saved_once_a_minute_at_most`.
  - `final_save_writes_the_last_estimate_when_it_differs`.
  - `a_rate_change_keeps_what_was_learned`.
  - `two_readers_of_the_tap_get_the_same_samples` (sur une section `Local\` de test,
    comme `crates/lc-mic-ring/tests`) : un lecteur « enregistreur » et un lecteur « voix ».
- [ ] **Step 2:** `projet run "cargo nextest run -p lc-overlay --offline -E 'test(/voice/)'"` → échec.
- [ ] **Step 3:** implémenter.
- [ ] **Step 4:** même commande → vert.
- [ ] **Step 5:** commit `feat(overlay): learn the voice loudness from the microphone tap`.

### Task 6: commandes du vu-mètre et ouverture du micro

**Files:**
- Create: `crates/lc-win-audio/src/capture.rs` (capture WASAPI partagée qui jette ce qu'elle lit)
- Create: `apps/lc-overlay/src/soundboard/meter.rs`
- Modify: `crates/lc-win-audio/src/lib.rs`, `apps/lc-overlay/src/commands.rs` (3 commandes
  près de `soundboard_outputs_get`), enregistrement des commandes et permissions du board
  (comme les autres `soundboard_*`)

**Interfaces:**
- Consumes: `voice_level`, `sound_level` (4, 5), `mic_gain_db` (3), `MicSetupView.endpoint`
  (`soundboard/mic_setup.rs:68`).
- Produces:
  - `lc_win_audio::capture::CaptureStream::open(endpoint_id: &str) -> Result<CaptureStream, String>` ;
    `fn drain(&mut self)` ; fermé au `Drop`.
  - `pub struct MeterSession` (pur) : `fn start(now_ms: u64)`, `fn expired(&self, now_ms: u64) -> bool`
    (120 000 ms), `fn stop(&mut self)`.
  - `soundboard_meter_start() -> MeterStart { voice: "ok" | "apo_missing" | "mic_failed" }`
    (ouvre `CaptureStream` sur l'endpoint de l'APO, un fil le vide toutes les 20 ms jusqu'à
    l'arrêt ou l'expiration) ; `soundboard_meter_stop()` ;
    `soundboard_levels_get() -> Levels { running: bool, voiceDb: Option<f32>, soundDb: Option<f32>, voiceLufs: Option<f32>, micGainDb: Option<f32> }`
    (`micGainDb` = gain appliqué, `None` = muet).

- [ ] **Step 1: tests qui échouent** : `MeterSession` (expire à 120 s, pas avant ; arrêt
  idempotent) ; `Levels` sérialisé en camelCase avec `null` ; les trois commandes
  enregistrées et ouvertes au board seulement (même test de câblage que les autres
  `soundboard_*`).
- [ ] **Step 2:** `projet run "cargo nextest run -p lc-overlay --offline -E 'test(/meter|commands/)'"` → échec.
- [ ] **Step 3:** implémenter ; `CaptureStream` sous `cfg(windows)`, sans test automatique
  qui ouvre le vrai micro (matrice manuelle, tâche 8).
- [ ] **Step 4:** même commande → vert ; `cargo clippy -p lc-win-audio --target x86_64-pc-windows-gnu`
  si la cible est dans l'image Coder, sinon clippy sur le PC (code `cfg(windows)`).
- [ ] **Step 5:** commit `feat(overlay): add the soundboard level meter commands`.

### Task 7: la section Soundboard de la page

**Files:**
- Modify: `apps/lc-overlay/web/app/core/sound-engine.js`, `apps/lc-overlay/web/app/views/sound-engine-settings.js`,
  styles de la page des paramètres (barres)
- Create: `apps/lc-overlay/web/app/core/level-meter.js` (balistique, pur)
- Test: `apps/lc-overlay/dev/tests/sound-engine-settings.test.mjs`, `apps/lc-overlay/dev/tests/level-meter.test.mjs`

**Interfaces:**
- Consumes: champs de la tâche 2, commandes de la tâche 6, `soundboard_play` et la liste
  des sons du store (`views/soundboard-store.js`).
- Produces, dans `sound-engine.js` : `MIC_GAIN_RANGE = { min: -40, max: 12 }`,
  `MONITOR_GAIN_RANGE = { min: -40, max: 6 }`, `OFFSET_RANGE = { min: -20, max: 12 }` ;
  `gainToSlider(db, range) -> int` (muet → 0, `min` → 1) ; `sliderToGain(position, range) -> int | null` ;
  `dbLabel(db) -> string` (`'muet'`, `'0 dB'`, `'+6 dB'`, `'−12 dB'` avec le vrai signe moins) ;
  `voiceStatus({ micMode, voiceLufs, micGainDb, apoInstalled }) -> string`.
  Dans `level-meter.js` : `step(state, inputDb, dtMs) -> { level, peak, peakAgeMs }`
  (montée immédiate, descente 20 dB/s, crête retenue 1000 ms, plancher −60).

- [ ] **Step 1: tests qui échouent** :
  - curseurs : aller-retour `sliderToGain(gainToSlider(d)) === d` pour chaque dB de la plage,
    muet ↔ 0, bornes ; `engineSettings` lit les nouveaux champs, défauts sinon.
  - `dbLabel` : `null`, 0, 6, −12.
  - `voiceStatus` : voix inconnue → « Ta voix n'a pas encore été entendue : parle dans une
    application (Discord…) ou lance le test » ; connue → « Ta voix : −24 LUFS (apprise en
    parlant) → gain appliqué −6 dB » ; APO absent → renvoi vers « Micro (soundboard) ».
  - balistique : montée immédiate, −20 dB après 1 s sans entrée, crête tenue 1 s puis lâchée.
  - rendu : mode voix montre l'écart, mode fixe le gain ; « Tester mes niveaux » appelle
    `soundboard_meter_start` puis interroge `soundboard_levels_get` ; quitter la page appelle
    `soundboard_meter_stop`.
- [ ] **Step 2:** `projet run "node --test apps/lc-overlay/dev/tests/*.test.mjs"` → échec.
- [ ] **Step 3:** implémenter ; sauvegarde par `save(field, value)` existant, le mode
  révèle ses lignes (`REVEALS_ROWS`).
- [ ] **Step 4:** même commande → vert.
- [ ] **Step 5:** commit `feat(overlay): show soundboard volumes in dB with a live level meter`.

### Task 8: documentation, vérification complète, essai réel

**Files:**
- Modify: `docs/rust/soundboard-engine.md` (gain, modes, voix apprise, vu-mètre),
  `docs/rust/soundboard-mic.md` (matrice manuelle)

- [ ] **Step 1:** documenter, avec la matrice manuelle : Discord en vocal, parler une
  minute → estimation affichée et gain suivi ; baisser le micro dans Windows → le gain suit ;
  mode fixe inchangé ; test du vu-mètre sans application sur le micro ; enregistreur actif
  pendant le test (A1 et A2 présents).
- [ ] **Step 2:** `projet run "cargo xtask verify --offline"` (dont mutation du diff) → vert ;
  chaque mutant survivant tué ou justifié.
- [ ] **Step 3:** sabotages : casser la porte −70 LUFS, l'exclusion des blocs audibles, la
  borne +12 dB, la conversion de `micVolume: 0` ; voir le test associé échouer ; annuler.
- [ ] **Step 4:** construire l'overlay sur le PC (code `cfg(windows)`), dérouler la matrice
  manuelle, captures avant/après de la section.
- [ ] **Step 5:** commit `docs(soundboard): describe the voice-following microphone gain`.
