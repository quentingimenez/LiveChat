# Serveur — ingestion REST et service média persistant

> **Statut : Phase 3c + 5b livrée ; durcie par task-49 (COR-13/COR-15).**
> Owner : `http-core` (task-16 puis task-49).
> Périmètre : `apps/lc-server/src/http/ingest/**`, `apps/lc-server/src/media/**`,
> `apps/lc-server/src/http/overlay/{media,media_board}.rs` (unification board),
> `crates/lc-media/**` (sécurités pipeline) et ce document.

## 1. Objectif

Reproduire côté Rust les deux routes `/ingest` du serveur legacy
(`server/src/components/ingest/ingestRoutes.ts`) et le service de persistance
média associé :

- `POST /ingest/pair/consume` : appairage d'un client d'ingestion à partir d'un
  code `INVITE_READ_ONLY` produit par l'overlay ;
- `POST /ingest` : soumission d'une URL/média/texte → ingestion dans le cache
  média, création d'un `PlaybackJob` (ou ajout au board média) ;

avec les garanties associées :

- cycle `MediaAsset` `PROCESSING → READY` (ou `FAILED` avec code legacy),
  réutilisation par `source_hash`, TTL de cache ;
- budgets de stockage (cache LRU et board média épinglé) ;
- hook `on_ingested` pour déclencher la lecture en temps réel (Phase 4b/6b) ;
- arrêt propre : les processus `ffmpeg`/`yt-dlp` sont tués au drop
  (`kill_on_drop` dans `lc-media`), donc à l'abandon d'un handler au shutdown.

## 2. Architecture

```
apps/lc-server/src/
├── http/ingest/
│   ├── mod.rs      routeur /ingest + helpers de réponse JSON legacy
│   ├── body.rs     normalisation du corps JSON (règles stringUtils.ts)
│   ├── auth.rs     authentification Bearer → client d'ingestion actif
│   ├── pair.rs     POST /ingest/pair/consume
│   └── submit.rs   POST /ingest
└── media/
    ├── settings.rs  Config serveur → lc_media::MediaConfig
    ├── tokens.rs    génération/hash SHA-256 des tokens d'ingestion
    ├── errors.rs    MediaServiceError (média / base / indisponible)
    ├── hook.rs      trait IngestHook + registre global
    ├── assets.rs    cycle PROCESSING/READY/FAILED + réutilisation + TTL
    ├── quotas.rs    budgets cache (LRU) et board média
    ├── board.rs     ajout au board média (épinglage 100 ans)
    ├── display_duration.rs  durée des cartes tweet selon leur texte
    ├── jobs.rs      création du PlaybackJob (règles de durée legacy)
    └── service.rs   MediaService : pipeline lc-media + persistance
```

Le routeur est monté par `crate::app::router` (déjà présent avant la phase) :
`http::ingest::router()` renvoie un `Router<AppState>` et porte lui-même le
préfixe `/ingest` ; `app.rs` fait le merge puis `.with_state(state)`. Aucune
modification de `app.rs`, `lib.rs`, `http/mod.rs` ou `Cargo.toml` n'a été
nécessaire (dépendances déjà déclarées par le Lead).

### Flux d'une soumission

```
POST /ingest
  → auth::resolve          (401 unauthorized / 503 ingest_api_disabled)
  → NormalizedIngest       (validation/normalisation)
  → validate_ingest_source (garde SSRF/LFI, 422 synchrone)
  → texte seul : jobs::create_for_ingest → hook::notify_ingested → 201 {jobId}
  → média : MediaService::for_state, IngestionRegistry::start
      → 202 {accepted, ingestionId, guildId}
      → tâche de fond (task.rs), détachée de la connexion :
          → lien sans forceRefresh : ProgressiveRegistry::start (flux progressif)
              → job ou carte créé tout de suite sur l'asset PROCESSING
              → follow_stream : la fin du flux met l'asset READY (ou le retire)
          → sinon, ou flux impossible (ingestion complète) :
          → assets::find_reusable (cache hit par source_hash, touch TTL)
          → assets::begin_processing (ligne PROCESSING)
          → MediaPipeline::ingest_url (resolve → download → probe → transcode)
          → quotas::enforce_cache_budget (éviction LRU éventuelle)
          → assets::mark_ready | assets::mark_failed
          → board::add_to_board (saveToBoard) OU jobs::create_for_ingest
          → hook::notify_ingested (déclenchement lecture, Phase 4b)
          → IngestionRegistry::complete_* (lu par GET /ingest/ingestions/{id})
```

Un média n'est jamais traité dans la requête : une carte de commentaire TikTok
ou une longue vidéo prend souvent plus d'une minute, au-delà du délai d'un
Raccourci iOS. Quand le traitement restait dans la requête, la connexion
fermée par le client annulait le handler (ffmpeg compris), et rien n'était
joué.

