# Serveur Rust — routes `/overlay/*` (Phase 3b)

Statut : **implémenté** (routes, auth, média signé, media board, tests in-process).
Propriétaire : lane `overlay-bridge` (task-15). Sources de vérité : code ci-dessous,
legacy Node (`server/src/components/overlay/overlayRoutes.ts`), protocole v2
(`docs/rust/protocol-v2.md` §8/§9) et plan de migration
(`docs/rust/migration-plan.md`).

## 1. Objet et périmètre

Ce module remplace le sous-système HTTP de l'overlay Electron :

| Legacy Node | Remplacé par |
|-------------|--------------|
| `server/src/components/overlay/overlayRoutes.ts` (568 l.) | `apps/lc-server/src/http/overlay/**` |
| `server/src/services/overlayAuth.ts` (143 l.) | `apps/lc-server/src/http/overlay/auth.rs` + `crates/lc-domain` + `crates/lc-db` |
| `GET /overlay/config` | **supprimé** en v2 (la route répond 404) |
| `?token=` sur les routes board | **supprimé** : Bearer uniquement pour le CRUD, URL signée pour le flux binaire — voir §4.1 |

Hors périmètre (autres lanes) : hub WebSocket Phase 4b (`ws/**`), service média
Phase 5b (`media/**` : ingestion en tâche de fond, cache/éviction), admin Phase 7b
(`http/admin/**`), panneau renderer Phase 8. Les dépendances de ces lanes sont
documentées en §12.

## 2. Montage et chaîne de middlewares

`http::overlay::router()` est monté tel quel par `crate::app::router`
(`apps/lc-server/src/app.rs:150`) : aucune modification de `app.rs`, `lib.rs`,
`http/mod.rs` ou `Cargo.toml` n'a été nécessaire. Le sous-routeur porte
lui-même le préfixe `/overlay` (même convention que `http::ingest::router`) :
`app.rs` le fusionne sans `nest`.

```
crate::app::router(state)                       # apps/lc-server/src/app.rs:136-168
 ├─ DefaultBodyLimit::max(1 MiB)
 ├─ rate limiting global (100 req / 15 min)
 ├─ normalize_errors          # conserve un corps JSON, réécrit le reste
 ├─ CompressionLayer (global) # cf. §6.4 et §12.1
 ├─ CORS / security headers / trace / x-request-id
 └─ http::overlay::router()   # apps/lc-server/src/http/overlay/mod.rs:77
      ├─ POST /pair/consume
      ├─ GET  /media/{asset_id}
      └─ media board (auth par extracteur)
```

Conventions appliquées dans tout le module :

- instant courant **toujours** lu via `state.clock` (`mod.rs:99`) — jamais
  `Utc::now()` (parité `docs/rust/server-core.md` §9) ;
- base accédée via `state.db: Option<Db>` ; base absente →
  `503 {"error":"database_unavailable"}` (`mod.rs:129`) ;
- erreurs applicatives déjà en JSON minimal legacy ; `normalize_errors` laisse
  intact un corps JSON (`http/error.rs`) ;
