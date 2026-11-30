## Problème

Le délai entre l'envoi d'un lien et l'affichage sur l'overlay est opaque : aucune durée par étape n'est journalisée, et le téléchargement est strictement séquentiel (une seule connexion HTTP, et `yt-dlp` limité à un fragment à la fois).

## Correctif

**Observabilité** — journaux `INFO` par étape, sans URL de média (hashes seulement) :

- `ingestion : source résolue` (`resolve_ms`) ;
- `ingestion : média prêt` (`wait_ms`, `download_ms`, `download_bytes`, `normalize_ms`, `total_ms`) ;
- `normalisation : média analysé` (`probe_ms`) et `normalisation : média prêt` (`probe_ms`, `encode_ms`, `total_ms`) ;
- `ingestion : asset média prêt` / `ingestion : asset média servi depuis le cache` (`cache`, `resolve_ms`, `pipeline_ms`, `total_ms`, `size_bytes`) ;
- `ingestion : requête traitée` (`ingestion_id`, `target`, `elapsed_ms`) de bout en bout, après l'écriture du board ou du job ;
- `téléchargement : segments parallèles` (`segments`, `bytes`) et repli séquentiel en `DEBUG`.

**Téléchargement direct par segments `Range`** (`MEDIA_HTTP_PARALLEL_CONNECTIONS`, défaut `1` = comportement historique) : si la réponse annonce `Accept-Ranges: bytes` avec un `Content-Length` connu, ≥ 4 Mio et sous le plafond `max_size_bytes`, le fichier est récupéré en segments contigus de ≥ 1 Mio (partiels écrits par un `JoinSet`, puis concaténation ordonnée, taille vérifiée), et tout échec sauf `FileTooLarge` retombe sur le flux séquentiel de la réponse initiale, sans seconde requête.

**`YTDLP_CONCURRENT_FRAGMENTS`** (défaut `1`) est enfin transmis à `yt-dlp` au-delà de 1.

Les deux défauts restent à `1` volontairement : les mesures sur une ligne rapide (≈ 100 Mo/s par connexion, CDN YouTube proche) ne montrent aucun gain, et l'activité concurrente peut déclencher des limitations côté source (HTTP 429, throttling). Les variables restent disponibles pour les lignes plafonnées par connexion.

**Docs** : tableau de configuration de `lc-media.md`, table d'environnement de `server-core.md`, et nouvelle section « Observabilité de la latence » dans `server-ingest.md`.

## Tests

Ajoutés :

- `crates/lc-media/src/download.rs` : `plans_contiguous_ranges_covering_the_whole_file` (segments contigus couvrant exactement le fichier, bornes, nombre), `keeps_the_sequential_stream_for_small_files_and_one_connection` (seuils 4 Mio / 1 connexion), `reads_range_support_and_length_from_response_headers` (`Accept-Ranges` insensible à la casse, `Content-Length` invalide), `keeps_the_sequential_stream_above_the_size_cap` (plafond `max_size_bytes`).
- `crates/lc-media/src/transcode.rs` : `normalization_logs_the_stage_timings` (capture du journal `fmt` ; préchauffage + `rebuild_interest_cache` car `tracing` met en cache l'intérêt d'un callsite entre tests parallèles).
- `apps/lc-server/src/media/service.rs` : `cache_hit_logs_the_serving_timings`.
- `crates/lc-media/src/config.rs`, `apps/lc-server/src/config.rs`, `apps/lc-server/src/media/settings.rs` : défauts, overrides et minimums de `MEDIA_HTTP_PARALLEL_CONNECTIONS` et `YTDLP_CONCURRENT_FRAGMENTS`.
- `crates/lc-media/tests/network.rs` : `downloads_a_multi_segment_file_when_the_server_supports_ranges` (`#[ignore]`, service externe).

Autres tests existants vérifiant la non-régression : téléchargement séquentiel, `long_media` (1 h+), `settings` du serveur.

Vérifications :

- `cargo fmt --all -- --check` → 0
- `cargo clippy --workspace --all-targets --offline -- -D warnings` → 0
- `cargo test -p lc-media --offline --lib` → 379 passed, 0 failed, 5 ignorés
- `cargo test -p lc-server --offline --lib` → 859 passed, 0 failed, 13 ignorés
- test réseau `#[ignore]` lancé à la main contre un MP4 de 5 Mo annonçant `Range` : vert en 0,31 s (4 segments, fichier complet, `ftyp` à l'offset 4, log « segments parallèles » présent).

Les tests `#[ignore]` de `network.rs` ne sont pas lancés par la CI (comme les autres du fichier) : le test réseau a donc été exécuté ici à la main et est mentionné comme tel. En retirant les deux logs d'instrumentation, les deux tests de capture échouent (exit 101) : ils ne passent pas à vide.