Un lien (`url` ou `media`, `media` prioritaire) est joué pendant sa
conversion, comme un lien ajouté depuis la board de l'overlay : quand le flux
progressif peut démarrer, le job (ou la carte `saveToBoard`) est créé dès
l'en-tête du flux lu, sur l'asset `PROCESSING` qui porte déjà le type, la durée
et la taille. La fin du flux se poursuit hors de la tâche : elle met l'asset
`READY`, épingle la carte et vérifie alors le quota du board ; un flux en échec
passe l'asset `FAILED` et retire la carte qu'il avait créée. Un job qui ne peut
pas être écrit abandonne son flux (sauf si un autre ajout l'a rejoint). Une
source qui ne peut pas diffuser (pas de pipeline libre, direct, opener qui
refuse) retombe sur l'ingestion complète ; `forceRefresh` et `POST /ingest/file`
passent toujours par l'ingestion complète.

## 3. Contrats HTTP (parité legacy)

### `POST /ingest/pair/consume`

Corps : `{ "code": string, "deviceName"?: string }`.

| Cas | Statut | Corps |
| --- | --- | --- |
| corps JSON illisible | 400 | `{"error":"invalid_payload"}` (AUD-A2-009) |
| code absent/vide | 400 | `{"error":"invalid_payload"}` |
| base absente (DATABASE_URL vide) | 503 | `{"error":"ingest_api_disabled"}` |
| code inconnu/expiré/consommé/mal formé | 404 | `{"error":"pairing_code_invalid_or_expired"}` |
| code réservé à l'overlay (`INVITE_READ_ONLY`) | 403 | `{"error":"pairing_code_scope_mismatch"}` |
| succès | 200 | `{"apiBaseUrl","ingestApiToken","ingestClientId","guildId","deviceName","authorName","authorImage"}` |

Ordre : purge des codes expirés → lookup du code utilisable → refus si mode
`INVITE_READ_ONLY` → consommation atomique (usage unique) → révocation des
anciens clients de la même guilde portant le même libellé → création du client.
Cette révocation sert à un appareil qui se ré-appaire : l'app Android
(`Android - <modèle> - <id d'installation>`) et l'extension
(`Extension - <navigateur> - <id d'installation>`) se nomment avec un
identifiant propre à l'installation, donc un appareil ne remplace que son
propre appairage et jamais celui d'un autre appareil du même membre.
Le token en clair n'est renvoyé qu'une fois ; seul son SHA-256 est persisté.
`authorName`/`authorImage` de la réponse restent l'instantané d'appairage
(repli d'affichage) : l'auteur d'un job est relu à chaque envoi (cf.
« Auteur du job »).

`deviceName` est trimé puis tronqué à **200 caractères** (`MAX_DEVICE_NAME_CHARS`,
comme l'overlay depuis AUD-A2-012). Sans `deviceName`, le libellé est
`Extension - <authorName> - <6 premiers caractères de l'id du client>` : il est
unique, rien n'est donc révoqué.
La collision `token_hash` (improbable) est réessayée une fois avec un token
régénéré, puis remontée en erreur serveur — AUD-A2-010.

### Jeton iOS créé depuis l'overlay

`POST /overlay/ingest-client` (Bearer overlay, droit `extension.pair`) crée un
client `Raccourci iOS - <pseudo> - <6 premiers caractères de son id>` et renvoie
son jeton une seule fois. Chaque appel **ajoute** un client : aucun autre jeton
n'est révoqué, un membre peut donc configurer plusieurs iPhones.

La board crée le jeton avant qu'un iPhone le détienne. Tant qu'aucune requête
authentifiée ne l'a utilisé (`last_seen_at` vide), le client attend son premier
usage (`IngestClient::awaits_first_use`) :

- il n'est pas listé par `GET /overlay/devices` ;
- au bout de **7 jours** (`INGEST_CLIENT_FIRST_USE_EXPIRY_MS`) il est refusé
  avec `401 ingest_token_expired`, sans que ce refus compte comme un usage ;
- la purge de rétention du moteur de lecture le supprime alors de la base.

Dès sa première requête il devient un client comme les autres (liste des
appareils, expiration après 180 jours d'inactivité). Un client appairé par code
n'est jamais dans cet état : l'appareil qui a consommé le code détient déjà le
jeton.

### Code d'appairage émis depuis l'overlay

Une guilde sans Discord peut appairer une extension depuis l'overlay :
`POST /overlay/ingest-code` (Bearer overlay, droit `TriggerPlayback` ; un invité
reçoit `403 {"error":"forbidden"}` et un overlay sans membre
`409 {"error":"member_required"}`) crée un code `NORMAL` à usage unique dans
`pairing_codes`. Le nom du membre sert d'`author_name` ; son avatar n'est
recopié que s'il s'agit d'une URL `http(s)` (une image `data:` est trop
volumineuse pour la réponse d'appairage). Ces valeurs ne sont qu'un instantané
d'appairage : l'auteur d'un job relit le profil live du membre à chaque envoi
(cf. « Auteur du job » ci-dessous).

Réponse `200` : `{"code":"ABCD2345","expiresAt":"2026-11-10T12:10:00.000Z",
"apiBaseUrl":"https://api.exemple.tld"}`. Le code expire au bout de
**10 minutes** et se consomme inchangé avec `POST /ingest/pair/consume`
ci-dessus.

L'auteur persisté est préfixé `member:` dans `created_by_discord_user_id`
(colonne NOT NULL), ce qui distingue un code émis par un membre overlay d'un
code émis depuis Discord. Côté overlay, `POST /overlay/pair/consume` refuse un
tel code avec `403 {"error":"pairing_code_scope_mismatch"}` **sans le
consommer** : le code reste utilisable par l'extension.

### `POST /ingest`

Authentification **avant** toute validation de corps, comme le legacy.

| Cas | Statut | Corps |
| --- | --- | --- |
| corps JSON illisible | 400 | `{"error":"invalid_payload"}` (après l'auth, AUD-A2-009) |
| aucun client actif / base absente | 503 | `{"error":"ingest_api_disabled"}` |
| token absent, invalide ou révoqué | 401 | `{"error":"unauthorized"}` |
| token expiré (180 j sans activité) | 401 | `{"error":"ingest_token_expired"}` |
| `guildId` ≠ guilde du client | 403 | `{"error":"guild_mismatch"}` |
| `authorName`/`authorImage` fournis | 400 | `{"error":"invalid_payload","message":"authorName/authorImage are token-bound for ingest clients"}` |
| ni `url`/`media` ni `text` | 400 | `{"error":"invalid_payload"}` |
| `saveToBoard` sans `url`/`media` | 400 | `{"error":"invalid_payload","message":"saveToBoard requires a resolvable media source"}` |
| source refusée par la politique (SSRF, schéma) | 422 | `{"error":"media_ingestion_failed","code":<CODE>,"message":…}` |
| client avec 20 ingestions en cours | 429 | `{"error":"too_many_ingestions"}` |
| `url`/`media` accepté | 202 | `{"accepted":true,"ingestionId","guildId"}` |
| texte seul, job créé | 201 | `{"accepted":true,"jobId","guildId","hasMedia":false,"hasText":true}` |
| erreur interne (base) | 500 | `{"error":"internal_error"}` |

Champs acceptés : `guildId`, `url`, `media`, `text`, `showText`, `forceRefresh`,
`authorName`, `authorImage`, `durationSec`, `saveToBoard`. Conversions legacy
(`server/src/services/stringUtils.ts`) : chaînes trim non vides uniquement ;
`showText` n'accepte qu'un vrai booléen ; `forceRefresh`/`saveToBoard` tolèrent
`true`, `1`, `"1"`, `"true"`, `"yes"`, `"on"` ; `durationSec` doit être un
nombre fini > 0 (arrondi supérieur).

`media` est prioritaire sur `url` (comme `pickSource` legacy). L'offset de départ
porté par l'URL est extrait par `lc_discord::text::media_start_offset_cs`
(query puis fragment, clés `t`, `start`, `startTime`, `time_continue`, `time`,
formats `90`, `90s`, `1h2m3s`, `1:30`, `1:02.5`, tous hôtes). Pour YouTube, il
reste aussi encodé dans le texte du job par
`lc_discord::rich_payload::build_media_text_payload` ; l'offset explicite
(`start_offset_cs`) est prioritaire et conserve la durée pleine du média, le
dispatch retirant l'offset. `saveToBoard` écrit cet offset sur l'item de board
(audio/vidéo uniquement, un item existant n'est jamais écrasé) ; sans
`saveToBoard`, il est porté par le `PlaybackJob` de la lecture unique.
`saveToBoard` ne crée **pas** de `PlaybackJob` (retour anticipé du legacy).

**Auteur du job.** L'auteur n'est jamais choisi par le client : `/ingest` et
`/ingest/file` relisent à chaque envoi le membre qui possède le client
d'ingestion (celui du code d'appairage, `created_by_discord_user_id`) et
reprennent son profil **live** — `display_name` et `avatar`, y compris un avatar
`data:image/…;base64,` téléversé depuis « Mon profil ». Un profil modifié après
l'appairage apparaît donc dès l'envoi suivant. Le nom et l'avatar figés sur le
client à l'appairage (`ingest_clients.default_author_*`) ne servent que de repli
quand le membre n'a pas d'avatar, comme `play_once_author`/`trigger_author` pour
l'overlay ; `DEFAULT_INGEST_AUTHOR_NAME` s'applique si le nom est vide.

Un lien de partage de commentaire TikTok (URL vidéo avec `share_comment_id`, y
compris après redirection d'un lien court) produit une **carte vidéo** : la
carte du commentaire rendue par `lc_media::tiktok_comment` (avatar, texte,
images, likes, réponses) avec sous l'en-tête la vidéo TikTok, ou le diaporama
assemblé pour une publication photo/carrousel, et l'audio d'origine. Le titre
du média reprend le texte du commentaire. L'API tierce reste un point de
défaillance : si le commentaire n'est pas retrouvé ou si l'API limite/échoue, le
pipeline retombe sur la vidéo TikTok d'origine, sans échec d'ingestion ; si le
média lui-même est indisponible, la carte reste une image PNG statique.

### `GET /ingest/ingestions/{id}`

État d'un média accepté en `202` par `POST /ingest` ou `POST /ingest/file`,
avec le même jeton. L'entrée vit dans `IngestionRegistry` (mémoire, comme les
ingestions de la board) sous l'identifiant du client d'ingestion : un autre
jeton reçoit `404`, et une entrée terminée reste lisible une heure. Un
redémarrage du serveur perd les entrées (et les tâches en cours).

| Cas | Statut | Corps |
| --- | --- | --- |
| en cours | 200 | `{"ingestionId","status":"processing"}` |
| job de lecture créé | 200 | `{"ingestionId","status":"ready","created":false,"jobId"}` |
| ajouté au board | 200 | `{"ingestionId","status":"ready","created":bool,"itemId"}` |
| ingestion média en échec | 200 | `{"ingestionId","status":"failed","error":{"code":"media_ingestion_failed","message":…,"mediaCode":<CODE>}}` |
| service indisponible / erreur interne | 200 | `{"ingestionId","status":"failed","error":{"code":"ingest_unavailable" \| "internal_error"}}` |
| inconnue, expirée ou d'un autre client | 404 | `{"error":"ingestion_not_found"}` |
| token absent, invalide, expiré | 401 / 503 | comme `POST /ingest` |

`mediaCode` est le code stable du `422` synchrone (`PRIVATE_OR_AUTH_REQUIRED`,
`DOWNLOAD_TIMEOUT`…) : l'extension en tire sa phrase, sans afficher `message`.
Elle relit cette route toutes les 1,5 s jusqu'à la fin, dans son budget de
5 minutes ; au-delà, le média est annoncé « encore en préparation ». Les
ingestions terminées apparaissent aussi dans l'historique de la console
d'administration.

### `GET /ingest/whoami`

Vérifie un token seul, sans rien ingérer : c'est le contrôle à utiliser quand un
client (Raccourci iOS, app Android, extension) n'affiche pas le statut de `POST /ingest`.

| Cas | Statut | Corps |
| --- | --- | --- |
| token valide | 200 | `{"ok":true,"clientId":"<uuid>","label":"<libellé>","guildId":"<id>"}` |
| token absent, invalide ou révoqué | 401 | `{"error":"unauthorized"}` |
| token expiré (180 j sans activité) | 401 | `{"error":"ingest_token_expired"}` |
| aucun client actif / base absente | 503 | `{"error":"ingest_api_disabled"}` |
| erreur interne (base) | 500 | `{"error":"internal_error"}` |

Les statuts et codes sont **exactement** ceux de `POST /ingest` : le mapping
`auth::resolve` → réponse est commun (`auth::require_client`), donc un `401` ici
signifie le même `401` sur l'envoi. La route ne demande ni membre propriétaire ni
droit `extension.send`, ne télécharge rien et n'écrit aucun job ; elle rafraîchit
seulement le heartbeat `last_seen_at` du client, comme une ingestion (au plus une
écriture par minute, voir § 4). `label` et
`guildId` permettent de vérifier *quel* appairage un raccourci utilise.

### Timeout d'une requête `/ingest`

Les routes `/ingest` et `/ingest/*` **ne sont plus exemptées** du timeout HTTP :
elles reçoivent un budget propre, dérivé du média et jamais infini.

| Portée | Budget | Dépassement |
| --- | --- | --- |
| `/ingest`, `/ingest/*` (JSON, fichier, whoami) | `MEDIA_INGEST_TIMEOUT_MS` + `INGEST_TIMEOUT_GRACE` = 300 s par défaut | `504 {"error":"ingest_timeout","message":…}` |
| reste de l'API (admin, board, config, pairing, health) | `REQUEST_TIMEOUT` = 30 s | `408 {"error":"request_timeout"}` |
| `/ws`, `/overlay/media/`, `/overlay/media-board/media/`, `PUT .../uploads/<id>/parts` | aucun | — |

Depuis que les médias sont traités en tâche de fond, ce budget ne couvre plus
que la validation et, pour `/ingest/file`, la **lecture du corps** (les
extracteurs axum s'exécutent dans le futur du handler) : un client lent est
interrompu. Le pipeline de la tâche reste borné par `MEDIA_INGEST_TIMEOUT_MS`
(`DOWNLOAD_TIMEOUT` sur l'ingestion).

Chaque étape garde par ailleurs sa propre borne, indépendante de la requête :
résolution DNS du confinement 5 s (`lc_media::guard::DNS_TIMEOUT`), lien court
8 s (`SHORT_URL_RESOLVE_TIMEOUT`), téléchargement 180 s
(`MEDIA_DOWNLOAD_TIMEOUT_MS`), pipeline 240 s, notification du hook 5 s
(`media::hook::NOTIFY_TIMEOUT`, le job reste `PENDING` et sera joué au tick
suivant).

Un dépassement annule le handler avant le `202` : aucune ingestion n'est
enregistrée et aucun `PlaybackJob` n'est créé.

## 4. Authentification

- `Authorization: Bearer <token>` uniquement ; schéma insensible à la casse.
- Lookup par `SHA-256(token)` hexadécimal dans `ingest_clients.token_hash` ;
  les clients révoqués (`revoked_at`) sont exclus par le repository.
- `last_seen_at` mis à jour en best-effort : une erreur d'écriture ne refuse pas
  une requête authentifiée. Le premier usage est écrit tout de suite, puis au plus
  une écriture par minute et par client (`INGEST_CLIENT_TOUCH_INTERVAL_MS`) : la
  date stockée a moins d'une minute de retard, l'expiration à 180 jours aussi.
- `isIngestApiEnabled` legacy = existence d'au moins un client non révoqué :
  c'est ce qui distingue `503 ingest_api_disabled` de `401 unauthorized`.

**Écart assumé avec la formulation de la task** : `INGEST_API_TOKEN` n'est
**pas** accepté comme token d'ingestion. Le legacy ne l'utilise jamais pour
authentifier `/ingest` (grep exhaustif : uniquement `env.ts` + affichage UI
admin) ; la variable reste configurée pour parité, sans effet sur ces routes.

Pas de comparaison constant-time nécessaire ici : l'authentification se fait par
lookup de hash (le hash présenté est comparé par la base, pas en mémoire).

## 5. Service média (`src/media/`)

### Configuration

`settings::media_config(&Config)` traduit les champs `media_*` du serveur vers
`lc_media::MediaConfig` (mêmes variables d'environnement et défauts que legacy,
cf. `docs/rust/lc-media.md`). Aucune duplication de configuration : `lc-media`
reste la source de vérité pour les defaults, le bridge n'écrase que ce que le
serveur connaît. `lc-media` utilise des `std::time::Duration` (les conversions
sont saturantes).

### Pipeline partagé

`MediaService::new(config, db, clock)` est testable (pipeline propre).
`MediaService::for_state(&AppState)` est le chemin de **toutes** les routes média
depuis task-49 : le `MediaPipeline` (client HTTP + sémaphore de concurrence) est
construit une seule fois par processus (`OnceLock`), les appels suivants
réutilisent l'instance. La limite `MEDIA_MAX_CONCURRENT_INGESTIONS` est donc
globale au serveur, comme le legacy. Une base absente renvoie `Unavailable` →
`503 ingest_unavailable`.

Le board média (`POST /overlay/media-board/items` et
les envois `/overlay/media-board/uploads`) utilise la **même** `MediaService`
(AUD-V2-S-003) : cache `READY`/`source_hash`, sémaphore, budget cache,
échec (`fail`) et nettoyage `discard_partial_files` sont partagés. Ces deux
routes sont désormais **asynchrones** : elles valident la requête, enregistrent
l'ingestion, répondent `202 {ingestionId}` puis laissent une tâche `tokio::spawn`
détachée de la connexion HTTP exécuter le pipeline et l'insertion board. La fin
de tâche met à jour le registre et notifie le client (`media.ingestion`) ainsi
que la guilde (`board.changed`). Voir `docs/rust/server-overlay.md` §7.2.

### Observabilité de la latence

Le délai perçu entre l'envoi d'un lien et son affichage se lit dans les logs
`INFO`, du plus fin au plus global :

- `normalisation : média analysé` puis `normalisation : média prêt` (`lc-media`) :
  `probe_ms`, `encode_ms`, `total_ms` — ce que coûte réellement la sonde et
  l'encodage d'un média déjà téléchargé.
- `téléchargement : segments parallèles` (`lc-media`, `download_ranges`) :
  `segments`, `bytes` — le fichier a été récupéré en plusieurs `Range` puis
  concaténé ; un repli séquentiel n'écrit que `téléchargement : segments
  parallèles abandonnés, repli séquentiel` à `DEBUG`.
- `ingestion : média prêt` (`lc-media`, `MediaPipeline`) : `resolve_ms`,
  `wait_ms` (attente du sémaphore), `download_ms`, `download_bytes`,
  `normalize_ms`, `total_ms`.
- `ingestion : asset média prêt` ou `ingestion : asset média servi depuis le
  cache` (`MediaService::ingest`) : `cache` (`"miss"`/`"hit"`), `resolve_ms`,
  `pipeline_ms`, `total_ms`, `size_bytes` ; un échec du pipeline passe par
  `ingestion : téléchargement ou normalisation en échec` (`WARN`).
- `ingestion : requête traitée` (`run_ingestion`) : `ingestion_id`, `target`
  (`new_item`/`replace`/`play_once`), `elapsed_ms` — la latence de bout en bout,
  écriture du board ou du job et envoi des messages compris.

Le delta entre `total_ms` et `pipeline_ms` isole la résolution (short link,
cache) ; celui entre `total_ms` et la somme des étapes du pipeline borne la
normalisation et les écritures. Aucune URL de média n'apparaît dans ces lignes,
seulement des hashes de source.

### Confinement du stockage (fail-closed)

Au démarrage (`lib.rs`), `media::ensure_storage_root(&config.media_storage_dir)`
crée puis canonicalise `MEDIA_STORAGE_DIR` ; un chemin inutilisable (vide, fichier,
permissions) fait échouer le démarrage avec un contexte explicite. Le pipeline
refuse aussi de publier dans une racine non canonicalisable (`lc_media::storage::ensure_canonical`,
`DOWNLOAD_FAILED`). À la lecture, `resolve_media_file` applique le confinement
strict : si la racine ne peut plus être canonicalisée à chaud, l'accès est refusé
en `404 media_not_found_on_disk` (plus de service fail-open hors racine — AUD-A2-003/A4-014).

### Worker de purge (fichiers orphelins et assets périmés)

`media::purge::spawn_purge_worker(&AppState)` démarre un worker `tokio` (première
passe immédiate puis toutes les 10 min, `PURGE_INTERVAL`) si une base est
configurée. Chaque passe `purge_once(db, storage, now)` :

1. supprime les assets `FAILED` inactifs depuis plus de 1 h et `PROCESSING` depuis
   plus de 2 h (`STALE_PROCESSING_TTL`/`FAILED_TTL` legacy, AUD-A4-008) — jamais
   ceux épinglés par le board média ou référencés par un job `PENDING`/`PLAYING`,
   avec suppression du fichier associé ;
2. évince les assets `READY` expirés via `quotas::purge_candidates` puis
   `evict_source_hashes` (fichiers + lignes) ;
3. scanne `MediaStorage::list_variants` : supprime les fichiers de transit
   `.tmp-*` et les orphelins absents de la table `media_assets`, uniquement après
   une grâce de 1 h (`ORPHAN_GRACE`) et si le fichier n'est pas plus récent.

Ces opérations sont idempotentes et best-effort (un fichier déjà absent n'échoue
pas la passe).

### Cycle des assets

1. Cache hit : asset `READY`, non expiré, fichier présent sur disque
   (`tokio::fs::try_exists`) → expiration repoussée à `max(expiration, now+TTL)`
   puis retour immédiat (pas de réseau, pas de pipeline) sauf `forceRefresh=true`.
   Un direct n'a pas de fichier : il n'est jamais un cache hit, son lien est
   sondé à chaque ingestion.
2. Cache miss : `begin_processing` crée ou réarme la ligne par `source_hash`
   (`PROCESSING`, expiration TTL cache) avant le téléchargement. Exception : une
   ligne encore lisible (`READY`, non expirée, fichier présent, donc un
   `forceRefresh`) reste `READY` et continue d'être servie pendant la conversion ;
   elle est touchée comme un cache hit (`find_reusable`), pour être évincée en
   dernier et ne pas expirer pendant la conversion.
3. Succès : la conversion est écrite sous un nom à part
   (`unpublished-<seq>-<hash>.<ext>`), sous le verrou du média converti, que la
   `StagedMedia` garde jusqu'à la fin. Quand la ligne porte une autre empreinte
   (lien court non suivi), son verrou est pris aussi (`StagedMedia::lock_row`) :
   deux verrous se prennent toujours dans l'ordre de leurs empreintes, pour que
   deux ingestions ne s'attendent jamais l'une l'autre. Le budget cache est
   vérifié, un seul à la fois (le fichier remplacé n'y compte pas ; un média
   dont le verrou est tenu n'est jamais évincé), puis le fichier prend son nom
   publié (`<hash>.<ext>`, remplacement atomique), `mark_ready` persiste
   kind/MIME/durée/dimensions/orientation/chemin/taille et pousse `expires_at` à
   `now+TTL`, et les autres variantes de la source sont supprimées. Une ligne
   supprimée pendant la conversion (purge d'un admin) est recréée : aucun
   fichier publié ne reste sans ligne.
4. Échec : rien n'est publié et le fichier à part est supprimé. Seule une
   écriture en base qui échoue après la publication laisse le nouveau fichier
   publié : la ligne garde alors ses anciennes métadonnées jusqu'à la
   prochaine ingestion du média. Une ligne `PROCESSING` passe `FAILED`
   (`mark_failed` écrit `"[CODE] message"`, tronqué à 500 caractères, format
   legacy `[DOWNLOAD_FAILED] …`, et fixe `expires_at = now + 1 h`) et perd ses
   fichiers. Une ligne restée `READY` par un `forceRefresh` ne change pas :
   l'ancien média reste servi dans toutes les guildes. `mark_failed` ne touche
   qu'une ligne encore `PROCESSING` : une autre ingestion qui l'a rendue lisible
   entre-temps n'est pas défaite.

**SQL direct** : `lc-db` n'expose que `update_status(id, status, error)`, alors
que le passage en `READY` doit écrire l'ensemble des métadonnées ; de même
l'éviction doit supprimer une ligne d'asset. Ces deux opérations utilisent
`db.pool()` avec les colonnes du schéma `crates/lc-db/migrations/0001_init.sql`
(documenté ici pour que la Phase 7 puisse décider d'enrichir les repositories ou
de conserver ces requêtes). Aucun accès SQL direct en dehors de
`assets.rs`/`quotas.rs`.

### Mapping d'erreurs

`lc_media::MediaError` porte les 11 codes legacy et leurs libellés
(`media_ingestion_failed` + `code`) ; `MediaServiceError` ajoute les erreurs de
base et l'indisponibilité :

- `Media` → 422 `media_ingestion_failed` (code legacy dans `code`) ;
- `Unavailable` → 503 `ingest_unavailable` ;
- `Database` / inattendu → 500 `internal_error`.

Une erreur inattendue du service (`MediaServiceError` non média) donne 500, et
non `DOWNLOAD_FAILED` comme le legacy : décision assumée, documentée ici.

### Sécurités pipeline (task-49 / COR-15)

- **SVG refusé** (AUD-A4-004) : `normalize_image` rejette `image/svg+xml` avant
  toute copie (Content-Type, extension `.svg`, ou signature `<?xml`/`<svg` sur
  les premiers octets) → `422 media_ingestion_failed` code `INVALID_MEDIA`.
  `kind_from_mime` exclut aussi SVG. Les images sont donc toujours des raster
  ré-encodés, jamais servies telles quelles.
- **MIME dérivé du probe** (AUD-A4-010) : pour les images, le codec ffprobe
  prime (whitelist png/jpeg/webp/gif/bmp/avif), puis le Content-Type distant
  whitelisté, puis l'extension. Le Content-Type distant seul n'est jamais
  stocké/servi tel quel.
- **Options ffprobe** (AUD-A4-012) : `probe_args` place `-i` avant le chemin
  (un chemin local commençant par `-` n'est plus interprété comme option).
- **Sorties de commandes bornées** (AUD-A4-005) : `lc_media::process::run_command`
  draine stdout/stderr avec un plafond de 8 Mio ; dépassement →
  `INVALID_MEDIA` (« sortie de … trop volumineuse »), plus de buffer illimité.
- **Cookies des sources** (AUD-A4-013) : `sanitize_tiktok_cookie` et
  `sanitize_youtube_cookie` trim, retirent le préfixe `cookie:`, refusent
  vide/caractères de contrôle, plafonnent à 4096 caractères ; la valeur n'est
  jamais journalisée.
- **Sanitizers HTML allowlist** (AUD-A4-015) : `lc_media::html::sanitize_embed_html`
  (oEmbed/embed) et `crate::media::html::sanitize_tweet_embed` (carte tweet,
  Phase 6b) n'autorisent qu'une liste fermée de tags/attributs, suppriment
  `script/style/iframe/object/embed/form`, forcent `rel`/`target` sur `<a>` et
  n'acceptent que `http(s)` pour `href`/`src` (attributs ré-échappés).

Tests réseau réels (SSRF, redirection privée, taille, `file:`) restent
`#[ignore]` : la CI ne dépend d'aucun réseau.

## 6. Quotas et board média

Deux budgets distincts, plans purs fournis par `lc_media::cache` :

- **cache non persistant** : total = assets `READY` non épinglés (les assets du
  board média ne comptent pas) ; les assets épinglés ou référencés par un job
  `PENDING`/`PLAYING` ne sont jamais évincés ; éviction LRU
  (`last_accessed_at`, puis `created_at`) si le total + la nouvelle taille dépasse
  `MEDIA_CACHE_MAX_TOTAL_MB`. Éviction = suppression des fichiers normalisés puis
  de la ligne. Budget insuffisant → `CACHE_STORAGE_LIMIT_REACHED` avec le
  message legacy.
- **board média** : jamais d'éviction automatique. Un ajout qui dépasserait
  `MEDIA_BOARD_MAX_TOTAL_MB` échoue en `BOARD_STORAGE_LIMIT_REACHED` (message
  legacy). Un ajout existant est idempotent (`created:false`) et réépingle
  l'asset (`expires_at = now + 100 ans`, `last_accessed_at = now`).

Le comptage « actif » (jobs `PENDING`/`PLAYING`) et « épinglé » est calculé par
requêtes SQL sur `media_asset_id` : les repositories n'offrent pas ces filtres.

Le board média exposé par `http::overlay::media_board` partage ces budgets :
`POST /overlay/media-board/items` (sans alias legacy) enregistre une ingestion
asynchrone, répond `202 {ingestionId}` et passe dans la tâche de fond par la même
`MediaService` puis `assets::pin` (expiry à +100 ans) ; la liste charge en une
jointure bornée et la suppression est transactionnelle
(`delete_item_and_release`). Un échec de la tâche produit `media.ingestion
{ok:false}` avec `media_ingestion_failed`/`internal_error` et un message lisible.
Voir `docs/rust/server-overlay.md` §7.2.

### `/overlay/media-board/uploads` : envoi en plusieurs parties

Ajout d'un média au board depuis un fichier local, sans URL ni multipart.

Un fichier voyage en plusieurs requêtes, pour qu'aucun corps ne dépasse la
limite d'un proxy placé devant le serveur (Cloudflare refuse plus de 100 Mo
sur son offre gratuite) :

1. `POST /overlay/media-board/uploads`, corps JSON
   `{filename, size, title?, message?, contentType?, replaceItemId?, playOnce?}` :
   ouvre une session d'envoi → `201 {"uploadId":"<uuid>"}`. `message` n'est lu
   que pour un `playOnce` (texte affiché pour cette lecture) : il n'est jamais
   stocké sur l'item du board.
2. `PUT /overlay/media-board/uploads/{uploadId}/parts?offset=N`, corps brut
   d'au plus 90 Mio : ajoute une partie à l'octet `N`, qui doit valoir le
   nombre d'octets déjà reçus → `200 {"received":<octets>}`.
3. `POST /overlay/media-board/uploads/{uploadId}/complete` : vérifie que
   `size` octets ont été reçus, enregistre l'ingestion →
   `202 {"ingestionId":"<uuid>"}`.
4. `DELETE /overlay/media-board/uploads/{uploadId}` : abandonne la session →
   `204`.

Une session appartient au client overlay qui l'a ouverte (`404
upload_not_found` pour tout autre). Les parties sont écrites en streaming
(`axum::body::Body::into_data_stream`, jamais tout le fichier en mémoire) dans
un répertoire temporaire du même espace que les téléchargements `lc-media`,
avec un SHA-256 incrémental. Le hachage ne pouvant pas revenir en arrière,
toute partie en erreur (corps coupé, trop grande, au-delà de `size`) met fin à
la session : le client recommence l'envoi. Une session sans requête depuis
15 min est supprimée (purge paresseuse à l'ouverture et à chaque accès) ; un
client a au plus 8 sessions ouvertes. Le répertoire temporaire passe dans la
tâche asynchrone à la complétion et est supprimé à sa fin, succès ou échec
(garde RAII). La limite globale `DefaultBodyLimit` de 1 Mio ne s'applique pas
aux parties (`Body`, pas `Bytes`) ; seules les parties sont exemptées du
timeout global (`app::timeout_scope`).

Limites et erreurs synchrones :

| Cas | Statut | Corps |
| --- | --- | --- |
| `filename` absent, vide, trop long ou interdit (ouverture) | 400 | `{"error":"invalid_payload","message":…}` |
| `size` absent ou nul (ouverture) | 400 | `{"error":"invalid_payload",…}` |
| `size` > `MEDIA_MAX_SIZE_MB` (2048 Mo par défaut), avant tout octet | 413 | `{"error":"payload_too_large","maxBytes":…}` |
| `replaceItemId` hors de la guilde ou invalide / droit d'édition absent (ouverture) | 404 / 403 | `item_not_found` / `forbidden` |
| session `invite_read_only` (avant lecture du corps) | 403 | `{"error":"read_only_session"}` |
| 8 sessions déjà ouvertes par le client | 429 | `{"error":"too_many_uploads"}` |
| `offset` absent | 400 | `{"error":"invalid_payload",…}` |
| `offset` différent des octets reçus (la session continue) | 409 | `{"error":"upload_offset_mismatch","received":…}` |
| partie en cours sur la même session | 409 | `{"error":"upload_busy"}` |
| partie > 90 Mio (fin de session) | 413 | `{"error":"part_too_large","maxBytes":…}` |
| plus d'octets que `size` (fin de session) | 400 | `{"error":"invalid_payload",…}` |
| complétion avant `size` octets (fin de session) | 400 | `{"error":"invalid_payload",…}` |
| session inconnue, terminée ou d'un autre client | 404 | `{"error":"upload_not_found"}` |
| 20 ingestions `processing` déjà actives (complétion) | 429 | `{"error":"too_many_ingestions"}` |
| base/service indisponible | 500/503 | `{"error":"internal_error"}` / `database_unavailable` |
| fichier complet | 202 | `{"ingestionId":"<uuid>"}` |

Après le `202`, l'ingestion passe par
`MediaPipeline::ingest_local_file_with_hash` : détection du type par les octets,
puis les mêmes contrôles de taille, transcodage, publication content-addressed et
limiteur de concurrence que `ingest_url`. Les SVG sont refusés (`INVALID_MEDIA`).
Une image raster locale valide peut être plus petite que le seuil anti-fichier-vide
de 1 Kio des sources distantes (icône 1×1) ; ce seuil reste inchangé pour
`ingest_url`. Les échecs sont signalés par `media.ingestion` :
`unsupported_media` pour un type non reconnu, puis `media_ingestion_failed` /
`internal_error` avec message lisible.

La clé de cache/déduplication est `upload:sha256:<sha256 du contenu>` ; si un
asset `READY` existe déjà pour cette clé il est réutilisé sans nouvelle
ingestion. La colonne `media_assets.source_url` reçoit `upload:<filename>`. Les
étapes board (quota `MEDIA_BOARD_MAX_TOTAL_MB`, dédoublonnage, épinglage 100 ans,
insertion, auteur) sont partagées avec `create_item` : `media.ingestion` porte
`created:true` pour un nouvel item, `created:false` si l'asset était déjà sur le
board (aucun `board.changed` dans ce second cas).

## 7. Jobs et hook temps réel

`jobs::create_for_ingest` reproduit `createPlaybackJob` :

1. durée candidate = durée explicite → durée de l'asset (médias non-image) →
   `DEFAULT_DURATION` du serveur si média → `default_media_time` de la guilde →
   défaut serveur ; pour une carte texte image (tweet ou commentaire TikTok
   partagé) sans durée explicite, la durée persistée dans `MediaAsset.duration_sec`
   au rendu (nombre de caractères visibles : racine + citation + tweet parent) est
   utilisée, plafonnée à 30 s ; à défaut, repli sur la quantité de texte du titre
   (5 s + 1 s par tranche de 12 caractères, plafond 30 s ; un titre tronqué prend
   le plafond), sans descendre sous le défaut de guilde ;
2. clamp au `max_media_time` de la guilde s'il est défini ;
3. si média non-image et offset YouTube intégré au texte : durée réduite de
   l'offset, `resume_offset_sec` = offset ;
4. `status = PENDING`, `source = INGEST`, `submission_date`/`execution_date`/`scheduled_at` = maintenant,
   mis en file FIFO (aucune priorité, aucune interruption) ;
5. persistance via `playback_jobs().create`.

Puis `hook::notify_ingested(&job)` est appelé. **Contrat Phase 4b** : le hook
doit appeler `PlaybackEngine::notify(&job.guild_id)` (re-traitement de la
guilde), **pas** `enqueue` : `PlaybackEngine::enqueue` insère lui-même le job en
base (contrainte d'unicité sinon). Le job est déjà persisté par ce service.

Le registre de hook est un `RwLock<Option<Arc<dyn IngestHook>>>` global
(`install_ingest_hook`), remplaçable ; absent → no-op. Il est isolé de
`crate::ws` : `src/media` ne dépend pas du hub WebSocket.

## 8. Arrêt et annulation

`lc-media` lance les processus externes avec `kill_on_drop`. Le shutdown
gracieux d'axum abandonne les handlers en cours : les futures d'ingestion
synchrones (`/ingest`) sont droppées, donc les processus `ffmpeg`/`yt-dlp` sont
tués et l'asset reste en `PROCESSING` (nettoyé ensuite par le worker
`media::purge` — task-42 — via `STALE_PROCESSING_TTL` de 2 h, comme le legacy).
Les tâches asynchrones du board (`tokio::spawn`) ne dépendent pas de la connexion
HTTP : une déconnexion client ne les annule pas ; un arrêt du runtime les
interrompt comme toute tâche Tokio, et le même worker de purge nettoie les
`PROCESSING` orphelins. La publication du fichier étant atomique (transit
`.tmp-*` + `rename`), aucune annulation ne laisse de média partiellement publié.
Aucun endpoint de debug/shutdown n'est exposé.

## 9. Tests

Tests de la lane, unitaires et in-process, base SQLite temporaire
`tempfile::tempdir()`, aucun réseau réel. La colonne « Tests » reflète l'état
task-49, sauf `http::ingest::submit` et `http::ingest::file`, à jour depuis le
correctif d'auteur live (`http::ingest` : 42 tests). Suite complète
`cargo test -p lc-server --lib` : **756 passed, 11 ignorés**.

| Module | Tests | Couverture |
| --- | --- | --- |
| `media::settings` | 6 | bridge config, encodeurs, conversions saturantes |
| `media::tokens` | 2 | longueur/unicité, hash SHA-256 connu |
| `media::errors` | 2 | classification média vs interne |
| `media::hook` | 1 | installation/notification/no-op |
| `media::assets` | 6 | PROCESSING→READY, réutilisation, FAILED + troncature, fraîcheur/fichier |
| `media::quotas` | 4 | éviction LRU, assets actifs protégés, budget board |
| `media::board` | 3 | ajout+épinglage, idempotence, budget dépassé |
| `media::jobs` | 5 | durées par défaut/guilde/explicite, image, offset riche |
| `media::display_duration` | 12 | cartes tweet et commentaire TikTok, durée persistée, plafonds, défaut de guilde |
| `media::service` | 4 | cache hit sans réseau, échec pipeline → FAILED, source absente, nettoyage fichier après échec `forceRefresh` |
| `tests/forced_refresh.rs` | 12 | `forceRefresh` d'un envoi ou d'un lien : l'ancien média reste servi après un échec de conversion ou de budget ou un direct terminé, et il est touché au départ ; remplacement en place réussi (envoi, lien, lien devenu direct), fichier remplacé hors budget ; première ingestion en échec → FAILED sans fichier |
| `media::html` | 4 | sanitizer tweet allowlist : tags/attrs autorisés, blocs actifs supprimés, `href`/`src` http(s), texte conservé |
| `media::confinement` | 2 | racine créée/canonicalisée idempotente, chemins vides/fichiers refusés |
| `media::purge` | 3 | FAILED/PROCESSING périmés supprimés (fichier inclus), assets épinglés board conservés et READY expiré évincé, transit/orphelins supprimés seulement après la grâce |
| `http::ingest::body` | 4 | normalisation, types, drapeaux, durées |
| `http::ingest::auth` | 1 | parsing Bearer |
| `http::ingest::pair` | 6 | succès + hash + code consommé, expiré/inconnu, scope invité, code absent, JSON illisible, deviceName long tronqué à 200 |
| `http::ingest::submit` | 18 | 503/401, job texte, guild mismatch, champs auteur, corps vide, saveToBoard sans média, texte jamais stocké sur le board, texte conservé sur le job, révocation, JSON illisible, auteur live du membre (profil `data:` inclus) et repli client |
| `http::ingest::file` | 12 | 503/401, upload + texte, cache `upload:sha256`, board titre/durée, `Content-Disposition`, variantes de slash, auteur live du membre |
| `http::ingest::mod` | 1 | montage des deux variantes de slash |

Vérifications de la lane (task-49) : `cargo fmt -p lc-media -p lc-server -- --check`,
`cargo clippy -p lc-media -p lc-server --all-targets -- -D warnings`,
`cargo test -p lc-media` (293 unit + 30 intégration + 1 doctest, 30 réseau/ffmpeg `#[ignore]`),
`cargo test -p lc-server --lib`.

## 10. Écarts et décisions vs legacy

| Sujet | Legacy | Rust |
| --- | --- | --- |
| Auth `/ingest` | token de client uniquement | idem ; `INGEST_API_TOKEN` ignoré pour ces routes (écart assumé vs task) |
| Erreur inattendue d'ingestion | `DOWNLOAD_FAILED` (classification) | 500 `internal_error` (erreur serveur, pas média) |
| Rich tweet card | résolution oEmbed + payload riche | **hors scope 3c** (Phase 6b) ; les URLs de tweet passent par le pipeline média standard |
| `saveToBoard` | 201 board, pas de job | idem ; le `board.changed {change:"added"}` est diffusé si l'item est nouveau |
| Réponse `/pair/consume` `apiBaseUrl` | `env.API_URL` | `api_url` validée, slash final retiré |
| `deviceName` | champ libre | trimé puis tronqué à 200 caractères, comme l'overlay (AUD-A2-012) |
| Collision `token_hash` à l'appairage | erreur 500 Prisma | réessai unique avec token régénéré, puis 500 (AUD-A2-010) |
| Purge worker | boucle toutes les 60 s | worker `media::purge` toutes les 10 min (task-42) : FAILED > 1 h, PROCESSING > 2 h, READY expirés, transit `.tmp-*` et orphelins du storage après 1 h de grâce |
| Corps JSON invalide | 400 Fastify (parsing avant handler) | 400 `invalid_payload` dédié ; l'auth/token reste évaluée avant le refus de corps (AUD-A2-009) |
| SVG / MIME distant | SVG accepté, Content-Type distant de confiance | SVG refusé (`INVALID_MEDIA`), MIME dérivé du probe (AUD-A4-004/A4-010) |
| Commandes externes | sortie non bornée | stdout/stderr plafonnés à 8 Mio (`run_command`), ffprobe `-i` (AUD-A4-005/A4-012) |
| Cookies TikTok/YouTube | préfixe retiré, valeur brute | validation contrôle/cap 4096, jamais journalisée (AUD-A4-013) |
| HTML embeds | suppression script/iframe seulement | allowlist tags/attrs + `rel`/`target` forcés (AUD-A4-015) |
| SQL direct | Prisma | `db.pool()` pour `mark_ready` et l'éviction (repositories lc-db incomplets) |

## 11. Risques et points Phase 4b/6b

- **Hook** : contrat `notify` (pas `enqueue`) ; à câbler en Phase 4b au hub WS
  (`install_ingest_hook`) sans importer `src/ws` depuis `src/media`.
- **Pipeline global** : la config du pipeline est figée au premier usage
  (`OnceLock`), y compris via `MediaService::for_state` désormais utilisé par le
  board. Cohérent avec une configuration d'environnement immuable, mais rend les
  tests de routes dépendants de la première configuration vue ; les tests média
  contournent le global via `MediaService::new`. Réinitialisation = redémarrage.
- **`forceRefresh`** : le téléchargement est refait pendant que l'ancien média
  reste servi ; le nouveau ne le remplace qu'une fois converti et accepté par le
  budget cache (voir « Cycle des assets »). Un échec laisse l'ancien en place ;
  seule une ligne qui n'était pas lisible passe `FAILED` et perd ses fichiers
  (`discard_partial_files`). Aucune purge opportuniste des autres assets n'est
  déclenchée dans la foulée (worker de purge séparé).
- **Dette — SQL direct** : `assets.rs`/`quotas.rs` utilisent `db.pool()` pour le
  passage complet en `READY`, l'éviction et le total du board, faute de méthodes
  dans les repositories `lc-db`. À promouvoir en méthodes de repository
  (`MediaAssetsRepository`) une fois l'API stabilisée, puis supprimer les requêtes
  ad hoc de `src/media` (décision Lead : accepté temporairement, dette tracée).
- **Lignes `PROCESSING` orphelines** après crash/arrêt : purge worker Phase 6 —
  implémenté en task-42 (`media::purge`, TTL 2 h), avec purge des `FAILED` > 1 h et
  des fichiers orphelins/transit.
- **Comptage « actif »** par SQL direct sur `playback_jobs` : à consolider si
  `lc-db` expose un jour la requête.
- **Rich tweet card** et **offset média** : la Phase 6b devra étendre
  `submit.rs` (payload riche, carte tweet) ; l'encodage texte est déjà délégué à
  `lc-discord`.
- **Auth** : le token global `INGEST_API_TOKEN` reste inutilisé pour `/ingest`
  (parité legacy) ; si la Phase 7 décide de l'accepter, l'ajouter dans
  `auth::resolve` uniquement (pas de changement de contrat de réponse).
- **Concurrence** : limite globale `MEDIA_MAX_CONCURRENT_INGESTIONS` portée par
  le pipeline partagé ; pas de limite par client d'ingestion (legacy idem).
- **Tests réseau** : les scénarios SSRF/redirection/taille/sortie de commande
  sont couverts par des tests locaux et des `#[ignore]` ; une vraie CI réseau
  reste à décider (aucun test ne dépend du réseau par défaut).

## 12. Références

- `server/src/components/ingest/ingestRoutes.ts` (contrat HTTP legacy)
- `server/src/services/ingestAuth.ts`, `overlayAuth.ts`
- `server/src/services/media/{mediaIngestion,mediaCache,mediaErrors,mediaSourceResolver}.ts`
- `server/src/services/memeBoard.ts`, `server/src/services/playbackJobs.ts`
- `docs/rust/lc-media.md`, `docs/rust/lc-playback.md`, `docs/rust/lc-db.md`
- `docs/rust/migration-plan.md` (Phases 3c/5b), `docs/rust/protocol-v2.md`