- aucun `unwrap`/`expect`/`panic` hors tests (lints workspace) ;
- une requête dont le client s'en va est abandonnée à l'étape où elle attendait.
  Les mutations de `/overlay/admin/**`, `POST /overlay/leave`,
  `DELETE /overlay/devices/overlay/{clientId}` et
  `POST /overlay/profile/discord-link` passent donc par `http::carry_through` :
  elles vont au bout sans leur client, fermeture des sessions et audit compris ;
  de même, sur le board, pour `PATCH` et `DELETE …/items/{itemId}` et
  `DELETE …/artwork`, et pour la modération de la file (`DELETE /overlay/queue`,
  `POST …/queue/reorder`, `DELETE …/queue/{jobId}`). Un corps de plus de 1 Mio ou
  interrompu n'est pas mené au bout : `refuse_uncarried`, posé autour des
  handlers, le refuse (`413 payload_too_large`, `400 invalid_payload`) avant tout
  contrôle de droit, même si la route ne lit pas son corps. `PUT …/artwork`, `POST …/cover` et `POST …/edit` restent
  hors de la couche (corps volumineux ou travail long) : la réception, l'image
  extraite et les contrôles s'arrêtent avec leur client, puis `carried` mène au
  bout l'écriture et sa ligne d'audit (pour `edit`, la seule ligne d'audit :
  l'édition tourne déjà dans sa propre tâche) ;
- `clippy::result_large_err` est neutralisé au niveau du module
  (`#![allow(...)]` justifié dans `mod.rs`) : les helpers renvoient
  `Result<_, Response>` et `Response` est le type d'erreur natif d'axum ; le
  boxing systématique n'apporterait rien sur ces chemins.

### Fichiers

| Fichier | Rôle | Lignes clés |
|---------|------|-------------|
| `http/overlay/mod.rs` | routeur, helpers partagés (`now`, `db`, `json_response`, `error`, `db_failure`), ré-export de `sign_media_url` | `router` :66, `pub use media::sign_media_url` :56 |
| `http/overlay/auth.rs` | extracteur `AuthedOverlayClient`, token/hash, Bearer | extracteur :92, `generate_token` :62, `hash_token` :69, `bearer_token` :78 |
| `http/overlay/pair.rs` | `POST /pair/consume` | handler :82 |
| `http/overlay/media.rs` | `GET /media/{assetId}` signé HMAC, `ServeFile` | handler :81, `sign_media_url` :189, `resolve_media_file` :214, `serve_file` :263, `touch_asset` :300 |
| `http/overlay/media_board.rs` | CRUD board, ingestion asynchrone, liste des ingestions | handlers `create_item`, `list_ingestions`, `complete_board_item` |
| `http/overlay/media_upload.rs` | upload brut → dossier temporaire → tâche asynchrone | `upload_item`, `UploadTempDir` |
| `http/overlay/media_upload_stream.rs` | lecture d'un upload avant sa fin : règle de départ, flux, vraie clé à la complétion | `spawn_upload_play`, `ingest_upload`, `settle_sent_play` |
| `http/overlay/media_ingestion.rs` | tâche `tokio::spawn` : pipeline, item, registre, WS | `spawn_ingestion`, `run_ingestion` |
| `http/overlay/say.rs` | `POST /overlay/say` : synthèse vocale depuis le board (équivalent de `/dire` et `/cdire`) | `say`, `parse_request` ; tests `say_tests.rs` (Piper remplacé par `fixtures/fake-piper.*`) |
| `http/overlay/ingest_code.rs` | codes d'appairage de l'extension et de l'app Android, jeton du raccourci iOS | `create_ingest_code`, `create_ingest_client`, `ingest_client_kind` |
| `http/overlay/personal_devices.rs` | appareils personnels de « Mon profil » : liste et révocation | `list_personal_devices`, `revoke_personal_overlay`, `revoke_personal_ingest` ; tests `personal_devices_tests.rs` |
| `http/overlay/soundboard.rs` | soundboard personnelle du membre : lecture, sons, catégories, ordre, push `soundboard.changed` | `get_soundboard`, `put_entry`, `create_category`, `put_order`, `push_changed` ; tests `soundboard_tests.rs` |
| `http/overlay/tests.rs` | 15 tests in-process + 1 test unitaire | liste §11 |

## 3. Table des routes

| Méthode | Chemin | Auth | Handler | Succès |
|---------|--------|------|---------|--------|
| `POST` | `/overlay/pair/consume` | code d'appairage (corps) | `pair.rs:84` | `200` JSON (§5) |
| `POST` | `/overlay/ingest-code` | `Authorization: Bearer` (membre, droit `TriggerPlayback`) | `ingest_code.rs` | `200 {code,expiresAt,apiBaseUrl}` |
| `GET` | `/overlay/devices` | `Authorization: Bearer` (membre) | `personal_devices.rs:list_personal_devices` | `200 {count,items}` : overlays, extensions et raccourcis iOS actifs du membre, `kind` valant `overlay`, `extension` ou `ios` |
| `DELETE` | `/overlay/devices/overlay/{clientId}` | `Authorization: Bearer` (membre propriétaire) | `personal_devices.rs:revoke_personal_overlay` | `200 {found:true,revoked}` ; ferme la socket `4402` ; `404 device_not_found`, `409 cannot_revoke_self` |
| `DELETE` | `/overlay/devices/ingest/{clientId}` | `Authorization: Bearer` (membre propriétaire) | `personal_devices.rs:revoke_personal_ingest` | `200 {found:true,revoked}` ; `404 device_not_found` |
| `POST` | `/overlay/say` | `Authorization: Bearer` (droit `TriggerPlayback`, refusé en lecture seule) | `say.rs` | corps `{text, caption?, anonymous?}` : synthèse Piper de `text` (1 000 caractères au plus, comme `/dire`), `caption` affiché, `anonymous` = `/cdire` (auteur masqué) ; job `source = OVERLAY` (`label = "speech"`), mis en file comme les autres (sans priorité ni interruption). `200 {queued,jobId,durationSec}` ; `400 invalid_payload` / `text_too_long` (`maxChars`) ; `403 read_only_session` / `forbidden` ; `502 speech_failed` |
| `GET` | `/overlay/media/{assetId}` | URL signée HMAC (`clientId`, `exp`, `sig`) | `media.rs:86` | `200`/`206`, binaire |
| `GET` | `/overlay/media-board/items` | `Authorization: Bearer` | `media_board.rs:list_items` | `200 {total,limit,offset,items}` |
| `POST` | `/overlay/media-board/items` | `Authorization: Bearer` | `media_board.rs:create_item` | `202 {ingestionId}` |
| `POST` | `/overlay/media-board/cache` | `Authorization: Bearer` (`AddMedia` ou `TriggerPlayback`, refusé en lecture seule) | `media_cache.rs:lookup_cache` | `200 {cached:bool}` |
| `POST` | `/overlay/media-board/uploads/lookup` | `Authorization: Bearer` (`AddMedia` ou `TriggerPlayback`, refusé en lecture seule) | `media_upload.rs:lookup_upload` | `200 {cached:bool,onBoard:bool}` |
| `POST` | `/overlay/media-board/uploads` | `Authorization: Bearer` | `media_upload.rs:create_upload` | `201 {uploadId}` ou `202 {ingestionId}` si le contenu est déjà en cache |
| `PUT` | `/overlay/media-board/uploads/{uploadId}/parts?offset=` | `Authorization: Bearer` | `media_upload.rs:put_part` | `200 {received}` |
| `POST` | `/overlay/media-board/uploads/{uploadId}/complete` | `Authorization: Bearer` | `media_upload.rs:complete_upload` | `202 {ingestionId}` |
| `DELETE` | `/overlay/media-board/uploads/{uploadId}` | `Authorization: Bearer` | `media_upload.rs:cancel_upload` | `204` |
| `POST` | `/overlay/media-board/items/{itemId}/edit` | `Authorization: Bearer` | `media_edit.rs:edit_item` | `202 {ingestionId}` |
| `GET` | `/overlay/media-board/ingestions` | `Authorization: Bearer` | `media_board.rs:list_ingestions` | `200 {items:[…]}` |
| `GET` | `/overlay/media-board/media/{assetId}` | URL signée (`clientId`, `exp`, `sig`) | `media_board.rs:get_media` | `200`/`206`, binaire |
| `GET` | `/overlay/media-board/media/{assetId}/audio` | même URL signée (`board:{assetId}`) | `media_audio.rs:get_media_audio` | son seul : MP3 tel quel (`200`/`206`) ou ADTS en flux (`200`, §7.3 bis) |
| `GET` | `/overlay/media-board/media/{assetId}/card` | même URL signée (`board:{assetId}`) | `media_card.rs:get_media_card` | image réduite à la taille d'une carte, 384 × 240 (`200`/`206`, §7.3 ter) |
| `PATCH` | `/overlay/media-board/items/{itemId}` | `Authorization: Bearer` | `media_board.rs:update_item` | `200 {updated:true,item}` |
| `DELETE` | `/overlay/media-board/items/{itemId}` | `Authorization: Bearer` | `media_board.rs:delete_item` | `200 {deleted}` |
| `GET` | `/overlay/soundboard` | `Authorization: Bearer` (membre, `ViewBoard`) | `soundboard.rs:get_soundboard` | `200 {guildId,categories,entries,limits}` (§7.7) |
| `PUT` | `/overlay/soundboard/entries/{itemId}` | `Authorization: Bearer` (membre, `ViewBoard`, refusé en lecture seule) | `soundboard.rs:put_entry` | `200 {entry}` |
| `POST` | `/overlay/soundboard/categories` | idem | `soundboard.rs:create_category` | `201 {category}` |
| `PATCH` | `/overlay/soundboard/categories/{categoryId}` | idem | `soundboard.rs:update_category` | `200 {category}` |
| `DELETE` | `/overlay/soundboard/categories/{categoryId}` | idem | `soundboard.rs:delete_category` | `200 {categoryId,deleted:true}` |
| `PUT` | `/overlay/soundboard/order` | idem | `soundboard.rs:put_order` | `200 {updated:true}` |
| — | `/overlay/config` | — | **absent** | `404 {"error":"request_error"}` (fallback global) |

Les routes protégées portent l'authentification via l'extracteur
`AuthedOverlayClient` (premier paramètre des handlers), exécuté avant le handler
par axum (§4). Aucun middleware `.layer(...)` spécifique n'est nécessaire sur le
sous-routeur.

Les anciens chemins `/overlay/meme-board/...` et la compatibilité overlay 3.0.0
sont supprimés : les routes et les clés `addMeme`/`editAnyMeme` n'existent plus.

**Sessions en lecture seule** : une session `INVITE_READ_ONLY` peut lire
(`GET items`, `GET ingestions`, `GET media`) mais **pas** modifier la board. Les
routes d'écriture (`POST items`, `POST upload`, `PATCH`, `DELETE`) répondent
`403 {"error":"read_only_session"}` après authentification et avant toute
validation de payload (garde `media_board::ensure_writable`) — voir §7.0 et
AUD-V-003.

## 4. Authentification Bearer (`auth.rs`)

### 4.1 Contrat

- **Unique voie pour le CRUD board** : l'en-tête
  `Authorization: Bearer <token>`. Le repli `?token=` a été **supprimé**
  (AUD-COR-05) : un jeton présent uniquement en query string donne
  `401 {"error":"unauthorized"}`. L'extracteur `AuthedOverlayClient` ne lit plus
  que `bearer_token`.
- **Flux binaire** : `GET`/`HEAD /overlay/media-board/media/{assetId}` n'accepte
  ni Bearer ni `?token=` ; il est authentifié par une URL signée
  (`clientId`, `exp`, `sig`) générée pour chaque item de la liste (§7.2). Les
  balises `<video>`/`<img>` du renderer utilisent cette URL verbatim, sans
  ajouter de jeton.
- Le token brut est généré côté serveur : 32 octets aléatoires encodés en hex
  (64 caractères), `auth.rs:65` — équivalent de
  `crypto.randomBytes(32).toString('hex')` (`overlayAuth.ts:40-42`).
- Seul le SHA-256 hexadécimal du token est persisté dans
  `overlay_clients.token_hash` (`auth.rs:72`, parité `hashOverlayToken`
  `overlayAuth.ts:36-38`). Le token brut n'est renvoyé qu'une fois, dans la
  réponse d'appairage.
- La recherche se fait par `OverlayClientsRepository::get_by_token_hash`, qui
  filtre déjà `revoked_at IS NULL` ; un client révoqué est donc rejeté.
- `last_seen_at` est rafraîchi best-effort (`touch_last_seen`) : un échec est
  journalisé et n'échoue pas la requête (`auth.rs:95-150`).

### 4.2 Extracteur `AuthedOverlayClient`

```rust
impl FromRequestParts<AppState> for AuthedOverlayClient {
    type Rejection = Response; // 401 unauthorized / 500 internal_error / 503 database_unavailable
}
```

Champs exposés : `client: lc_domain::OverlayClient`, `authenticated_at:
DateTime<Utc>` et les raccourcis `guild_id() -> &GuildId`,
`session_mode() -> OverlaySessionMode` et `is_read_only() -> bool`
(`auth.rs:62-89`). Le mode de session est chargé depuis
`overlay_clients.session_mode` **au moment de l'authentification** : il n'est
jamais dérivé d'un en-tête, d'un paramètre de requête ou du corps (`sessionMode`
du corps d'appairage ignoré, §5.2) et ne peut donc pas être contourné côté
client. Les handlers le reçoivent directement (`auth: AuthedOverlayClient`) et
comparent la guilde des ressources à `auth.guild_id()` (défense en profondeur :
`403 forbidden` pour un `guildId` de requête incohérent, `404 item_not_found`
pour un item d'une autre guilde). Les écritures media board utilisent
`auth.is_read_only()` via `media_board::ensure_writable` (§7.0).

> Note d'implémentation : le middleware `from_fn` initialement prévu a été
> remplacé par un extracteur strictement équivalent. `from_fn` avec
> `State<AppState>` exige `from_fn_with_state` (état concret), or le sous-routeur
> `/overlay` est construit sans état et complété par `app::router` ; l'extracteur
> évite cette contrainte sans modifier `app.rs`.

## 5. `POST /overlay/pair/consume`

### 5.1 Requête

```json
{ "code": "abc123", "deviceName": "Poste salon", "appVersion": "3.0.0" }
```

- `code` obligatoire, trim + MAJUSCULES (`PairingCode::parse` : alphanumérique,
  max 32) ; vide → `400 {"error":"invalid_payload"}` ;
- `deviceName` facultatif ; `label` et `clientName` acceptés en alias
  (anciens clients) ;
- `appVersion`/`sessionMode` sont **ignorés** pour la décision : le mode vient
  toujours du code persisté (`pairing_codes.mode`), un client ne peut pas
  s'auto-attribuer une session normale (`pair.rs:75-78`).

### 5.2 Traitement (`pair.rs:84-199`)

1. normalisation du code puis `delete_expired(now)` best-effort (ne bloque pas) ;
2. **lecture d'abord, décision ensuite** : `guild_invites.get(code)` puis, à
   défaut, `pairing_codes.get(code)`, sans consommer. Un code émis par l'overlay
   (`created_by_discord_user_id` préfixé `member:`) est refusé
   `403 pairing_code_scope_mismatch` sans être consommé ;
3. **`/pair-code` personnel** (mode `NORMAL`, auteur Discord numérique) :
   l'overlay rejoint le membre actif lié à ce compte
   (`find_active_by_discord_user`), appareils et rôle conservés ; au premier
   appairage, le membre est créé avec le pseudo et l'avatar Discord de
   l'auteur, `discord_user_id` renseigné et `profile_custom = 0`. Chaque
   appairage suivant reprouve le compte : le profil se remet à suivre Discord
   avec l'identité que porte le code (`adopt_discord_profile`).
   `displayName` / `avatar` de la requête sont ignorés. Un code
   `INVITE_READ_ONLY` n'emprunte jamais l'identité de son auteur
   (voir `guilds-roles.md`, « Profil lié au compte Discord ») ;
4. **nom du nouveau membre** venu d'une invitation ou d'un code invité :
   `displayName` normalisé s'il est non vide, sinon
   `400 {"error":"display_name_required"}` **sans consommer** l'invitation ni le
   code. `deviceName`, le libellé d'overlay et « User » ne sont jamais des noms
   de membre. L'avatar est `avatar` normalisé s'il est valide, sinon aucun. Un
   code « appareil » (`guild_invites.member_id`) rattache un membre existant et
   n'exige aucun nom ;
5. consommation atomique (`guild_invites.consume` ou
   `pairing_codes.consume`) : un code ne peut être consommé qu'une fois, y
   compris en concurrence ;
6. rôle : `grant.role` pour une invitation ; pour un `/pair-code`,
   `Admin` si `grants_admin`, sinon
   `GuildRole::from_pairing_mode(mode)` (`NORMAL` → membre,
   `INVITE_READ_ONLY` → invité) ;
7. libellé : `deviceName` trim non vide tronqué à 200 caractères, sinon repli
   legacy `Overlay-<authorName|User>` ;
8. révocation des clients actifs de la même guilde portant le même libellé
   (parité legacy : un poste = une session active) ;
9. création de l'`OverlayClient` (token + hash, `default_author_name` =
   pseudo du membre, `default_author_image` = avatar du membre,
   `created_by_discord_user_id`) ; collision de token unique →
   `409 overlay_client_conflict` (théoriquement impossible) ;
10. log `tracing::info!` (client, guilde, mode, appVersion) puis réponse.

### 5.3 Réponse `200`

```json
{
  "clientToken": "<64 hex>",
  "clientId": "<uuid>",
  "guildId": "123456789012345678",
  "apiBaseUrl": "https://api.exemple.tld",
  "deviceName": "Poste salon",
  "authorName": "Alice" | null,
  "sessionMode": "normal" | "invite_read_only",
  "protocolVersion": 2
}
```

`protocolVersion` est un ajout **additif** v2 (le legacy ne le renvoyait pas) :
il permet au client Tauri de refuser un serveur incompatible avant le handshake
WebSocket. Tous les autres champs sont ceux lus par le client Electron
(`overlay/src/main/services/pairing-consume-service.ts:106-115`).

### 5.4 Erreurs

| Statut | Corps | Cas |
|--------|-------|-----|
| `400` | `{"error":"invalid_payload"}` | `code` absent/vide |
| `400` | `{"error":"display_name_required"}` | nouveau membre sans pseudo utilisable (code non consommé) |
| `403` | `{"error":"pairing_code_scope_mismatch"}` | code réservé à l'extension d'ingestion |
| `404` | `{"error":"pairing_code_invalid_or_expired"}` | code inconnu, déjà utilisé ou expiré |
| `409` | `{"error":"overlay_client_conflict"}` | collision improbable de token |
| `500` | `{"error":"internal_error"}` | erreur interne (hors panique) |
| `503` | `{"error":"database_unavailable"}` | base absente |

## 6. `GET /overlay/media/{assetId}` — média signé HMAC

### 6.1 Format d'URL et signature

```text
{API_URL}/overlay/media/{assetId}?clientId={clientId}&exp={unixSecs}&sig={hex}
sig = HMAC-SHA256(MEDIA_URL_SECRET, "assetId|clientId|exp")
```

- `sig` : hex minuscule, 64 caractères ;
- `clientId` est **signé** : une URL volée ne sert que si elle est rejouée avec
  le bon `clientId`, lui-même vérifié actif en base ;
- `exp` en secondes UNIX ; TTL calculé par le hub (Phase 4b) via
  `crate::media_url::expiry_for` / `lc_protocol::media_url_ttl_sec` (image 300 s,
  audio/vidéo `clamp(duration+120, 300, 86 400)`), jamais prolongé par ce handler ;
- `startOffsetSec` et `#t=` ne sont pas signés et sont ignorés côté serveur
  (seul le lecteur les utilise) — `media.rs:69-70` ;
- `startCs` (centièmes) est le pendant progressif de ces offsets : il n'est pas
  signé et demande une **fenêtre** du média qui démarre à cette position. Un flux
  progressif grandissant n'a pas de taille connue (`Accept-Ranges: none`), donc
  un `Range` ne peut pas y chercher : la route ouvre une nouvelle sortie à
  `startCs` (ou remuxe une fenêtre du fichier pour un asset `READY`) ;
- l'overlay lit ces fenêtres lui-même (`fetch`) et les ajoute toutes à un seul
  tampon Media Source, chacune à sa position absolue
  (`apps/lc-overlay/web/app/core/progressive-player.js`). L'élément `<video>`
  ne change jamais de source : une position déjà reçue rejoue sans requête, une
  autre ouvre une fenêtre pendant que la dernière image reste affichée. La suite
  des données reçues autour de la position n'est demandée qu'à 15 s de leur fin
  (`CONTINUE_AHEAD_SEC`) : un retour en arrière dans une longue partie reçue
  n'ouvre pas de sortie inutile. Quand le navigateur manque de place, il oublie
  la partie la plus éloignée de la tête de lecture, redemandée si on y revient.
  L'overlay coupe une fenêtre dont il n'a plus besoin (seek ailleurs, données
  déjà reçues devant elle, média arrêté), ce qui arrête sa sortie côté serveur ;
- une piste qui démarre en retard dans une fenêtre (`delay_moov` : l'image d'une
  fenêtre réencodée, un son en retard dans la source) commence par une entrée
  vide de liste d'édition (`elst`, media time -1). Chromium ignore une liste de
  plus d'une entrée et jouerait cette piste trop tôt : l'overlay retire ces
  entrées vides et ajoute leur durée au `tfdt` de chaque fragment de la piste
  (`apps/lc-overlay/web/app/core/mp4-timeline.js`), ce qui place la piste où
  ffprobe la place. Un `tfdt` de 32 bits que ce délai ferait déborder passe
  en 64 bits (le décalage des données du fragment suit) ; une boîte dont la
  taille est écrite en 64 bits est lue comme telle. Quand aucune piste n'a de
  média au début d'une fenêtre (fenêtre entrée avant une image qui commence
  tard, sur une image clé), Chromium attend sur place indéfiniment hors du
  début du média : l'overlay déplace la position au début du média ;
- contrat entre les fenêtres du serveur et cet alignement : chaque piste a au
  plus une liste d'édition, faite d'une entrée qui commence le média (media
  time ≥ 0), seule ou après des entrées vides qui durent au moins une
  demi-unité de la piste ; chaque fragment de piste a un `tfdt` et compte ses
  données depuis son `moof` (`default-base-is-moof`) ; les boîtes jusqu'à la
  fin du `moov`, et celles dans `moov` et `moof`, ont une taille de 32 bits, et
  aucune boîte ne court jusqu'à la fin du flux (taille 0). Le test
  `crates/lc-media/tests/window_form_ffmpeg.rs` le vérifie sur les fenêtres
  écrites par le pipeline du serveur pour chaque entrée qu'il lit (fichier
  entier, pipe, source fragmentée entrée sur une image clé, son à part, sortie
  normalisée, carte incrustée), avec le ffmpeg de production (5.1) dans le
  workflow `media-ffmpeg` : chaque fenêtre a son image et son son, chaque piste
  commence et finit où la source l'a (à une image, au priming du son et à une
  trame AAC près pour le ffmpeg de production), et son son démarre après son
  image comme dans la source, à quelques millisecondes près au début d'une
  sortie et à une demi-image près pour une fenêtre entre deux images. Avec le
  son à part, les deux fichiers sont lus sur une même horloge, celle de l'image :
  les positions comptent depuis le début de l'image, un son qui commence après
  elle reste en retard et celui d'avant n'est pas joué. La fusion de yt-dlp
  garde de même les dates des deux fichiers (`MERGE_KEEPS_DATES`,
  `download.rs`), vérifiée dans ce job avec le yt-dlp de production. Le même job joue ensuite
  ces fenêtres comme le lecteur, avec les vrais
  `sourceBufferType` et `appendedStream`
  (`apps/lc-overlay/dev/check-server-windows.mjs`, testé par
  `check-server-windows.test.mjs`) : chacune est reconnue fragmentée quelle que
  soit la part reçue après son en-tête, chaque piste, une fois alignée, commence
  et finit où les listes d'édition de la fenêtre la placent, et dans les mêmes
  bornes que côté serveur. Un son
  seul est diffusé en MP3, hors de ce
  contrat : `alignLateTracks` le laisse tel quel. Changer les formes traitées par
  `mp4-timeline.js`, les arguments des fenêtres (`build_fragmented_args`) ou
  le ffmpeg de production oblige à regarder l'autre côté ;
- échecs : un `403` (adresse signée refusée ou expirée, jamais ré-autorisée)
  termine l'élément en erreur sans nouvel essai. Toute autre réponse que `416`
  (fin du média), un flux sans média ou
  une erreur réseau avant le premier média redemande la même fenêtre 5 fois à
  1 s d'intervalle, puis le flux est lu depuis son début ; celui-ci a 60 s pour
  atteindre la position, sinon la lecture reprend au début. Un flux coupé après
  avoir apporté du média reprend là où il s'est arrêté, même de longueur
  inconnue : seule la fin normale de la réponse termine une fenêtre. Un flux
  illisible (codec, type) ou refusé jusqu'au bout termine l'élément en erreur
  (`endOfStream('decode' | 'network')`), comme une source qu'il ne peut pas
  charger : le diagnostic « Media element error » le signale et l'indicateur de
  chargement disparaît ;
- un fichier complet (asset devenu `READY`, servi par `cs == 0`) n'est pas
  fragmenté : tant que la position est dans les données reçues, l'élément les
  lit sans changer de source ; il passe au fichier quand la position les quitte
  (seek ailleurs, fin des données atteinte). La dernière image reste affichée
  (copie en `poster`) jusqu'à la première image du fichier à cette position ;
- **liaison à la lecture en cours (AUD-A2-004)** : une signature valide ne suffit
  plus ; le handler exige qu'un `playback_jobs` de la guilde du client référence
  l'asset (n'importe quel statut), sinon `403 {"error":"forbidden"}`. Parité
  legacy `403 forbidden` quand aucun job de la guilde ne référence le média ;
- vérification via `crate::media_url::verify` (HMAC + `subtle::ConstantTimeEq`),
  **aucune duplication** de la logique HMAC dans ce module.

### 6.2 Ordre exact des contrôles (`media.rs:86-159`)

| # | Contrôle | Échec |
|---|----------|-------|
| 1 | `clientId`, `exp`, `sig` présents ; UUID `assetId`/`clientId` valides ; `exp` numérique ; `sig` = 64 hex ; `MEDIA_URL_SECRET` non vide | sinon `403 {"error":"media_url_invalid"}` (sauf UUID asset invalide → `404 media_not_found`) |
| 2 | signature HMAC valide (constant-time) | `403 media_url_invalid` |
| 3 | `exp` plafonné : `exp <= now + MEDIA_URL_TTL_MAX_SEC` (`media_url::is_expiry_within_max`, `now` calculé une seule fois) | `403 {"error":"media_url_invalid"}` |
| 4 | `now >= exp` (`media_url::is_expired`) | `403 {"error":"media_url_expired"}` |
| 5 | client existant et non révoqué | `403 media_url_invalid` |
| 6 | asset existant, non expiré, et (`status == READY` ou flux progressif actif pour cet asset) | `404 {"error":"media_not_found"}` |
| 7 | **liaison lecture** : `EXISTS(SELECT 1 FROM playback_jobs WHERE media_asset_id = ? AND guild_id = ?)` pour la guilde du client (AUD-A2-004) | `403 {"error":"forbidden"}` |
| 8 | `startCs` (audio/vidéo seulement) : absent → inchangé ; illisible → `400 media_bad_position` ; au-delà d'une durée connue → `416 media_position_out_of_range` ; fenêtre refusée → `503 media_window_unavailable` + `Retry-After: 1` |
| 9 | fichier présent et confiné dans `MEDIA_STORAGE_DIR` | `404 {"error":"media_not_found_on_disk"}` |
| 10 | stream `HEAD`/`Range` | `200`/`206`/`416` |

Le plafond `exp` (AUD-A2-002, task-42) borne les signatures forgées ou les TTL
abusifs : une URL dont `exp` dépasse `now + MEDIA_URL_TTL_MAX_SEC` (86 400 s par
défaut) est refusée même avec une signature HMAC valide, avant le test
d'expiration. `MEDIA_URL_TTL_SEC` reste validé au démarrage
(`config.rs:433-442`) et le hub n'émet jamais de TTL supérieur ; ce contrôle est
la seconde barrière côté vérification.

### 6.3 Résolution du fichier et en-têtes

- `resolve_media_file` (`media.rs:219-265`) : chemin absolu conservé, chemin
  relatif résolu depuis le cwd du serveur, `tokio::fs::canonicalize`, puis
  confinement strict `canonical.starts_with(canonical(MEDIA_STORAGE_DIR))` —
  empêche toute traversée. **Fail-closed (AUD-A2-003/A4-014, task-42)** : si la
  racine média n'existe plus ou n'est pas canonicalisable à chaud, le handler
  journalise un avertissement et refuse en `404 media_not_found_on_disk` ; il ne
  sert plus jamais un chemin arbitraire (l'ancien comportement fail-open pouvait
  répondre `200` avec un fichier hors racine quand `MEDIA_STORAGE_DIR` était
  absent). Le démarrage vérifie déjà la racine
  (`media::ensure_storage_root`), donc cette branche ne couvre que la disparition
  en cours de vie.
- `serve_file` (`media.rs:268-300`) : `tower_http::services::ServeFile` sert
  `GET`/`HEAD`, gère `Range` (`206` + `Content-Range`), `416` + `Content-Range:
  bytes */total`, `Content-Length`, `Content-Type` par extension. Le handler
  force ensuite `Content-Type: <asset.mime>`, `Cache-Control: no-store` et
  `Accept-Ranges: bytes` (en-têtes legacy conservés).
- **Flux progressif** (`ProgressiveRegistry`, `serve_progressive` dans
  `media.rs`) : quand l'asset est `PROCESSING` et qu'un flux est ouvert pour lui,
  le handler sert le spool MP4 au fil de l'eau : `206` + `Content-Range`
  seulement si la taille totale est connue, `200` sans `Content-Length` sinon,
  `416` au-delà de la fin, `HEAD` sans corps ; chaque corps de 64 Kio attend
  les octets suivants (`read_at`) au lieu de fermer la connexion. Le contrôle de
  liaison lecture (ligne 7 du tableau §6.2) reste exigé.
- **Fenêtre `startCs` d'un flux progressif** : `cs == 0` sert la source
  elle-même ; `cs > 0` appelle `ProgressiveSource::window(cs)` et sert la
  nouvelle sortie (son `Arc` vit dans le corps : abandonner la réponse arrête
  la sortie et supprime son fichier). La fenêtre réencode sa vidéo avec NVENC
  (décodage depuis la keyframe puis rejet jusqu'à la position exacte) ; sans
  NVENC ou sans permit libre elle est refusée (`503`). Un `HEAD` avec `cs > 0`
  répond les en-têtes de la source sans ouvrir de fenêtre. Durée connue
  atteinte → `416` ; refus de la fenêtre → `503 media_window_unavailable` avec
  `Retry-After: 1`.
- **Fenêtre `startCs` d'un asset `READY`** : sans flux progressif, la route
  sonde le fichier puis réencode la fenêtre avec ffmpeg via le même pipeline
  que les flux normalisés (`build_fragmented_args`) : vidéo NVENC exacte à
  partir de `start_cs`, audio toujours réencodé (MP3 pour une source sans
  vidéo). Un encode NVENC prend un permit de
  `state.progressive.limits().nvenc` ; sans NVENC ou sans permit, `503`. Le
  `Child`, la vidange de stderr (4 Kio finaux) et le permit vivent dans l'état
  du corps ; abandonner la réponse tue ffmpeg (`kill_on_drop`) et libère le
  permit. Réponse `200`, `Accept-Ranges: none`, `Cache-Control: no-store`,
  sans `Content-Length` ; `HEAD` rend les en-têtes sans sonde ni processus. Le
  binaire vient de `media_config_for_state(&state).tools.ffmpeg`.
- `touch_asset` (`media.rs`) : `last_accessed_at = now` uniquement, best-effort,
  jamais bloquant (AUD-A2-005). Le stream **ne prolonge plus** `expires_at` :
  une lecture ne repousse plus le TTL de 12 h à chaque requête (comportement
  legacy corrigé) ; seule la libération d'un pin board ou une ingestion réussie
  modifient l'expiration.

### 6.4 Compression

`tower-http` ne compresse **jamais** une réponse portant `Content-Range` : les
`206` sont sûres. En revanche le prédicat par défaut de `CompressionLayer` global
n'exclut pas `video/*` / `audio/*` : une réponse `200` complète peut être
compressée (et perdre `Accept-Ranges`/`Content-Length`). Correction attendue
côté `app.rs` (prédicat excluant `/overlay/media` ou les types vidéo/audio) —
suivi en §12.1.

## 7. Board média (`/overlay/media-board/*`)

### 7.0 Sessions en lecture seule (AUD-V-003)

| Session du jeton | `GET items` / `GET ingestions` | `GET media` | `POST items` / `POST upload` | `PATCH item` | `DELETE item` |
|------------------|-------------|-------------|--------------|--------------|---------------|
| `normal` | `200` | `200`/`206` | comportement §7.2 | comportement §7.4 | comportement §7.5 |
| `invite_read_only` | `200` | `200`/`206` | **`403 read_only_session`** | **`403 read_only_session`** | **`403 read_only_session`** |

La garde `ensure_writable` est évaluée en tête des handlers d'écriture média
(`create_item`, `upload_item`, `update_item`, `delete_item`, uploads, import,
compose, édition, couverture, artwork, `say`), **avant** la validation de
`url`/`title`/`message` et avant tout accès base : une session invitée ne reçoit
ni `400` de validation, ni `404` d'identifiant, seulement le
`403 {"error":"read_only_session"}`. Le mode appliqué est celui du jeton serveur
(`overlay_clients.session_mode`) ; le mode n'étant jamais relu depuis la
requête, aucun en-tête/corps ne peut élever une session invitée en session
normale. Le flux média signé (§7.3) applique la même règle de visibilité à
partir du rôle du client signé.

Les **autres** routes overlay (queue, administration des membres et invitations,
réglages, purge) ne sont pas couvertes par cette garde : elles suivent la
matrice de droits (§5 de `admin-console-api.md`) et la session invitée y est
évaluée comme rôle `guest`. Accorder `addMedia`, `editOwnMedia` ou
`editAnyMedia` à `guest` n'ouvre donc jamais les écritures média ci-dessus,
qui restent inaccessibles à une session `invite_read_only`. Les préférences
personnelles (`PUT /overlay/media-board/items/{id}/favorite`) restent
accessibles : elles ne modifient ni le board ni la guilde.

### 7.1 `GET /overlay/media-board/items` (`media_board.rs:119`)

Query : `q`, `limit`, `offset`, `guildId`.

- `limit` : défaut 50, clamp `1..=200` (`media_board.rs:565-570`) ;
- `offset` : défaut 0, négatif ramené à 0 (`:567`) ;
- `q` : trim, max 240 caractères, insensible à la casse, filtre `contains` sur
  `title`, `message`, le nom d'auteur figé (`created_name`), le nom courant de
  l'auteur résolu et `media.sourceUrl` (`row_matches`) ;
- `guildId` : s'il est fourni et diffère de la guilde du Bearer →
  `403 {"error":"forbidden"}` (défense en profondeur) ;
- **chargement borné (AUD-A2-013)** : une requête SQL join unique
  (`load_board_rows`, `media_board_items` × `media_assets`, ordre
  `created_at DESC, id ASC`) fournit les lignes ; le filtre `q`, le `total` et
  la pagination sont calculés en mémoire, puis seuls les assets de la page
  (`≤ 200`) sont rechargés via `media_assets().get` — plus de N+1 non borné sur
  toute la guilde ni de double parcours repo+Rust ;
- réponse : `{"total": n, "limit": l, "offset": o, "items": [...]}`.

Payload d'un item (`item_payload`, `media_board.rs:1457-1480`, complété par
`list_items_payload`) :

```json
{
  "id": "<uuid>", "guildId": "…", "mediaAssetId": "<uuid>",
  "title": "…" | null, "message": "…" | null,
  "createdByName": "…" | null,
  "createdByAuthorId": "member:<uuid>" | "discord:<snowflake>" | "name:<nom>" | null,
  "createdAt": "2026-11-10T12:00:00.000Z",
  "displayDurationSec": null, "displayScalePercent": null,
  "startOffsetSec": null,
  "processing": false,
  "failed": false,
  "mediaUrl": "https://api…/overlay/media-board/media/<uuid>?clientId=…&exp=…&sig=…",
  "mediaUrlExpiresAt": 1762785600000,
  "card": { "url": "https://api…/overlay/media-board/media/<uuid image>/card?clientId=…&exp=…&sig=…",
            "version": 12345 } | null,
  "media": { "id": "<uuid>", "kind": "video", "mime": "video/mp4",
             "durationSec": 30, "width": 1280, "height": 720,
             "isVertical": false, "sizeBytes": 12345,
             "sourceUrl": "https://…", "edited": false }
}
```

`card` est la copie à la taille d'une carte de l'image que la carte montre
(§7.3 ter) : la pochette d'un audio, la miniature d'une vidéo, l'image
elle-même. `version` est la taille en octets de cette image, comme
`thumbnail.version` : elle change quand l'image est réécrite sur place. `null`
quand la carte n'a pas d'image (audio sans pochette, vidéo sans miniature,
live) ; l'overlay garde alors son affichage d'avant.

`processing` est vrai tant que l'asset est `PROCESSING` : la carte vient d'un
ajout issu d'un flux progressif (§7.2) et le média est encore en cours
d'ingestion. L'overlay affiche un bandeau « En cours… » mais laisse la lecture
possible ; le champ repasse à `false` quand la normalisation termine et que
`board.changed {change:"updated"}` est diffusé. Un asset `READY` expose
toujours `false`, jamais absent.

`failed` est vrai quand l'asset est `FAILED`. Un ajout dont le flux échoue
retire sa carte (`board.changed {change:"deleted"}`) ; une carte qui existait
avant (son média remplacé par un flux progressif, `created:false`) reste au
board et reçoit `board.changed {change:"updated"}` avec `processing:false`,
`failed:true`. Son média ne sera jamais prêt : la carte de l'overlay affiche
« Import échoué » (sans spinner, ses actions restent ; l'infobulle dit quoi
faire : « Supprime-le ou importe-le à nouveau. »), l'éditeur cesse d'attendre
et dit que l'import n'a pas abouti, le sélecteur « Ajouter un média du board »
du montage ne la propose pas. Ouvert, ce sélecteur suit la liste du board
(`livechat:items`) : un média dont l'import finit devient choisissable, avec
le fichier signé de sa fin d'import ; un média importé à nouveau attend ; un
import échoué, ou un média absent de la liste complète, quitte la liste (une
première page seule ne dit rien des médias qu'elle n'a pas). Redemandé, le
sélecteur remplace celui ouvert ; l'éditeur fermé pendant la lecture de la
liste, rien ne s'ouvre ni ne s'affiche. Échap ferme la couche du dessus, une
par appui : le menu de la timeline, le sélecteur, la question avant de
fermer, puis l'éditeur (le cadre de l'éditeur route la touche). Une liste en
cours de lecture ne s'ouvre plus après un Échap ni sous un voile (question,
message d'attente) : le voile ferme d'abord le menu et le sélecteur. L'envoi du
montage affiche un message d'attente, qui retient toutes les touches (Échap
compris) jusqu'à la réponse : rien ne change le montage pendant son envoi.
Toujours présent, `false` pour un asset `READY` ou `PROCESSING`.

`createdByAuthorId` est l'identité **stable** de l'auteur et `createdByName` son
nom **courant** : un membre et son compte Discord lié produisent une seule
identité, même si les médias ont été ajoutés sous deux pseudos différents
(`BoardAuthors`, `media_board.rs:1531-1592`). La résolution essaie le membre
enregistré à l'ajout (`created_by_member_id`), puis le membre actif dont
`discord_user_id` égale celui enregistré sur l'item (au plus un, index unique
partiel de la migration 0008), et ne retombe sur `name:<nom figé>` que si
aucun membre ne correspond. `createdByName` est alors le nom courant du membre
(`display_name`), sinon le nom figé. Le filtre « Ajouté par » du board overlay
groupe sur cette clé, pas sur le nom affiché. `createdByMemberId` et `canEdit`
ne changent pas : un média ajouté depuis Discord reste sans membre auteur et
modifiable par tout membre.

`createdAt` est en ISO-8601 UTC avec millisecondes (`to_rfc3339_opts(Millis,
true)`) : le legacy renvoyait la sérialisation JSON de `Date` (ISO), pas un
epoch — le renderer board tolère les deux (`toSafeDateLabel`).

`displayDurationSec` (images), `displayScalePercent` (toutes natures) et
`startOffsetSec` (audio/vidéo) sont des réglages **de l'item de board**, pas du
fichier : `null` signifie « comportement par défaut » (durée de la guilde,
taille naturelle, début du média) et `0` est une valeur réelle pour l'offset.
À l'ajout d'un lien, l'offset porté par l'URL (`?t=27`, `#t=1:02.5`,
`?start=12.5`, `#t=1m30s`, clés `t`, `start`, `startTime`, `time_continue`,
`time`, tous hôtes) est repris automatiquement dans `start_offset_cs` ; l'ajout
d'une lecture unique (`playOnce`) le reprend de la même façon. Un média déjà
présent dans la board conserve son offset : un nouvel ajout ne l'écrase pas, et
une image ignore l'offset.
`startOffsetSec` est mémorisé pour tous et appliqué au job envoyé aux overlays
(`resume_offset_sec` pour l'ordonnancement, `start_offset_cs` pour le seek) : la
lecture commence à cet offset, le média n'est jamais découpé et le lecteur de la
board reste intact. Le stockage est un **entier de centièmes** (`start_offset_cs`,
migration 0025) ; l'API expose des secondes décimales au centième près
(`12.34`), et le payload ajoute `startOffsetCs` (centièmes) en plus de
`startOffsetSec` (entier de compatibilité). La durée jouée suit la même règle :
le payload `play` ajoute `durationCs` (centièmes, optionnel) en plus de
`durationSec`, qui reste son plafond `ceil(durationCs / 100)` ; un serveur qui
ne connaît pas la durée exacte n'émet que `durationSec`.

`mediaUrl` est une URL **absolue** construite sur l'origine de `API_URL` pour le
client demandeur : `exp = now + 3600 s`, `mediaUrlExpiresAt = exp * 1000`.
La signature est `media_url::sign(MEDIA_URL_SECRET,
"board:{assetId}", clientId, exp)` : le préfixe `board:` rend une URL de lecture
inutilisable sur cette route, et inversement. `mediaUrl` ne contient **aucun
jeton** et s'utilise verbatim dans `src` (`<video>`/`<img>`).

`media.edited` est vrai quand l'asset a été produit par une édition
(`source_hash = upload:sha256:<hex>`) tout en gardant l'URL d'origine comme
`sourceUrl`. L'overlay s'en sert pour ne pas confondre cette carte avec le média
d'origine : réimporter l'URL crée une seconde carte avec l'original, et l'action
« Rafraîchir depuis la source » n'est pas proposée sur une carte éditée.

### 7.2 `POST /overlay/media-board/items` (`media_board.rs:189`)

Corps legacy : `{"url": "…", "title"?: "…", "message"?: "…", "forceRefresh"?: bool}`.

0. session `INVITE_READ_ONLY` → `403 {"error":"read_only_session"}` **avant
   toute validation** (aucun appel réseau, aucune lecture du corps) ; un corps
   JSON illisible (`Result<Json<CreateItemRequest>, JsonRejection>`) donne
   ensuite `400 {"error":"invalid_payload","message":"corps JSON invalide"}`
   (AUD-A2-009), jamais le `request_error` générique de la normalisation ;
1. `url` trim vide → `400 {"error":"invalid_payload","message":"url is required"}`
   (aucun appel réseau dans ce cas) ;
2. **réservation d'ingestion** : `IngestionRegistry::start(guilde, clientUuid,
   now)` crée une entrée UUID v4 `processing`. Au-delà de **20** ingestions
   `processing` pour le même client overlay →
   `429 {"error":"too_many_ingestions"}` (aucune tâche lancée) ;
3. **réponse immédiate** : `202 {"ingestionId":"<uuid>"}` ; la connexion HTTP
   n'est plus retenue par le téléchargement/transcodage. Une coupure client
   (Cloudflare 100 s, Nginx 90 s) n'annule rien ;
4. **tâche de fond** (`media_ingestion::spawn_ingestion`, `tokio::spawn`) :
   `MediaService::for_state` puis `service.ingest(Some(&url), None,
   force_refresh)` — même cache `READY`/`source_hash`, même sémaphore
   `MEDIA_MAX_CONCURRENT_INGESTIONS`, même budget cache et même
   échec (`fail` : `FAILED` + message `[CODE] …`) que `/ingest`, puis
   `complete_board_item` (dédoublonnage, quota, épinglage, insertion, auteur) ;
5. **fin de tâche** : le registre passe `ready` (`created`, `itemId`) ou `failed`
   (`error {code, message?}`), puis `media.ingestion` est envoyé à **toutes** les
   sockets du client demandeur (`AdminHub::send_to_client`). Si un item a été
   créé, `board.changed {change:"added", itemId}` est diffusé à la guilde
   (`AdminHub::broadcast_to_guild`) ;
6. codes d'échec exposés dans `media.ingestion` : `media_ingestion_failed`
   (+ message lisible, ex. quota `BOARD_STORAGE_LIMIT_REACHED`),
   `unsupported_media` (upload), `internal_error` (base/pipeline indisponible).

**Création anticipée (flux progressif normalisé)** : dès qu'une source est
planifiable par `lc_media::acquire::plan_acquisition`, le serveur ouvre un
`NormalizingSource` et crée l'item **avant** la fin du téléchargement : l'asset
passe `PROCESSING`, sa durée `mvhd` est renseignée, l'overlay lit la sortie
fragmentée normalisée pendant que la source arrive, puis
`finalize_progressive` range le fichier `READY` sans seconde normalisation
(`board.changed updated`). Les étapes 4-6 ci-dessus restent la voie des sources
que le plan d'acquisition refuse (musique TikTok, carrousel photo, manifeste
HLS, source inconnue). Une source refusée par le flux retombe silencieusement
sur l'ingestion complète.

Le flux refuse aussi :

- une page de direct (`live_page`) ;
- une vidéo plus longue que la limite de durée du serveur ;
- une source dont la durée est inconnue : sans elle, la lecture pourrait durer
  moins longtemps que le média. La durée vient du plan d'acquisition, ou de
  l'en-tête quand celui-ci la déclare (`lc_media::declared_duration` : MP4 non
  fragmenté ou avec un `sidx` complet qui couvre tout le fichier, Matroska/WebM,
  FLAC, MP3 dont le tag VBRI, Xing ou Info donne un nombre de trames non nul et
  n'annonce pas moins d'octets que ceux déjà reçus). La durée qu'ffprobe déduit
  d'un fichier incomplet n'est jamais utilisée.

À la fin du flux, le média garde l'identité de son lien (`source_url`, titre,
miniature de plateforme). Le titre trouvé pendant la lecture ne remplace pas un
titre saisi. Le média est épinglé dans le cache dès qu'une carte le montre, celle
de l'ajout ou une plus ancienne ; un item qui ferait dépasser le quota de sa
guilde est retiré (`board.changed deleted`, journalisé) et libère son média si
plus rien ne le montre, sans toucher aux items des autres guildes. Les flux qui
finissent ensemble sont contrôlés l'un après l'autre. Seul un item créé par
l'ajout peut être retiré : une carte déjà présente reste, que le flux échoue ou
que le quota soit dépassé. Une carte supprimée ou dont le média a été remplacé
pendant le flux n'est plus concernée. Si l'ajout qui a ouvert le flux échoue
alors qu'un autre ajout l'a rejoint, le flux continue pour lui ; s'il est seul,
le flux est abandonné et plus personne ne peut le rejoindre : le même lien,
ajouté à ce moment-là, attend la fin de l'abandon puis ouvre son propre flux ;
après 3 s d'attente, il passe par l'ingestion classique.

Le résultat reste consultable une heure via §7.2.1 même si aucun socket n'était
connecté au moment de la fin.

`forceRefresh` est interprété par `coerce_flag` (booléen JSON, `"true"`,
`"1"`, `"yes"`, `"on"`, casse ignorée) — parité `toBooleanFlag` legacy
(AUD-A2-014). Un bypass remplace aussi la cover : la miniature de plateforme
est redemandée (à défaut, une frame du nouveau média), l'ancienne image reste
affichée tant que la nouvelle n'est pas attachée, puis son fichier est supprimé.

### 7.2.1 `GET /overlay/media-board/ingestions`

Réponse `200` :

```json
{ "items": [
  { "ingestionId": "<uuid>", "status": "processing" },
  { "ingestionId": "<uuid>", "status": "ready", "created": true,
    "itemId": "<uuid>" },
  { "ingestionId": "<uuid>", "status": "failed",
    "error": { "code": "unsupported_media" } }
] }
```

- renvoie uniquement les ingestions du **client overlay authentifié** (même
  UUID), jamais celles d'un autre appareil de la guilde ;
- inclut les entrées `processing` et les entrées terminées depuis **moins d'une
  heure** ; les plus récentes d'abord ;
- `created`/`itemId` sont omis hors succès, `error.message` est omis quand le
  serveur n'a pas de détail ; `status` ∈ `processing` | `ready` | `failed` ;
- session invitée autorisée (lecture) ;
- but : après une reconnexion WebSocket, le board récupère un `media.ingestion`
  manqué. La purge est paresseuse (insertion/lecture), aucun timer.

### 7.2.1.1 `POST /overlay/media-board/cache` (`media_cache.rs`)

Lookup global, en lecture seule : le dialogue Ajouter demande au serveur s'il
possède déjà un média réutilisable pour l'URL, pour n'offrir « Ignorer le cache
serveur » que dans ce cas. Le client ne consulte pas la board locale : un média
ingéré par une autre guilde ou par un client ingest est vu.

- **Autorisation** : Bearer ; une session `INVITE_READ_ONLY` reçoit
  `403 read_only_session` **avant la lecture du corps**. Il faut `AddMedia` ou
  `TriggerPlayback`, puis la visibilité de la board de sa guilde (`403
  forbidden` sinon). Le lookup est global mais ne renvoie aucune métadonnée.
- **Corps** `{"url":"…"}`, limite 8 Kio ; URL trim ≤ 2 048 caractères,
  `http(s)` seulement, hôte public, sans credentials, sans résolution DNS.
  `400 invalid_payload` sinon.
- **Réponse** `200 {"cached": bool}`, jamais d'id, titre, chemin, guilde ou
  horodatage ; `Cache-Control: no-store`. L'URL n'est pas journalisée.
- **Lecture pure** : mêmes conditions qu'un cache hit (`READY`, non expiré,
  fichier présent) via `assets::is_cached`, sans repousser `expires_at` ni
  `last_accessed_at` ; une consultation ne prolonge pas la vie du média.
- Un lien court TikTok ne correspond qu'à l'asset écrit pour l'URL courte, pas
  à celui obtenu après résolution réseau (le lookup ne fait aucun réseau). Le
  rate limit IP global de l'overlay s'applique.

### 7.2.2 `/overlay/media-board/uploads` (`media_upload.rs`)

Un fichier voyage en plusieurs requêtes, pour qu'aucun corps ne dépasse la
limite d'un proxy placé devant le serveur (Cloudflare refuse plus de 100 Mo
sur son offre gratuite) :

0. `POST /overlay/media-board/uploads/lookup`, corps JSON `{sha256}` : le
   dialogue Ajouter demande si le contenu est déjà réutilisable pour sa guilde
   et si une carte le montre déjà → `200 {"cached":bool,"onBoard":bool}`. Le
   SHA-256 fait 64 caractères hexadécimaux ; la réponse ne contient aucune métadonnée.
   `cached` exige un asset `READY` non expiré dont le hash est possédé par la
   guilde (import réussi) **ou** dont l'asset est déjà sur sa board : un hash
   possédé par une autre guilde reste invisible. Session en lecture seule →
   `403 read_only_session` avant le corps ; `AddMedia` ou `TriggerPlayback`,
   puis visibilité de la board de la guilde. `Cache-Control: no-store`.
1. `POST /overlay/media-board/uploads`, corps JSON
   `{filename, size, title?, message?, contentType?, replaceItemId?, playOnce?, displayDurationSec?, sha256?, forceRefresh?}` :
   ouvre une session d'envoi → `201 {"uploadId":"<uuid>"}`. Un ajout au board
   (ni `replaceItemId`, ni `playOnce`, ni `purpose:"montage"`) exige
   `AddMedia` → `403 forbidden` sinon ; un remplacement reste une édition
   (`editOwnMedia`/`editAnyMedia`, vérifié sur l'item cible) et une lecture
   unique reste `TriggerPlayback`. Si `sha256` est
   fourni, que le cache est accessible et que `forceRefresh` est faux, le
   serveur démarre directement l'ingestion depuis l'asset en cache → `202
   {"ingestionId":"<uuid>"}` **sans session ni octets**. Le client doit accepter
   les deux réponses. `forceRefresh:true` ignore ce raccourci et demande les
   octets ; la complétion transmet le drapeau au service, qui ne réutilise pas
   `find_reusable` et repasse par le pipeline.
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
| `sha256` fourni mais pas 64 hex (ouverture ou lookup) | 400 | `{"error":"invalid_payload",…}` |
| `size` absent ou nul (ouverture) | 400 | `{"error":"invalid_payload",…}` |
| `size` > `MEDIA_MAX_SIZE_MB` (2048 Mo par défaut), avant tout octet | 413 | `{"error":"payload_too_large","maxBytes":…}` |
| `replaceItemId` hors de la guilde ou invalide / droit d'édition absent (ouverture) | 404 / 403 | `item_not_found` / `forbidden` |
| Ajout au board sans `replaceItemId`/`playOnce`/montage et `AddMedia` absent (ouverture) | 403 | `{"error":"forbidden",…}` |
| session `invite_read_only` (avant lecture du corps) | 403 | `{"error":"read_only_session"}` |
| 8 sessions déjà ouvertes par le client | 429 | `{"error":"too_many_uploads"}` |
| `offset` absent | 400 | `{"error":"invalid_payload",…}` |
| `offset` différent des octets reçus (la session continue) | 409 | `{"error":"upload_offset_mismatch","received":…}` |
| partie en cours sur la même session | 409 | `{"error":"upload_busy"}` |
| partie > 90 Mio (fin de session) | 413 | `{"error":"part_too_large","maxBytes":…}` |
| plus d'octets que `size` (fin de session) | 400 | `{"error":"invalid_payload",…}` |
| complétion avant `size` octets (fin de session) | 400 | `{"error":"invalid_payload",…}` |
| session inconnue, terminée ou d'un autre client | 404 | `{"error":"upload_not_found"}` |
| 20 ingestions `processing` déjà actives (complétion, ou ouverture prise dans le cache) | 429 | `{"error":"too_many_ingestions"}` |
| base/service indisponible | 500/503 | `{"error":"internal_error"}` / `database_unavailable` |
| fichier complet | 202 | `{"ingestionId":"<uuid>"}` |

- `title` par défaut = nom de fichier sans extension ; `title`/`message` tronqués
  aux limites du board ;
- `sha256` n'est qu'une **preuve de contenu** fournie par le client : le serveur
  ne fait jamais confiance à un hash seul. Un import réussi enregistre
  `(guild_id, source_hash)` dans `guild_upload_cache` (migration 0023) ; le
  lookup n'expose `cached:true` que si la guilde possède ce hash ou si l'asset
  est déjà sur sa board. Un hash possédé par une autre guilde et absent de la
  board reste `cached:false`. `onBoard` est calculé sur les items de la guilde.
- un `sha256` valide et accessible sans `forceRefresh` démarre l'ingestion
  depuis l'asset déjà `READY` : `202 {"ingestionId"}` immédiat, aucune session
  d'upload, aucun octet. Si l'asset disparaît avant l'ingestion, elle échoue
  avec `media.ingestion {ok:false, error:{code:"cache_miss"}}` : le client
  renvoie les octets. Le même contenu peut ensuite être ajouté à une autre
  guilde si elle possède le hash ou si la carte y est déjà.
- `forceRefresh:true` ne consulte pas ce raccourci et force le pipeline à
  réingérer les octets ; `ingest_file_with_cache` transmet le drapeau à
  `ingest_local`, qui saute `assets::find_reusable`. Le cache reste global mais
  l'autorisation de réutilisation reste par guilde.
- mêmes étapes que §7.2 après l'ingestion (registre, `202`, quota 20,
  dédoublonnage, quota board, épinglage, `media.ingestion`, `board.changed`) ;
  le cache upload utilise `upload:sha256:<hex>` et
  `media_assets.source_url = upload:<filename>` ;
- un type non supporté est signalé asynchronement par
  `media.ingestion {ok:false, error:{code:"unsupported_media"}}` (le type n'est
  connu qu'après le sniffing) ;
- `replaceItemId` (facultatif) : le fichier envoyé **remplace le média** de cet
  item au lieu de créer un item (éditeur d'image du board, « Remplacer
  l'original »). Vérifié **à l'ouverture**, avant tout octet. `title`/`message`
  sont alors ignorés. Résultat : `media.ingestion {ok:true, created:false,
  itemId:<l'item>}` puis `board.changed {change:"updated"}` (voir §7.2.3 pour
  les règles du remplacement).

**Lecture avant la fin de l'envoi** (`media_upload_stream.rs`) : un ajout au
board ou une lecture unique d'une vidéo ou d'un son démarre sur les overlays
pendant l'envoi, déjà au bon volume. Les images, les remplacements, les sources
de montage et `forceRefresh` gardent la voie ordinaire.

1. L'ouverture lance une tâche qui regarde le fichier grandir toutes les 250 ms.
   Le fichier est lu depuis son début ; un fichier illisible ainsi (`moov` à la
   fin, courant sur les vidéos de téléphone) garde la voie ordinaire.
2. La **règle de départ** (`lc_media::upload_pace`) doit passer, car un départ
   trop tôt fige tous les overlays. `D` durée, `S` taille, `B` octets reçus,
   `silence` plus long moment sans octet (2 s au moins), `vitesse` la plus basse
   entre la moyenne et les 10 dernières secondes :
   `((S − B) / vitesse + silence) × 1,25 + 3 s ≤ D / 2` (le reste arrive à
   temps) et `silence × 1,25 + 3 s ≤ (B / S) × D / 2` (ce qui est là couvre le
   prochain silence). Aucune place de conversion n'est prise avant.
3. Le flux normalisé s'ouvre sur le fichier sous la clé provisoire
   `upload:pending:<uploadId>`. La règle est vérifiée une seconde fois, puis la
   carte ou la lecture est créée. La conversion **emprunte** le fichier : si elle
   échoue avant `complete`, l'envoi continue par la voie ordinaire ; si elle
   échoue après, le fichier reçu est converti une seconde fois dans le même asset,
   avec la même carte.
4. `complete` donne au flux sa vraie clé `upload:sha256:<hex>` et répond dans
   `media.ingestion` avec la carte déjà créée. Un asset mort qui a déjà cette
   clé (en échec, ou prêt mais expiré) la perd. Si un asset vivant l'a, la carte
   passe sur lui ; si la board le montre déjà, la carte est rendue
   (`created:false`). Une lecture unique continue sans changement.
5. Si la règle n'est jamais passée pour un fichier lisible, `complete` ouvre le
   même flux sur le fichier complet, sans attendre la conversion entière.
6. Un envoi annulé, en erreur ou refusé arrête le flux comme un téléchargement
   raté : lecture en échec, carte retirée. Un envoi déjà lu qui ne reçoit plus
   rien pendant 30 s + deux fois son plus long silence avant le départ arrête
   seulement sa lecture, avant que les overlays ne se figent : s'il reprend,
   `complete` prend la voie ordinaire, et le fichier n'est pas reconverti dans
   l'asset arrêté.

Une partie gardée entière par un proxy (Nginx Proxy Manager le fait par défaut)
arrive en un bloc : la lecture démarre seulement plus tard. L'overlay envoie des
parties d'environ 2 s pour cette raison (`docs/rust/overlay-bridge.md`).

### 7.2.3 `POST /overlay/media-board/items/{itemId}/edit` (`media_edit.rs:edit_item`)

Édition ffmpeg de l'audio ou de la vidéo d'un item (les images sont éditées
dans le board, puis renvoyées par `upload`). Corps JSON :

```json
{ "replace": false, "title": "Chat (court)", "recipe": { "segments": [[1.5, 4]], "speed": 2 } }
```

- `recipe` (objet obligatoire, tous les champs facultatifs, champs inconnus
  ignorés) — `lc_media::edit::EditRecipe` :

  | Champ | Valeurs | Effet |
  |-------|---------|-------|
  | `segments` | `[[début, fin], …]` en secondes de la source, croissants, sans recouvrement, 50 au plus | plages gardées ; vide = tout |
  | `speed` | 0,25 à 4 (défaut 1) | vitesse (`setpts` + `atempo` chaînés) |
  | `volume` | 0 à 3 (défaut 1) | gain linéaire |
  | `mute` | booléen | vidéo : retire la piste son |
  | `fadeInSec`, `fadeOutSec` | 0 à 10 | fondus du son, et de l'image pour une vidéo, calculés sur la durée de sortie |
  | `reverse` | booléen | lecture à l'envers (sans limite de durée ; une vidéo de plus de 5 s est inversée par morceaux) |
  | `crop` | `{x, y, width, height}` en fractions de l'image source, 2 % par côté au moins | recadrage, appliqué **avant** la rotation |
  | `rotate` | 0, 90, 180, 270 | rotation horaire |
  | `flipH`, `flipV` | booléens | miroirs appliqués à l'image **tournée** |
  | `output` | `same` (défaut), `audio`, `gif` | `audio` : MP3 extrait d'une vidéo ; `gif` : GIF animé (12 i/s, 480 px de large au plus, 60 s au plus) |

  Ordre de l'image : recadrage → rotation → miroirs. Sortie vidéo : MP4
  H.264 yuv420p + AAC, que le normaliseur copie sans réencoder ; sortie audio :
  MP3 192 kb/s, ingérée **sans** nouvelle passe `loudnorm` (le volume réglé est
  conservé) ; un GIF exporté reste une image.
- `replace` (défaut `false`) : `false` ajoute le résultat comme **nouvel item**
  (`title` du corps, ≤ 240 caractères, sinon « <titre d'origine> (édité) » ;
  message copié de l'original) ; `true` **remplace le média** de l'item, qui
  garde son id, son titre, son message, son auteur, sa date, ses favoris et son
  image. Un remplacement doit produire le même type de média (`output:"same"`).
- gardes, dans l'ordre : session invitée → `403 read_only_session` ; corps
  invalide → `400 invalid_payload` + `message` ; item hors de la guilde →
  `404 item_not_found` ; `replace:true` sans le droit de modifier l'item, ou
  copie sans le droit d'ajouter un média → `403 forbidden` ; média absent →
  `404 media_not_found` / `media_not_found_on_disk` ; recette incompatible avec
  le média (plage hors durée, image, sortie réservée à la vidéo…) →
  `400 invalid_payload` + `message` (en anglais) ; `429 too_many_ingestions` ;
- réponse `202 {ingestionId}` ; la route garde le timeout ordinaire. La tâche
  de fond sonde le fichier (la recette est revalidée sur la durée réelle),
  prend un permis d'ingestion pendant ffmpeg, écrit dans un dossier temporaire
  toujours supprimé, puis ingère le résultat (`upload:sha256:<hex>`,
  `source_url = upload:<titre>.<ext>`) ;
- résultat : copie → `media.ingestion {ok:true, created:true, itemId}` +
  `board.changed added` ; remplacement → `media.ingestion {ok:true,
  created:false, itemId:<l'item>}` + `board.changed updated` ; échec →
  `media.ingestion {ok:false, error:{code:"media_ingestion_failed", message}}` ;
- règles du remplacement (aussi pour `upload?replaceItemId=`) : même type de
  média que l'original ; refus si un autre item de la guilde montre déjà le
  média obtenu ; quota du board vérifié sur la différence de taille ; le nouvel
  asset est épinglé et l'ancien retrouve l'échéance du cache s'il n'est plus
  montré par aucun item (même transaction que la mise à jour de l'item). Quand
  l'ancien média venait d'une URL `http(s)`, cette URL est recopiée sur le
  nouvel asset : l'identité reste `upload:sha256:<hex>`, mais la carte garde sa
  source et `media.edited` passe à `true`. Un fichier importé localement n'a pas
  d'URL à conserver.

### 7.3 `GET`/`HEAD /overlay/media-board/media/{assetId}` (`media_board.rs:get_media`)

- **aucun Bearer, aucun `?token=`** : seuls `clientId`, `exp` et `sig` sont lus
  (paramètres absents/mal formés, mauvais secret ou signature invalide →
  `403 media_url_invalid`) ;
- `exp` dépassée → `403 media_url_expired` ; `exp` au-delà de
  `now + MEDIA_URL_TTL_MAX_SEC` (24 h) → `403 media_url_invalid` ;
- client inconnu ou révoqué → `403 media_url_invalid` ;
- rôle du client (membre rattaché, sinon mode de session) : un invité dont la
  guilde interdit le board → `403 forbidden` ;
- l'item `(guilde du client, asset)` doit exister (`get_by_guild_and_asset`)
  sinon `404 media_not_found` (pas de fuite inter-guilde) ;
- asset `READY` et non expiré sinon `404 media_not_found` ;
- fichier résolu/confiné sinon `404 media_not_found_on_disk` ;
- partage le streaming `serve_file` (`Range` → `206`, `HEAD`), sans
  `touch_asset`.

### 7.3 bis `GET`/`HEAD /overlay/media-board/media/{assetId}/audio` (`media_audio.rs:get_media_audio`)

Le son seul d'un média du board, pour la soundboard, qui le lit en flux HTTP à
l'appui du raccourci, sans rien garder sur disque ni en mémoire. Aucun fichier
n'est stocké en plus côté serveur.

- **mêmes contrôles que §7.3**, dans le même ordre et avec les mêmes refus
  (`media_board.rs:authorize_board_media`, partagé) : la signature est celle
  de l'URL média (`board:{assetId}`), donc le `sig` de `mediaUrl` vaut ici pour
  le même client et la même `exp` ; aucun nouvel espace de signature ;
- **audio** (MP3 du pipeline) : le fichier tel quel, exactement comme §7.3
  (`Range` → `206`, `HEAD`, `Accept-Ranges: bytes`, `Cache-Control: private,
  max-age=…, immutable`) ;
- **vidéo** avec un son (`media_assets.has_audio = 1`) : sa première piste
  audio en ADTS, écrite par ffmpeg pendant qu'il lit le fichier et envoyée au
  fur et à mesure (`Body::from_stream`) : `200`, `Content-Type: audio/aac`,
  `Accept-Ranges: none`, `Cache-Control: no-store`, sans `Content-Length` ;
  `Range` est ignoré (toujours depuis le début). `HEAD` répond ces en-têtes
  sans lancer ffmpeg ;
- vidéo sans son ou pas encore sondée (`has_audio` à `0` ou `NULL`), image,
  live → `404 media_not_found`, comme un média introuvable ; ffmpeg introuvable
  ou piste illisible → `500 internal_error`.

Commande (binaire `FFMPEG_BINARY`, comme le reste du pipeline) :

```text
ffmpeg -hide_banner -nostdin -loglevel error -i <fichier> -map 0:a:0 -vn -sn -dn -c:a copy -f adts pipe:1
```

Toute vidéo que le pipeline rend `READY` porte de l'AAC
(`lc_media::transcode::plan_video` : un fichier ou une piste copiés doivent
déjà être en AAC, tout le reste est encodé en AAC ; le pipeline progressif et
l'éditeur encodent aussi en AAC) : la piste est donc **copiée**, sans
décodage. Le serveur ne stocke pas le codec audio d'un asset, et sonder le
fichier à chaque appui retarderait chaque son ; un fichier hors de cette règle
(stocké par un ancien pipeline, profil AAC que l'ADTS ne porte pas) fait
refuser le muxer ADTS avant tout octet. La réponse attend donc les premiers
octets de ffmpeg : si la copie se termine sans en écrire, la piste est
**réencodée** (`-c:a aac -b:a 192k -f adts`), et seulement dans ce cas.

Le processus vit dans le corps de la réponse (`kill_on_drop`) : un client qui
se déconnecte (Stop de l'utilisateur) le tue. Comme les fenêtres d'un média
prêt, l'extraction ne prend aucun créneau (copier une piste ou encoder de
l'audio n'utilise pas NVENC, seule ressource bornée). Le chemin est sous
`/overlay/media-board/media/` : pas de timeout de requête (`app.rs:
timeout_scope`) ; `audio/aac` n'est jamais compressé
(`app.rs:compression_predicate`) ; le limiteur le compte dans le budget média
(`rate_limit.rs:is_media_request`).

### 7.3 ter `GET`/`HEAD /overlay/media-board/media/{assetId}/card` (`media_card.rs:get_media_card`)

L'image d'un média réduite à la taille d'une carte du board. Une carte fait
environ 232 px de large, alors que l'image qu'elle montre est le média
lui-même (jusqu'à 1800 px de côté) ou la miniature d'une vidéo (640 à
1280 px). Un navigateur garde chaque image dessinée à sa taille d'origine : sur
un board de 285 cartes, 461 Mio d'images décodées pour 33 Mio affichés, et un
processus GPU de l'overlay qui montait à 1 Go après un défilement complet.

- **mêmes contrôles que §7.3** (`authorize_board_media`) : la signature est
  celle de l'URL média de l'image (`board:{assetId}`), aucun nouvel espace ;
- **image** qui a plus de pixels qu'une carte (384 × 240, ou taille inconnue) :
  sa copie de 384 × 240, remplie puis rognée autour du centre comme le fait
  `object-fit: cover`, première image d'une image animée. `image/jpeg` pour un
  JPEG, `image/png` pour tout le reste (la transparence est gardée). Servie
  comme le média (`Range`, `HEAD`, `Cache-Control: private, max-age=…,
  immutable`) ;
- **image pas plus grande qu'une carte**, ou dont la copie ne peut pas être
  faite (ffmpeg introuvable, fichier illisible) : l'image elle-même, exactement
  comme §7.3. Une carte ne reste jamais vide parce que sa copie a échoué ;
- vidéo, audio, live → `404 media_not_found` : leur carte montre leur
  miniature ou leur pochette, qui est une image avec son propre asset.

Commande (`lc_media::card_picture::build_card_args`, 15 s au plus) :

```text
ffmpeg -y -hide_banner -nostdin -v error -i <image> -an -sn -dn -frames:v 1 -vf scale=384:240:force_original_aspect_ratio=increase:flags=lanczos,crop=384:240 -q:v 4 -f mjpeg <copie>
```

(`-c:v png -f image2` à la place de `-q:v 4 -f mjpeg` pour une copie PNG.)

La copie est faite à la première demande et gardée dans
`<MEDIA_STORAGE_DIR>/cards/<assetId>-<taille>-<date>.<ext>` : la taille et la
date sont celles du fichier source, donc une image réécrite sur place (la
miniature choisie dans l'éditeur) reçoit une nouvelle copie. Elle est écrite à
côté puis renommée. Quatre copies au plus sont faites en même temps
(`media_card.rs:CARD_RUNS`) : un board ouvert pour la première fois demande
toutes ses cartes d'un coup. Le dossier `cards/` est à part du stockage : la
purge des orphelins ne regarde que les fichiers de la racine ; elle supprime
les copies qui n'ont pas été réécrites depuis 30 jours
(`lc_media::card_picture::sweep_card_cache`, compteur `card_files` du log
« purge média terminée »). Le limiteur compte la route dans le budget média.

Le board reçoit l'URL dans `card` (§6.1) et l'overlay la charge pour ses cartes
(`web/app/core/detail-drawer.js:cardPicture`) ; la fenêtre de détail garde les
images entières.

### 7.4 `PATCH /overlay/media-board/items/{itemId}` (`media_board.rs:428`)

- session `INVITE_READ_ONLY` → `403 {"error":"read_only_session"}` (avant la
  validation du corps et la lecture de l'item) ;
- corps JSON illisible → `400 {"error":"invalid_payload","message":"corps JSON
  invalide"}` (AUD-A2-009, `Result<Json<Value>, JsonRejection>`) ;
- corps JSON objet ; sans aucun champ reconnu (`title`, `message`,
  `artworkOnOverlay`, `displayDurationSec`, `displayScalePercent`,
  `startOffsetSec`) → `400 {"error":"invalid_payload"}` ;
- `title`/`message` absents → conservés ; `null`/chaîne vide → effacés
  (`normalize_optional_text` :651 ; parité `hasOwnProperty` +
  `toNonEmptyString`) ;
- `artworkOnOverlay` : booléen attendu, sinon `400` ;
- `displayDurationSec` : image seulement, entier `1..=600`, ou `null` pour
  effacer ; sur une autre nature → `400` ;
- `displayScalePercent` : entier `10..=1000`, ou `null` pour effacer, toutes
  natures ;
- `startOffsetSec` : audio/vidéo seulement, nombre `≥ 0` avec au plus deux
  décimales (centièmes, arrondi au centième le plus proche), ou `null` pour
  effacer ; si la durée de l'asset est connue, l'offset doit être strictement
  inférieur à cette durée, et `0` reste une valeur réelle ; sur une image →
  `400` ;
- item inconnu ou d'une autre guilde → `404 {"error":"item_not_found"}` ;
- après une mise à jour effective, `board.changed {change:"updated", itemId}`
  est diffusé à toutes les sockets de la guilde ;
- réponse `{"updated":true,"item":{"id","title","message","artworkOnOverlay",
  "displayDurationSec","displayScalePercent","startOffsetSec"}}`.

### 7.5 `DELETE /overlay/media-board/items/{itemId}` (`media_board.rs:500`)

- session `INVITE_READ_ONLY` → `403 {"error":"read_only_session"}` (avant la
  validation de l'identifiant) ;
- id invalide ou item d'une autre guilde → `200 {"deleted":false}` (parité
  legacy : pas de 404 sur delete) ;
- suppression **transactionnelle** (`delete_item_and_release`) : `DELETE` de
  l'item `(id, guilde)`, `COUNT(*)` des références board restantes, puis si 0
  `UPDATE media_assets SET last_accessed_at, expires_at = now +
  MEDIA_CACHE_TTL_HOURS` — le tout dans une transaction SQLite, fin des
  comptages non transactionnels (AUD-A2-013) ;
- si la suppression a eu lieu, `board.changed {change:"deleted", itemId}` est
  diffusé à la guilde ;
- réponse `{"deleted": bool}`.

### 7.6 Erreurs media board (récapitulatif)

| Statut | Corps | Cas |
|--------|-------|-----|
| `202` | `{"ingestionId":"<uuid>"}` | ingestion acceptée (`POST items`, `POST upload`) |
| `400` | `{"error":"invalid_payload",…}` | `url`/`filename` manquant, `title`+`message` absents, JSON illisible, corps vide |
| `401` | `{"error":"unauthorized"}` | Bearer absent/invalide/révoqué |
| `403` | `{"error":"forbidden"}` | `guildId` query ≠ guilde du Bearer |
| `403` | `{"error":"read_only_session"}` | **écriture (`POST`/`PATCH`/`DELETE`) avec une session `invite_read_only`** |
| `404` | `{"error":"item_not_found"}` / `media_not_found` / `media_not_found_on_disk` | item/asset/fichier absent |
| `413` | `{"error":"payload_too_large"}` | upload > `MEDIA_MAX_SIZE_MB` |
| `429` | `{"error":"too_many_ingestions"}` | 20 ingestions `processing` déjà actives pour ce client |
| `500`/`503` | `internal_error` / `database_unavailable` | erreur interne/base |

Les échecs d'ingestion (`media_ingestion_failed`, `unsupported_media`,
`internal_error`) ne sont plus des réponses HTTP : ils arrivent dans
`media.ingestion`, avec un code REST/WS commun produit par
`media_service_error_payload` / `upload_service_failure`.

### 7.7 Soundboard personnelle (`/overlay/soundboard/*`, `soundboard.rs`)

Chaque membre a sa soundboard, une par guilde : **tous** les médias du board de
sa guilde qui ont un son (un audio, une vidéo avec une piste audio), d'office et
sans rien ajouter ; un média ajouté au board y apparaît tout seul. Le membre les
range en catégories, chacun avec son volume (`0..=200` %, 100 par défaut) et un
raccourci global facultatif ; chaque catégorie peut avoir un raccourci « son
aléatoire ». L'overlay les joue en local (micro et casque), jamais par la file
de la guilde : aucune nouvelle `Action`, `ViewBoard` suffit. Comme les favoris,
ce que le membre a réglé est stocké ici et le suit sur tous ses appareils (tables
`soundboard_*`, migration 0031).

Un média a un son quand `media_assets.has_audio` vaut `1` (migration 0032) :
le pipeline l'inscrit quand le fichier devient prêt (toujours pour un audio,
jamais pour une image, selon la piste audio pour une vidéo), et une passe au
démarrage sonde une fois les vidéos stockées avant la migration
(`media::backfill`). Une image, une vidéo muette, un live et une vidéo pas
encore sondée ne sont **pas** proposés.

Un son que le membre n'a jamais réglé a les valeurs par défaut (sans catégorie,
100 %, sans raccourci) et vient après ceux qu'il a réglés ou placés, dans
l'ordre du board (le plus récent d'abord). Régler un son (`PUT`) ne le déplace
pas : les sons non réglés qui le précèdent gardent aussi leur place. Un son ne
quitte jamais la soundboard (il n'y a pas de route pour le retirer) : le
remettre sans catégorie se fait par un `PUT` sans `categoryId`.

- `GET /overlay/soundboard` →
  `{guildId, categories:[{id,name,position,randomAccelerator}],
  entries:[{itemId,categoryId,position,volume,accelerator,item}],
  limits:{entries:500,categories:50}}`, dans l'ordre du membre. `item` résume
  l'item du board : `{title, kind, assetId, durationSec, processing, failed,
  mediaUrl, mediaUrlExpiresAt, audioUrl, artwork:{url,width,height}|null,
  favorite}` ; `mediaUrl` est signé pour l'appareil appelant exactement comme
  la liste du board. `audioUrl` est la même URL signée (même `exp`, même `sig`)
  sur `…/media/{assetId}/audio` (§7.3 bis), pour un audio comme pour une
  vidéo : l'overlay y lit le son en flux quand son raccourci est pressé (le
  MP3 tel quel, ou la piste AAC d'une vidéo sans son image) et n'en garde
  rien. Comme sur le board, `processing` vaut l'asset `PROCESSING` et `failed`
  l'asset `FAILED` : les routes média refusent un asset qui n'est pas `READY`,
  l'overlay montre donc le son « en préparation » ou le compte à part
  (« 1 import échoué ») sans le demander ; sa touche dit « Import échoué »,
  comme la carte du board, et garde « Indisponible ici » pour un fichier que
  cet appareil n'a pas su lire. `position` est le rang du
  son dans la liste ; `limits` ne borne que les catégories (`{categories:50}`).
- `PUT /overlay/soundboard/entries/{itemId}` `{categoryId?, volume?,
  accelerator?}` écrit **tous** les réglages du son : un champ absent prend sa
  valeur par défaut. Le son garde sa place dans la liste, les sons non réglés
  qui le précèdent aussi (ils reçoivent leur ligne, aux valeurs par défaut) ;
  seul `PUT …/order` le déplace.
- `POST …/categories` `{name, randomAccelerator?}` ; `PATCH
  …/categories/{id}` `{name?, randomAccelerator?}` (absent = conservé,
  `randomAccelerator: null` efface) ; `DELETE …/categories/{id}` laisse ses
  sons sans catégorie.
- `PUT /overlay/soundboard/order` `{categories:[id], entries:[itemId]}` : les
  deux listes doivent nommer exactement les catégories du membre et les sons
  que `GET` liste (tous ceux du board qui ont un son), chacun une fois. Tous
  les sons nommés reçoivent leur place.
- Un nom de catégorie fait 1 à 64 caractères après `trim`, un raccourci aussi ;
  aucun caractère de contrôle. Un raccourci est comparé sans la casse ASCII et
  unique par membre sur les sons et les catégories.

Erreurs, dans l'ordre des contrôles :

| Statut | Code | Cas |
|--------|------|-----|
| `401` | `unauthorized` | Bearer absent ou invalide |
| `403` | `read_only_session` | écriture d'une session invitée, avant tout autre contrôle |
| `403` | `member_required` | appareil sans membre, ou invité qui lit |
| `403` | `forbidden` | `ViewBoard` refusé au rôle (ou invités sans board) |
| `404` | `item_not_found` / `category_not_found` | item hors du board de la guilde, catégorie d'un autre membre ou inconnue |
| `400` | `invalid_payload` | JSON illisible, volume hors `0..=200`, nom ou raccourci vide, trop long ou avec contrôle, identifiant malformé dans le corps |
| `422` | `not_audible` | l'item n'a pas de son : image, vidéo muette, live, vidéo pas encore sondée |
| `409` | `accelerator_taken` / `category_name_taken` | raccourci ou nom déjà pris chez ce membre |
| `409` | `order_mismatch` | l'ordre ne nomme pas exactement les catégories et sons du membre |
| `409` | `soundboard_categories_full` | 50 catégories |

Chaque écriture acceptée envoie `soundboard.changed {guildId}` aux appareils
actifs du membre, et à personne d'autre (`AdminHub::send_to_overlay_clients`,
appareils lus au moment de l'envoi) ; une suppression de catégorie sans effet
n'envoie rien. Un média qui entre au board ou en sort change toutes les
soundboards de la guilde : le `board.changed` habituel suffit à l'overlay pour
recharger.

## 8. Configuration utilisée

Les variables sont validées par `crate::config::Config` (aucune copie locale,
`Config::from_pairs`) :

| Variable | Utilisation dans `/overlay` |
|----------|------------------------------|
| `API_URL` | `apiBaseUrl` renvoyé par l'appairage (`api_origin()`) |
| `MEDIA_URL_SECRET` | vérification HMAC du média signé ; absent → `403 media_url_invalid` + warn |
| `MEDIA_STORAGE_DIR` | confinement des fichiers ; répertoire du `MediaPipeline` |
| `MEDIA_CACHE_TTL_HOURS` | libération de l'expiry à la suppression board (`now + TTL`) ; une lecture média ne prolonge plus l'expiration |
| `MEDIA_BOARD_MAX_TOTAL_MB` | quota de la board (`media.ingestion` `media_ingestion_failed`, détail `BOARD_STORAGE_LIMIT_REACHED`) |
| `PAIRING_CODE_TTL_MINUTES` | (création admin des codes, Phase 7b ; pas ce module) |
| `MEDIA_URL_TTL_SEC` | (validation config ; le TTL effectif de l'URL est calculé par le hub) |

## 9. Réutilisation par le hub WebSocket (Phase 4b)

Le hub doit générer les URLs média signées sans dupliquer la logique :

```rust
// apps/lc-server/src/http/overlay/media.rs:194
pub fn sign_media_url(
    secret: &[u8],
    api_url: &str,
    asset_id: &MediaAssetId,
    client_id: &OverlayClientId,
    exp_sec: u64,
) -> Result<String, crate::media_url::MediaUrlError>;
```

- ré-exporté comme `crate::http::overlay::sign_media_url` (`mod.rs:63`) ;
- produit exactement le format du §6.1 et délègue la signature à
  `crate::media_url::sign` (module partagé du Lead — pas de HMAC dupliqué) ;
- `exp_sec` se calcule via `crate::media_url::expiry_for(kind, duration_sec,
  now_sec)` ;
- testé en aller-retour signé/vérifié (`tests.rs`,
  `sign_media_url_matches_protocol_v2_format_and_verifies`) : c'est le contrat
  que le hub peut réutiliser tel quel.

## 10. Écarts assumés avec le legacy

| # | Écart | Raison / mitigation |
|---|-------|---------------------|
| 1 | `?token=` **entièrement supprimé** ; Bearer obligatoire pour le CRUD board, URL signée (`board:` namespace) pour le flux binaire | protocole v2 §9 ; les balises `<video>`/`<img>` n'ont pas d'en-tête possible, elles utilisent le `mediaUrl` signé porté par chaque item (§7.1/§7.3). Les mutations restent soumises à la garde `invite_read_only` (§7.0) |
| 2 | `GET /overlay/config` supprimé | protocole v2 ; config locale overlay (Tauri) |
| 3 | Ingestion média du board **asynchrone** : `202 {ingestionId}`, travail dans une tâche `tokio::spawn` détachée de la connexion HTTP | plus de coupure proxy (Cloudflare 100 s / Nginx 90 s) qui annule la conversion ; registre partagé, plafond de 20 `processing` par client, rattrapage via `GET /ingestions`, notification `media.ingestion` (AUD-V2-S-003, AUD-A2-006/007). L'ingestion reste déléguée à `MediaService` (cache, sémaphore, budget, échec `fail`, nettoyage) |
| 4 | Une lecture `/overlay/media` **ne prolonge plus** `expires_at` (seul `last_accessed_at` est touché) | AUD-A2-005 : le legacy repoussait le TTL de 12 h à chaque requête, gonflant la rétention. Seules l'ingestion, le pin board et la libération de pin modifient l'expiration |
| 5 | Troncature titre/message/nom par **caractères Unicode** (`chars`) | le legacy JS tronquait par unités UTF-16 ; écart uniquement sur paires de substitution (emoji) — bénin, plus correct |
| 6 | `createdAt` ISO-8601 ms via `to_rfc3339_opts` | même format observable que `Date.toJSON()` |
| 7 | `protocolVersion` additif dans la réponse d'appairage | permet au client de refuser un serveur incompatible avant WS |
| 8 | Révocation des clients même `(guilde, label)` conservée ; modes depuis le code persisté | parité legacy |
| 9 | `sessionMode` du corps d'appairage ignoré | sécurité : un client ne s'auto-attribue pas une session normale |
| 10 | `delete` renvoie toujours `200 {deleted}` (jamais 404) | parité legacy |
| 11 | Compression possible des réponses média `200` | `app.rs` (Lead) doit exclure `/overlay/media` du `CompressionLayer` — cf. §12.1 |
| 12 | Mutations media-board **refusées** en session `invite_read_only` (`403 read_only_session`) | AUD-V-003 : le legacy ne vérifiait pas le mode sur les écritures ; le protocole v2 §9 réserve l'invite à la lecture. Garde serveur ajoutée (`media_board::ensure_writable`, §7.0) ; les `GET` restent autorisés selon la règle de visibilité du rôle |
| 13 | JSON illisible → `400 {"error":"invalid_payload"}` dédié (et non `request_error` générique) | AUD-A2-009 : `Result<Json<…>, JsonRejection>` sur pair/board ; l'authentification et la garde read-only restent évaluées avant le refus de corps |

## 11. Tests

`apps/lc-server/src/http/overlay/tests.rs` — base SQLite en mémoire
(`Db::open_in_memory`), horloge figée `FixedClock` (2026-11-10T12:00:00Z),
routeur **complet** via `crate::app::router` (middlewares réels) et
`tower::ServiceExt::oneshot`. État : la suite complète
`cargo test -p lc-server --lib` passe à **863 passed, 13 ignored**.

| Test | Couverture |
|------|------------|
| `pair_consume_creates_client_and_returns_legacy_payload` | 200, token 64 hex, hash stocké, code à usage unique |
| `pair_consume_rejects_missing_and_expired_codes` | 400 `invalid_payload`, 404 code expiré |
| `pair_consume_honors_invite_read_only_and_default_label` | mode invité, label `Overlay-User`, `authorName` null |
| `pair_consume_revokes_previous_client_with_same_label` | révocation même libellé |
| `pair_consume_invite_requires_a_display_name_without_consuming` | 400 `display_name_required`, `use_count` inchangé, puis 200 avec pseudo |
| `pair_consume_pair_code_falls_back_to_the_discord_author` | pseudo + avatar = auteur Discord du `/pair-code` |
| `pair_consume_personal_pair_code_uses_the_discord_identity` | `/pair-code` personnel : identité Discord, membre lié qui suit Discord, pseudo saisi ignoré |
| `pair_consume_personal_pair_code_reuses_the_linked_member` | même compte Discord : même membre, rôle conservé, deux appareils |
| `pair_consume_read_only_invitation_never_uses_its_author` | code invité : pseudo exigé, membre non lié |
| `pair_consume_pair_code_without_any_name_is_refused_without_consuming` | 400, `used_at` reste null |
| `pair_consume_device_code_needs_no_display_name` | code « appareil » : membre existant, aucun nom requis |
| `pair_consume_admin_pairing_code_grants_admin` | `grants_admin` → rôle `admin` |
| `signed_media_serves_file_with_legacy_headers_and_range` | 200 + en-têtes legacy, HEAD, 206 `bytes=2-5`, 416 `bytes */16`, absence de compression sur 206 |
| `signed_media_rejects_bad_signature_expiry_and_missing_params` | params absents, sig falsifiée, exp malformé/expiré, asset inconnu |
| `signed_media_rejects_revoked_client_and_expired_asset` | client révoqué → 403, asset expiré → 404 |
| `signed_media_missing_or_escaped_file_is_rejected` | fichier absent / hors `MEDIA_STORAGE_DIR` → 404 |
| `media_board_requires_bearer_token_only` | 401 sans Bearer, `?token=` seul → 401, `guildId` étranger → 403 |
| `media_board_lists_filters_and_paginates` | ordre, payload media, `mediaUrl`/`mediaUrlExpiresAt`, GET signé + Range 206, filtres `q`, pagination, clamps 1..=200 |
| `media_board_patch_and_delete_semantics` | validation corps, conservation/effacement, isolation guilde, delete idempotent |
| `media_board_create_rejects_missing_url_without_network` | 400 `url is required`, aucun réseau |
| `media_board_media_requires_a_valid_signed_url` | params absents, Bearer seul, `?token=`, sig falsifiée, signature de lecture, exp expirée, client révoqué → 403 |
| `media_board_media_is_bound_to_the_client_guild_and_role` | 200 + `no-store` + HEAD, 404 hors guilde/inconnu, invité interdit → 403 |
| `overlay_config_route_is_absent_in_v2` | 404 `request_error` |
| `sign_media_url_matches_protocol_v2_format_and_verifies` (unitaire) | format exact, vérification HMAC, mauvais secret rejeté |
| `read_only_allows_reads_and_blocks_mutations` (`mod.rs`) | session invitée : GET items/media 200, POST/PATCH/DELETE 403 `read_only_session`, item intact |
| `normal_session_mutations_stay_allowed` (`mod.rs`) | session normale : POST sans `url` → 400, PATCH/DELETE 200 |
| `query_token_no_longer_authenticates_mutations` (`mod.rs`) | `?token=` seul → 401 sur une mutation |
| `signed_media_requires_a_playback_job_in_the_client_guild` | 403 `forbidden` sans playback job de la guilde, 403 si job d'une autre guilde, 200 + bytes si job de la guilde (AUD-A2-004) |
| `media_board_create_rejects_malformed_json` | 400 `invalid_payload` sur corps illisible, après la garde session (AUD-A2-009) |
| `media_board_patch_rejects_malformed_json` | idem sur `PATCH /items/{id}` |
| `get_ingestions_only_lists_the_authenticated_client_entries` (`ingestion_tests.rs`) | isolation par client, session invitée autorisée |
| `processing_limit_answers_429` (`ingestion_tests.rs`) | 20 `processing` → `429 too_many_ingestions` |
| `finished_ingestions_are_purged_after_one_hour` (`ingestion_tests.rs`) | rétention 1 h via horloge injectée |
| `update_and_delete_broadcast_board_changed` (`ingestion_tests.rs`) | `updated` puis `deleted` diffusés à la guilde |
| `upload_png_is_ingested_asynchronously_and_reuses_asset` (`media_upload_tests.rs`) | 202, registre `ready`, `media.ingestion`, `board.changed added`, doublon `created:false` sans seconde diffusion |
| `failed_upload_reports_a_code_and_a_readable_message` (`media_upload_tests.rs`) | `unsupported_media` puis `media_ingestion_failed` + message |
| `upload_over_size_limit_returns_413` / `read_only_session_is_rejected_before_body_read` | validations synchrones conservées |

Soundboard personnelle (`soundboard_tests.rs`, routeur réel avec un hub qui enregistre les envois) :

| Test | Couverture |
|------|------------|
| `a_member_builds_their_soundboard_and_reads_it_back` | tous les sons du board présents d'office aux réglages par défaut, catégorie, réglages, ordre, URL signée lisible par l'appareil, pas de route de retrait, item retiré du board → son retiré |
| `a_media_joins_the_soundboard_once_it_has_a_sound` | média ajouté au board : présent sans action, en tête ; image, live, vidéo muette ou pas encore sondée absents, présente dès que le verdict est « a un son » |
| `categories_are_renamed_reordered_and_deleted` | `PATCH` (nom, raccourci effacé), ordre exact, suppression qui laisse les sons sans catégorie |
| `members_never_see_or_touch_each_others_soundboard` | lecture et écritures isolées par membre, catégorie d'un autre → 404 |
| `shortcut_conflicts_and_the_category_cap_are_refused` | `409 accelerator_taken` entre sons et catégories, sans la casse ; plafond de 50 catégories à la frontière |
| `unusable_items_and_payloads_are_refused_before_any_write` | `404`, `422 not_audible`, `400` (volume, nom, raccourci, identifiants), `409 order_mismatch` ; aucune ligne écrite, aucun push |
| `guests_devices_without_member_and_hidden_boards_are_refused` | `401`, `403 read_only_session`, `403 member_required`, `403 forbidden` (`ViewBoard`) |
| `every_change_is_pushed_to_the_members_devices_only` | `soundboard.changed` aux appareils actifs du membre seulement, jamais diffusé à la guilde |
| `every_sound_carries_a_signed_audio_url` | `audioUrl` = `mediaUrl` + `/audio` (même `exp`/`sig`) pour un audio et une vidéo, lisible par l'appareil ; signature d'un autre appareil, d'un autre asset, expirée ou absente refusée |

Son seul d'un média du board (`media_audio_tests.rs`, routeur réel ; `needs ffmpeg` = ignoré, classé `local`, lancé par `media-ffmpeg.yml`) :

| Test | Couverture |
|------|------------|
| `an_audio_is_served_as_its_file_exactly_like_the_media_route` | mêmes octets et en-têtes que la route média, `Range` → `206`, `HEAD` |
| `a_media_without_a_known_sound_is_refused_like_a_missing_media` | vidéo muette, vidéo pas sondée, image → `404 media_not_found` sans ffmpeg ; la route média les sert toujours |
| `head_on_a_video_answers_the_stream_headers_without_running_ffmpeg` | `HEAD` : `audio/aac`, `Accept-Ranges: none`, `no-store`, sans longueur, ffmpeg absent ; `GET` sans ffmpeg → `500` immédiat |
| `a_video_sends_its_aac_track_alone_copied_as_adts` (needs ffmpeg) | ADTS trame par trame sur toute la durée, sans image (ffprobe), taille d'une copie et non d'un réencodage, ni gzip ni `206` |
| `a_video_whose_sound_is_not_aac_is_encoded_to_aac` (needs ffmpeg) | piste MP3 dans un MP4 → ADTS AAC de la bonne durée |
| `the_sound_starts_before_ffmpeg_ends_and_a_disconnect_stops_ffmpeg` (needs ffmpeg) | premiers octets pendant que ffmpeg tourne encore ; client parti → ffmpeg arrêté |

Image de carte d'un média du board (`media_card_tests.rs`, routeur réel ; `needs ffmpeg` = ignoré, classé `local`, lancé par `media-ffmpeg.yml`) :

| Test | Couverture |
|------|------------|
| `a_picture_no_larger_than_a_card_is_served_as_it_is` | 384 × 240 : mêmes octets et en-têtes que la route média, aucune copie gardée, ffmpeg absent |
| `a_card_already_made_is_served_without_running_ffmpeg` | copie gardée servie (`image/jpeg`, longueur, `Range` → `206`, `HEAD`, cache jusqu'à l'expiration) ; la route média sert toujours l'image entière |
| `the_copy_of_a_png_is_a_png` | source PNG de taille inconnue → copie `.png`, `image/png` |
| `a_picture_whose_copy_cannot_be_made_is_served_whole` | ffmpeg absent → l'image entière (`GET`, `HEAD`), aucun fichier laissé |
| `a_picture_rewritten_in_place_never_gets_the_copy_of_the_old_one` | fichier réécrit sous le même asset → l'ancienne copie n'est plus servie |
| `only_a_picture_has_a_card` | vidéo, audio → `404 media_not_found` ; la route média les sert toujours |
| `the_card_route_refuses_what_the_media_route_refuses` | sans signature, autre appareil, expirée, validité trop longue, asset inconnu : même statut et même code que la route média |
| `a_large_picture_is_reduced_to_a_card_once_and_kept` (needs ffmpeg) | paysage JPEG, portrait PNG, bandeau PNG → 384 × 240 du même type, plus légère, gardée et relue sans être refaite |
| `a_file_that_is_not_a_picture_is_served_whole_and_leaves_nothing` (needs ffmpeg) | ffmpeg échoue sur le fichier → l'image entière, dossier `cards/` vide |

Autres tests du même changement : `lc_media::card_picture::tests` (arguments
ffmpeg, format, seuil 384 × 240, nom de la copie, balayage par âge),
`media_url::tests::board_card_url_carries_the_board_signature_of_its_media_url`,
`media_board::tests::board_list_gives_the_card_picture_of_an_image_and_of_an_audio_artwork`,
`media::purge::tests::keeps_card_pictures_past_the_orphan_grace_and_removes_old_ones`,
`rate_limit::tests` (chemin `/card` dans le budget média), et côté overlay
`apps/lc-overlay/dev/tests/detail-drawer.test.mjs`.

Commandes :

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
$env:CARGO_BUILD_JOBS = "4"
cargo fmt -p lc-server -- --check
cargo clippy -p lc-server --all-targets -- -D warnings
cargo test -p lc-server
```

Flux progressifs (ajoutés avec le streaming des play-once et des ajouts board) :

| Test | Couverture |
|------|------------|
| `apps/lc-server/src/media/progressive_tests.rs` | `is_active`/`source`/`duration_cs`, `take` une seule fois, `close` coupe la source, asset inconnu |
| `crates/lc-media/src/{acquire,fragmented,finalize}.rs` | acquisition planifiée, sortie fragmentée lisible avant la fin, finalisation `faststart` ou niveau exact mesuré |
| `crates/lc-media/src/upload_pace.rs`, `crates/lc-media/tests/upload_pace.rs` | règle de départ d'un upload ; propriété : une fois passée, la lecture ne manque jamais d'un octet |
| `apps/lc-server/src/http/overlay/media_upload_stream_tests.rs` | départ avant la fin, règle vérifiée deux fois, envoi annulé ou arrêté, vraie clé, cartes déplacées ou rendues |
| `apps/lc-overlay/dev/tests/board-processing.test.mjs` (4) | bandeau « En cours… », lecture toujours possible, disparition après `updated` ; bandeau « Import échoué » sans spinner pour `failed` |
| `apps/lc-server/src/http/overlay/tests.rs` (`media_board_items_tell_an_import_in_progress_from_a_failed_one`) | `processing` seulement pour `PROCESSING`, `failed` seulement pour `FAILED` |
| `apps/lc-server/src/ws/session.rs` (1) | garde `media_not_ready` : un média `PROCESSING` n'est déclenchable qu'avec un flux progressif actif |

## 12. Handoffs et points ouverts

### 12.1 Lead (`app.rs`) — compression média

Exclure `/overlay/media` (ou les `Content-Type` `video/*`/`audio/*`) du
`CompressionLayer` global : aujourd'hui une réponse `200` complète pourrait être
compressée, cassant `Accept-Ranges` et le streaming. Les `206` sont protégées
par `tower-http` (présence de `Content-Range`). Alternative : prédicat custom
`CompressionLayer::new().compress_when(...)`.

### 12.2 Hub WebSocket (Phase 4b, task-17)

- générer les URLs via `crate::http::overlay::sign_media_url` + `expiry_for` ;
- émettre `overlay://play` avec `media.url` **verbatim** (pas de réécriture,
  pas de `?token=`) — décisions Lead `docs/rust/overlay-bridge.md` §8 ;
- le hub reste la seule source d'URLs signées, mais **le REST vérifie désormais
  la liaison lecture** : un `playback_jobs` de la guilde du client doit
  référencer l'asset, sinon `403 forbidden` (§6.1/§6.2, AUD-A2-004). Le hub doit
  donc signer en priorité l'asset du job courant/en cours de lecture ; une URL
  signée n'est plus un laissez-passer autonome.

### 12.3 Service média (Phase 5b)

- le service média persistant est livré : `POST items` passe désormais par
  `MediaService` (cache/quota/`FAILED`/nettoyage), et le worker de purge
  (`apps/lc-server/src/media/purge.rs`) existe — voir `docs/rust/server-ingest.md`
  §5/§6 pour les budgets et le cycle de vie ;
- restent pour les phases suivantes : branche « rich tweet card » (Phase 6b,
  hors scope REST), invalidation de cache documentée après `forceRefresh`
  (`discard_partial_files` couvre l'échec), et ré-encodage/rasterisation médias
  avancée (COR-15 traité pour le SVG, sécurités associées).

### 12.4 Admin (Phase 7b)

- création/révocation des codes d'appairage (`PairingCodesRepository`) ;
- révocation des clients overlay (`OverlayClientsRepository::revoke`) ;
- quota board global/guilde, purge des assets.

### 12.5 Renderer (Phase 8)

- appels CRUD `/overlay/media-board/*` : envoyer `Authorization: Bearer` (plus
  de `?token=`) ;
- aperçus (`<img>`/`<video>`) : utiliser `item.mediaUrl` **verbatim** (URL
  signée, TTL 1 h) au lieu de construire une URL avec le jeton ;
- média : utiliser `media.url` verbatim (URL signée du hub), pas de token
  ajouté ;
- `GET /overlay/config` n'existe plus : configuration via le bridge Tauri
  (`overlay_get_config`).

## 13. Références

- Legacy : `server/src/components/overlay/overlayRoutes.ts` (568 l.),
  `server/src/services/overlayAuth.ts` (143 l.),
  `server/src/services/memeBoard.ts` (376 l.),
  `server/src/services/media/mediaCache.ts`.
- Protocole : `docs/rust/protocol-v2.md` §8 (URLs média signées, l.631-686),
  §9 (modes), §12 (parité JSON).
- Serveur : `docs/rust/server-core.md` §5 (surface HTTP), §9 (intégration
  Phase 3b), `docs/rust/migration-plan.md` §4/§6.
- Code partagé : `apps/lc-server/src/media_url.rs` (HMAC), `crates/lc-protocol`
  (TTL, `media_signature_input`), `crates/lc-domain` (entités/enums/ids),
  `crates/lc-db` (repositories), `crates/lc-media` (pipeline/erreurs).
- Bridge overlay : `docs/rust/overlay-bridge.md` §6 (mapping commandes/événements
  Tauri) et §8 (décisions Lead).
