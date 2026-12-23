# Protocole v2 LiveChat — spécification GELÉE

> **FROZEN rev. 6 pour l'implémentation** — 2026-11-30 — owner : `protocole-v2` — statut : gelé (Phase 0)
>
> Révision 2 (2026-11-09, décisions Lead sur les 5 points ouverts) : TTL média adaptatif (§8.1),
> `stop.request` avec `jobId`/`source` (§5.6), invariant « un seul job `PLAYING` » (§6.1.1),
> suppression de `GET /overlay/config` (§6.5, §15.4), plancher `MIN_OVERLAY_VERSION` +
> `welcome.serverVersion` (§1.6, §15.5). Révision 3 (2026-11-10, task-40/COR-06/07) : close
> `1008 policy_violation` (`origin_not_allowed`, §3), plafonds sockets **3/client** et **16/guilde**
> + allowlist `Origin` sur `/ws` (§4), jobs **texte-seul** (`play` émis avec `media:null`, §6.2),
> `stop {reason:"revoked"}` **avant** la close `4402` (§10), raison `purge` dédiée (§6.3, §13),
> plafond `peers` **8** explicite (§6.4), liveness mesurée sur les `Pong` (§4). Révision 4
> (2026-11-10, task-48/P2-A) : borne de transport d'upgrade **1 Mio** interprétée en `4408`
> (§2, §4), validation stricte de `id` (non vide, ≤ 64 → `1002`, §2), `error` S→C effectivement
> émis pour les échecs non fatals (§6.7), clés inconnues de `play`/`tweetCard` conservées via
> `extra` (§2, §7.9, §16). Révision 5 (2026-11-23, feat/media-pause) : pause partagée de guilde
> avec `pause.request` C→S (§5.9), `pause` S→C (§6.10) et `welcome.paused` (§6.1), sans
> changement de `protocolVersion` (les champs sont optionnels et rétrocompatibles).
> Révision 6 (2026-11-30, feat/overlay-shared-seek) : seek partagé de guilde avec
> `seek.request` C→S (§5.10) et `seek` S→C (§6.11), toujours sans changement de
> `protocolVersion`.
> Révision 1 (2026-11-09) : version initiale gelée.
>
> Toute modification de ce document est une rupture de contrat : elle exige l'accord du Lead,
> une mise à jour simultanée des fixtures golden (`crates/lc-protocol/tests/fixtures/`) et des
> implémentations serveur (`apps/lc-server`) et overlay (`apps/lc-overlay`).
> Le protocole v1 (socket.io 1.2.0) est remplacé en big-bang ; aucune négociation de version
> ascendante n'est prévue. Le résumé approuvé du plan est dans `docs/rust/migration-plan.md:61-72`.

---

## 0. Portée, sources et conventions

Cette spécification décrit le protocole WebSocket JSON natif **v2** qui remplace socket.io 1.2.0.
Elle est extraite du code TypeScript v1 réel (fichiers et lignes cités dans chaque section) et du
plan de migration approuvé (`docs/rust/migration-plan.md:61-72,147-150`).

Sources principales :

| Concern | Fichier v1 |
|---|---|
| Types de messages et version | `server/packages/overlay-protocol/src/index.ts:1-108` |
| Émission serveur (scheduler) | `server/src/services/playbackScheduler.ts:48-117,849-918,922-997` |
| Émission serveur (worker messages) | `server/src/components/messages/messagesWorker.ts:26-42,44-113` |
| Auth + handlers socket serveur | `server/src/loaders/socketLoader.ts:76-104,114-172,174-376` |
| Arrêt manuel / préemption / purge | `server/src/services/manualStop.ts:9-60` |
| Auth REST et hash de token | `server/src/services/overlayAuth.ts:28-143` |
| REST overlay (config, média, pairing) | `server/src/components/overlay/overlayRoutes.ts:147-198,202-291,293-315,317+` |
| Client socket overlay | `overlay/src/main/services/socket-service.ts:63-186` |
| Écouteurs socket overlay | `overlay/src/main/services/socket-listeners-service.ts:40-109` |
| Types/traits partagés overlay | `overlay/src/shared/socket-events.ts:1-9`, `overlay/src/shared/overlay-config.ts:3-63` |
| Renderer playback | `overlay/src/renderer/overlay/legacy-playback-session-utils.ts:77-172` |
| Carte tweet riche | `server/src/services/messages/richOverlayPayload.ts:1-33,169-213` |

Conventions :

- **camelCase intégral** sur le fil (parité renderer) ; les noms Rust sont en `snake_case` et
  renommés par serde.
- Tous les exemples JSON de ce document sont **littéralement** les fixtures de
  `crates/lc-protocol/tests/fixtures/` (même ids, mêmes timestamps) : un test rond-point lit ces
  fichiers et vérifie qu'ils se ré-sérialisent à l'identique.
- Les chemins `/ws`, `/socket.io/`, `/overlay/...` sont relatifs à `API_URL`.
- Les timestamps sont en **millisecondes epoch UTC** ; `exp` des URLs média en **secondes**.
- Les nombres de durée (`durationSec`, `durationCs`, `remainingMs`, `defaultMediaTime`,
  `maxMediaTime`) sont des entiers ; `durationCs` est en **centièmes de seconde**,
  `remainingMs` en millisecondes.

---

## 1. Transport, handshake et cycle de vie

### 1.1 Endpoint

- `GET {API_URL}/ws` en HTTP/1.1 `Upgrade: websocket` (pas de sous-protocole négocié, pas de
  chemin socket.io).
- Le serveur ne lit **aucun** token depuis l'URL, un header ou le handshake HTTP : l'auth se fait
  dans la première trame `hello` (v1 utilisait `handshake.auth.token` ou `handshake.query.token`,
  `server/src/loaders/socketLoader.ts:114-172` — les deux sont abandonnés).
- Trames **texte UTF-8 JSON uniquement**. Une trame binaire → fermeture `1003`.
- Le client se connecte à `{API_URL}` avec `API_URL` tel qu'obtenu du pairing
  (`apiBaseUrl`, `server/src/components/overlay/overlayRoutes.ts:202-291`).
- `TRUST_PROXY_HEADERS=true` indique au serveur de résoudre l'IP réelle derrière un reverse proxy
  (utile au rate limit ; variable listée `docs/rust/migration-plan.md:150`), uniquement si le pair
  direct figure dans `TRUSTED_PROXIES` ; la chaîne `X-Forwarded-For` est parcourue de droite à gauche
  en sautant les proxys déclarés (`X-Real-IP` en repli), sinon les en-têtes sont ignorés.

### 1.2 Séquence de handshake applicatif

1. Ouverture WebSocket.
2. Dans les **5 s** (`HELLO_TIMEOUT_MS = 5000`), le client envoie **exactement** une trame
   `hello` :
   `{ token, appVersion, clientId?, sessionMode? }`.
   - `token` = `clientToken` 64 caractères hex du pairing (v1 : même token, `overlayAuth.ts:40-42`).
   - `appVersion` = version sémantique de l'overlay (`3.0.0`).
   - `clientId` = facultatif ; s'il est fourni, il doit correspondre au client résolu par le
     token, sinon fermeture `4401` (`invalid_token`).
   - `sessionMode` = croyance locale du client (`normal` | `invite_read_only`), fournie par
     `getConfig()`/`guestMode` (v1 envoyait la même valeur dans `handshake.auth.sessionMode`,
     `overlay/src/main/services/socket-service.ts:145-148`). **Informationnelle** : le serveur ne
     l'utilise pas pour l'autorisation (voir §9).
3. Le serveur authentifie : `SHA-256(token)` (hex minuscule) comparé à
   `overlay_clients.token_hash` avec `revoked_at IS NULL` (v1 : `overlayAuth.ts:36-38,116-143`).
   - token vide → `4401` (`missing_token`)
   - hash inconnu → `4401` (`invalid_token`)
   - hash trouvé mais `revoked_at` non nul → `4402` (`revoked`)
   - erreur DB/interne → `1011` (`internal_error`)
4. Le serveur envoie `welcome` puis immédiatement `settings` (même config, idempotent), diffuse
   `peers` à la room de guilde et démarre le heartbeat applicatif.
5. Le client envoie un `heartbeat` **immédiatement** après `welcome`, puis toutes les 15 s
   (v1 : `overlay/src/main/services/socket-listeners-service.ts:41-46`,
   `socket-service.ts:83-89`).

Trames autorisées avant `welcome` : `hello` uniquement. Toute autre trame → fermeture `1002`
(`protocol_error`). Un second `hello` après authentification → `1002`.

### 1.3 Liveness : ping/pong WebSocket + heartbeat applicatif

- Le **serveur** envoie un frame de contrôle `Ping` toutes les **15 s** ; le client doit répondre
  `Pong`. Sans `Pong` (ni aucune trame) pendant **45 s** (`WS_HEARTBEAT_TIMEOUT_SEC=45`), le
  serveur ferme avec `1001` (`heartbeat_timeout`). Le client n'émet pas de `Ping` applicatif.
- `heartbeat` applicatif (C→S) : toutes les 15 s, sert à la présence (`lastSeenAt`, parité v1
  `server/src/loaders/socketLoader.ts:199-219`) et au diagnostic du mode. Il ne remplace pas le
  ping/pong : un client qui envoie des `heartbeat` mais ne répond pas aux `Ping` est fermé.
- Le client peut envoyer d'autres messages à la place d'un `heartbeat` ; la présence est rafraîchie
  par toute trame valide.

### 1.4 Compatibilité v1 (`/socket.io/`)

- Toute requête sous `{API_URL}/socket.io/` (polling ou upgrade) reçoit **HTTP 426
  Upgrade Required** avec :
  ```json
  {"error":"overlay_outdated","protocolVersion":2,"minOverlayVersion":"3.0.0"}
  ```
  `minOverlayVersion` reflète l'env `MIN_OVERLAY_VERSION` (défaut `"3.0.0"`, §1.6).
- `GET {API_URL}/ws` **sans** `Upgrade: websocket` → `426` avec `{"error":"websocket_required"}`.
- Ces réponses permettent à un overlay v1 (socket.io) d'afficher « version obsolète, mettez à
  jour » au lieu de boucler silencieusement (plan : `docs/rust/migration-plan.md:71`).

### 1.5 Cycle de vie d'une connexion

```
client                                   serveur
  |--- WS open --------------------------->|
  |--- hello ----------------------------->|  (≤ 5 s, sinon 4401 auth_timeout)
  |<--------------------------- welcome ---|
  |<-------------------------- settings ---|
  |<----------------------------- peers ---|
  |--- heartbeat ------------------------->|  (toutes les 15 s)
  |<--- ping ------------------------------|  (toutes les 15 s)
  |--- pong ------------------------------>|
  |<------------------------------ play ---|  (media signé pour CE client)
  |--- playback.state -------------------->|  (≤ 1/s)
  |--- playback.ended -------------------->|  (fin locale d'un job)
  |<------------------------------ stop ---|  (manual/revoked/purge)
  |<------------------------------ ack ----|  (réponse aux requêtes)
  |<-------------------------- error -----|  (non fatal)
```

Ordre garanti : les messages S→C sont livrés dans l'ordre d'émission (WebSocket). Un `play` ne
précède jamais le `welcome` correspondant ; un `stop` ne précède jamais le `play` du job arrêté.

### 1.6 Versions d'application (`serverVersion`, `MIN_OVERLAY_VERSION`)

- `welcome.serverVersion` (string) : version sémantique du serveur, **toujours émise** (ex.
  `"3.0.0"`). Elle informe l'overlay, sans contrôle de version serveur côté client.
- `hello.appVersion` (string) : version de l'overlay. Le serveur la compare à
  `MIN_OVERLAY_VERSION` (env, défaut `"3.0.0"`).
- Règle de comparaison gelée (rév. 2) : analyse **semver simple** `major.minor.patch` — suffixes
  de pré-version (`-beta.1`) et de build (`+sha`) ignorés, les trois composantes doivent être
  numériques. Comparaison lexicographique `(major, minor, patch)`. Une version **illisible** est
  traitée comme obsolète (refus : plus sûr qu'une acceptation silencieuse).
- Si `appVersion < MIN_OVERLAY_VERSION` : close `4403` avec `reason` JSON
  `{"minVersion":"<x.y.z>"}` — aucun `welcome`, aucune autre trame. Le client affiche la version
  minimale et **ne retente pas** (§10).
- Le même `MIN_OVERLAY_VERSION` alimente `minOverlayVersion` du corps HTTP 426 de §1.4.

---

## 2. Enveloppe

Chaque trame est **un objet JSON unique** :

```json
{
  "v": 2,
  "type": "play",
  "id": "srv-play-0001",
  "ts": 1794182400000,
  "payload": { }
}
```

| Clé | Type | Règle |
|---|---|---|
| `v` | entier | **2**. Toute autre valeur sur la première trame → `4403` (`reason` JSON `{"minVersion":"x.y.z"}`, §1.6) ; sur une trame ultérieure → `4403` également (protocole non négociable). |
| `type` | chaîne | Nom exact du message (voir §5/§6). Type inconnu → `1002` (`protocol_error`). |
| `id` | chaîne | Non vide (refusé si vide ou composé uniquement d'espaces) et ≤ 64 caractères ; violation → `1002 protocol_error`. Unique par connexion et par sens (UUID v4 recommandé côté client ; le serveur génère les siens). `ack.ref` référence l'`id` de la requête. |
| `ts` | entier | Epoch ms UTC de l'émission. Côté client, informatif : le serveur utilise sa propre horloge. |
| `payload` | objet | Obligatoire (objet vide `{}` autorisé). Absent/null/tableau → `1002`. |

Règles générales :

- Trame > **64 Kio** → `4408` (`frame_too_large`). La borne **applicative** reste 64 Kio ; la borne
  de **transport** de l'upgrade est fixée à **1 Mio** (`max_message_size`/`max_frame_size`) pour
  pouvoir lire une trame surdimensionnée et répondre `4408` au lieu de laisser le transport couper
  sans code applicatif. Au-delà de 1 Mio, la fermeture est décidée par la couche transport
  (`1006`/`1009`) sans garantie de code applicatif. Les messages S→C sont garantis < 64 Kio.
- JSON invalide, objet non unique, clé manquante, `payload` non-objet → `1002`
  (`protocol_error`, `close_reason` précisé si possible).
- **Champs inconnus** dans `payload` : tolérés et ignorés (compatibilité ascendante douce). Le
  crate `lc-protocol` conserve ces champs dans `extra` pour les structures `play`/`tweetCard`
  afin qu'un aller-retour serde reste fidèle.
- Aucune sérialisation d'`undefined` : les champs optionnels réellement absents sont **omis**
  (pas de `null` ajouté), sauf ceux explicitement décrits « toujours émis, `null` autorisé »
  ci-dessous (`media`, `tweetCard`, `image`, `authorUrl`, `caption`, `maxMediaTime`,
  `remainingMs`, `jobId` de `stop`).

---

## 3. Codes de fermeture

| Code | Nom Rust | Sens | `reason` (texte ASCII) | Reconnexion client |
|---|---|---|---|---|
| 1000 | `NORMAL` | fermeture propre demandée par le client | `client_shutdown` | non (arrêt volontaire) |
| 1001 | `GOING_AWAY` | arrêt/redémarrage serveur, ou timeout de liveness | `server_shutdown`, `heartbeat_timeout` | oui (backoff §10) |
| 1002 | `PROTOCOL_ERROR` | trame/état invalide (JSON, type inconnu, second hello, état interdit) | `protocol_error`, `bad_playback_state` | oui, mais bug à corriger |
| 1003 | `UNSUPPORTED_FRAME` | trame binaire | `unsupported_frame` | non |
| **1008** | `POLICY_VIOLATION` | en-tête `Origin` absent de l'allowlist `/ws` (pré-hello) | `origin_not_allowed` | non (configuration serveur ; ne pas retenter tant que l'origine n'est pas autorisée) |
| 1011 | `INTERNAL_ERROR` | erreur interne inattendue (DB, dispatch) | `internal_error` | oui (backoff) |
| **4401** | `UNAUTHORIZED` | auth impossible : token absent/invalide, `hello` trop tardif ou absent, clientId incohérent | `missing_token`, `invalid_token`, `auth_timeout`, `hello_required` | non (sauf config modifiée) |
| **4402** | `REVOKED` | token révoqué (`revoked_at` non nul), exclusion ou bannissement d'un membre, départ volontaire | `revoked`, `member_removed`, `member_banned` | non (re-pairing requis) |
| **4403** | `OUTDATED_PROTOCOL` | `v` ≠ 2, `hello` v1, `appVersion` < `MIN_OVERLAY_VERSION` | JSON `{"minVersion":"x.y.z"}` (§1.6) | non (mise à jour overlay) |
| **4404** | `GUILD_DELETED` | guilde supprimée par le panneau d'administration | `guild_deleted` | non (guilde supprimée) |
| **4408** | `FRAME_TOO_LARGE` | trame > 64 Kio, ou client trop lent à vider la file sortante bornée de sa connexion | `frame_too_large`, `slow_client` | oui (backoff) |
| 4409 | `RATE_LIMITED` | > 20 trames C→S dans la seconde glissante | `rate_limited` | oui (backoff) |

Les codes 4401/4402/4403/1011 sont exigés par le plan (`docs/rust/migration-plan.md:68`).
4408/4409/1002/1003 sont des précisions de cette spec (comportement nécessaire des limites §4) ;
`1008` est ajouté par la révision 3 (durcissement `Origin`, §4).
Pour `4403`, la `reason` de fermeture est **le JSON compact** `{"minVersion":"<x.y.z>"}` (UTF-8,
< 123 octets), et non le texte `outdated_protocol` ; c'est la seule exception au tableau.
Le client mappe :
- `4401` → état `error` avec message « jeton invalide » ;
- `4402` → état terminal « appareil révoqué » (pas de retry, re-pairing) ; la `reason`
  distingue `member_removed` (exclusion), `member_banned` (bannissement) et `revoked` (départ
  volontaire ou révocation admin) ;
- `4403` → état terminal « overlay obsolète » (pas de retry, mise à jour) ; le client **parse la
  `reason` JSON** pour afficher `minVersion` ;
- `4404` → état terminal « guilde supprimée » (pas de retry) ;
- `1008` → état terminal « origine non autorisée » (pas de retry ; l'origine doit être ajoutée côté
  serveur — `WS_ALLOWED_ORIGINS` ou `ADDITIONAL_CORS_ORIGINS`) ;
- `1001`/`1011`/`4409`/`1002`/`4408` → état `reconnecting` avec backoff §10. Pour `4408`, la
  `reason` distingue `frame_too_large` (bug client à corriger) de `slow_client` (le client ne
  vidait plus sa file sortante ; la reconnexion est sûre une fois le client remis à jour).
- Un close **explicite** (révocation `4402`, arrêt admin) déjà demandé n'est jamais remplacé par
  `4408 slow_client` : il part hors file si la file est saturée et conserve son code. Dans ce cas
  l'ordre `stop` puis close n'est plus garanti (`stop` best-effort).

---

## 4. Limites et quotas

| Limite | Valeur | Application |
|---|---|---|
| Taille de trame | **64 Kio (65 536 octets)** | C→S et S→C ; dépassement C→S → close `4408` |
| Borne de transport d'upgrade | **1 Mio (`MAX_TRANSPORT_MESSAGE_BYTES`)** | 64 Kio..1 Mio → `4408` applicatif ; > 1 Mio → close transport `1006`/`1009` (pas de code applicatif garanti) |
| File sortante par connexion | **256 trames** (`OUTBOUND_QUEUE_CAPACITY`) | production non bloquante (`try_send`) ; file pleine → close `4408` reason `slow_client` de **cette connexion seule**, les autres sockets ne sont pas affectées |
| Écriture socket du writer | **5 s** (`WRITER_SEND_TIMEOUT`) | un `sink.send` de trame ou de ping qui ne progresse pas pendant 5 s → fermeture de la connexion (`4408` reason `slow_client`, sauf close explicite déjà en attente qui garde son code) et fin propre de la tâche ; l'écriture du close final est aussi bornée à 5 s ; si elle expire, la tâche se termine sans nouvelle tentative de close |
| Débit C→S | **20 messages/s** fenêtre glissante 1 s | dépassement → close `4409` |
| Délai `hello` | **5 s** après l'ouverture | sinon close `4401` (`auth_timeout`) |
| `playback.state` | **≤ 1 msg/s** par connexion | excédent ignoré (pas de close), v1 : `socketLoader.ts:229-254` + plan |
| Heartbeat applicatif | **15 s** | présentiel ; `lastSeenAt` |
| Ping WS serveur | **15 s** | contrôle |
| Timeout pong/liveness | **45 s** (`WS_HEARTBEAT_TIMEOUT_SEC`) | mesuré sur le dernier **`Pong`** reçu ; close `1001` |
| Sockets par client | **3** (`MAX_SOCKETS_PER_CLIENT`) | au-delà → close `4409` reason `too_many_connections` (avant `welcome`) |
| Sockets par guilde | **16** (`MAX_SOCKETS_PER_GUILD`) | au-delà → close `4409` reason `too_many_connections` (avant `welcome`) |
| Origine `/ws` | allowlist : origine de `API_URL`, `http(s)://tauri.localhost`, `ADDITIONAL_CORS_ORIGINS`, env `WS_ALLOWED_ORIGINS` ; loopback seulement en dev | `Origin` présent hors liste → close `1008` reason `origin_not_allowed` (avant `hello`) ; `Origin` absent = client natif accepté |
| `peers.request` | ≤ 1 par 2 s | excédent ignoré |
| TTL URL média | image ou durée inconnue : **300 s** ; audio/vidéo : `clamp(durationSec + 120, 300, 86 400)` | voir §8.1 |
| Version overlay minimale | `MIN_OVERLAY_VERSION` (défaut `"3.0.0"`, semver simple) | close `4403` — voir §1.6 |
| `remainingMs` accepté | entier fini, borné **[0, 86 400 000]** | sinon `null` (v1 : clamp identique `socketLoader.ts:229-254`) |
| Longueur texte de média | 500 caractères max (tronqué serveur) | v1 : `socketLoader.ts:277-338` |
| `id` de message | non vide (espaces refusés) et ≤ 64 caractères | sinon `1002 protocol_error` |

Le serveur ne ferme pas pour un `heartbeat` en retard tant que le transport répond ; seul le
timeout de 45 s ferme. Les plafonds de sockets sont vérifiés **sous le verrou du registre** (client
puis guilde) après authentification et avant l'envoi de `welcome` ; les compteurs sont libérés à la
déconnexion, y compris close/erreur/shutdown.

La file sortante est **par connexion** et bornée à 256 trames : un producteur (broadcast de guilde,
`play`, `stop`, `settings`, ack) ne bloque jamais le hub ni les autres sockets, il obtient
`Full`/`Closed` de `try_send`. Un client qui ne lit plus sature donc sa propre file, reçoit un close
`4408 slow_client` et est désenregistré ; ses voisins continuent de recevoir les diffusions. Le
writer borne chaque `sink.send` à 5 s : une socket qui accepte les octets applicatifs mais ne les
consomme plus ne peut pas immobiliser indéfiniment la tâche de session. Le verrou du hub n'est
jamais tenu pendant une écriture socket : la fermeture est publiée hors file (canal `watch`) et
consommée par la boucle de la session.

---

## 5. Messages client → serveur (C→S)

| `type` | `payload` | Réponse serveur associée |
|---|---|---|
| `hello` | `HelloPayload` | `welcome` + `settings` + `peers` |
| `heartbeat` | `HeartbeatPayload` | aucune (met à jour la présence) |
| `playback.state` | `PlaybackStatePayload` | aucune |
| `playback.ended` | `PlaybackEndedPayload` | aucune |
| `error` | `ClientErrorPayload` | aucune (log) |
| `stop.request` | `StopRequestPayload` (`{}`) | `ack` puis `stop` (reason `manual`) |
| `pause.request` | `PauseRequestPayload` | `ack` puis `pause` (état partagé de la guilde) |
| `seek.request` | `SeekRequestPayload` | `ack` puis `seek` (position partagée de la guilde) |
| `media.trigger` | `MediaTriggerPayload` | `ack` puis `play` quand la file le réclame (aucune interruption) |
| `peers.request` | `PeersRequestPayload` (`{}`) | `ack` puis `peers` |

### 5.1 `hello`

```json
{"v":2,"type":"hello","id":"cli-hello-0001","ts":1794182400000,"payload":{"token":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","appVersion":"3.0.0","clientId":"clx7q2x0b0000abcd1234efgh","sessionMode":"normal"}}
```

Variantes : `v2_hello_invite_read_only.json` (`sessionMode:"invite_read_only"`),
`v2_hello_minimal.json` (sans `clientId` ni `sessionMode` — champs omis).

### 5.2 `heartbeat`

```json
{"v":2,"type":"heartbeat","id":"cli-heartbeat-0001","ts":1794182400000,"payload":{"clientId":"clx7q2x0b0000abcd1234efgh","guildId":"123456789012345678","appVersion":"3.0.0","sessionMode":"normal"}}
```

Parité v1 exacte (`overlay-protocol/src/index.ts:54-59`, émission
`socket-service.ts:63-74`).

### 5.3 `playback.state`

```json
{"v":2,"type":"playback.state","id":"cli-state-0001","ts":1794182400000,"payload":{"jobId":"clx7q2x0b0001abcd1234efgh","state":"playing","remainingMs":84000}}
```

- `state` ∈ `playing` | `paused`. **`ended` n'existe plus** : la fin locale se signale par
  `playback.ended` (§5.4). Une valeur inconnue → close `1002` (`bad_playback_state`).
- `remainingMs` : entier ou `null` ; le serveur borne à `[0, 86 400 000]` puis met à jour
  `busyUntil = now + max(remainingMs, 5000) + 250` et le watchdog (v1 :
  `playbackScheduler.ts:178-237`).
- Throttle 1/s : les trames excédentaires sont ignorées silencieusement.

### 5.4 `playback.ended`

```json
{"v":2,"type":"playback.ended","id":"cli-ended-0001","ts":1794182400000,"payload":{"jobId":"clx7q2x0b0001abcd1234efgh","reason":"completed"}}
```

- `reason` ∈ `completed` | `manual` | `error`.
- Mapping serveur : `completed`/`error` → `onPlaybackEnded` (v1 `playbackScheduler.ts:294-346`) ;
  `manual` → `onPlaybackStopped` (v1 `playbackScheduler.ts:239-292`). Libération **idempotente**
  (si le job n'est plus `PLAYING`, sans effet, pas d'ack, pas d'erreur).
- Remplace `overlay:playback-state {state:'ended'}` **et** `overlay:stop {jobId}` émis par le
  renderer en fin de session (v1 : `legacy-playback-session-utils.ts:154-172`,
  `socket-service.ts:119-123`). Ne jamais envoyer `jobId:"manual-stop"` (sentinelle v1
  supprimée) : utiliser `stop.request`.

### 5.5 `error`

```json
{"v":2,"type":"error","id":"cli-error-0001","ts":1794182400000,"payload":{"jobId":"clx7q2x0b0001abcd1234efgh","code":"render_failed","message":"Impossible de lire le média (MEDIA_ERR_SRC_NOT_SUPPORTED)."}}
```

Parité v1 (`index.ts:61-65`) ; seul code produit par le renderer actuel : `render_failed`
(`legacy-play-flow-utils.ts:102-106`). Le serveur journalise (v1 :
`socketLoader.ts:221-227`) et ne modifie aucun état : le watchdog libère le job.

### 5.6 `stop.request`

```json
{"v":2,"type":"stop.request","id":"cli-stop-request-0002","ts":1794182400000,"payload":{"jobId":"clx7q2x0b0001abcd1234efgh","source":"user"}}
```

Payload (rév. 2, §15.2) : `{ "jobId"?: string, "source"?: "user"|"hotkey"|"admin" }`.
`jobId` absent ou `null` = arrêt de **tous** les jobs de la guilde (la fixture
`v2_stop_request.json` porte `{}`) ; `source` est purement informatif (statistiques), défaut
serveur `user`. Demande d'arrêt manuel déclenchée par l'overlay/le board (v1 : `stopMemePlayback`
émettait `overlay:stop {jobId:'manual-stop'}`, `meme-bindings-service.ts:51-76`). Serveur : si mode
lecture seule → `ack {ok:false, error:{code:"read_only"}}` sans arrêt ; sinon
`executeManualStopForGuild` (v1 `manualStop.ts:9-60`) ciblé sur `jobId` s'il est fourni → `ack
{ok:true}` puis `stop {reason:"manual", jobId}` à la room. Une demande par seconde max (excédent →
ack `rate_limited`).

L'overlay nomme toujours son média (`jobId`) : celui que son écran affiche pour le raccourci, celui
que le board montre en cours pour le bouton. Un overlay en retard d'un média vise alors un job déjà
terminé : le serveur ne libère rien (le job suivant continue pour les autres), acquitte, et diffuse
quand même `stop {reason:"manual", jobId}` pour que cet overlay retire le média nommé. Seul un arrêt
qui a libéré un job est journalisé (`overlay.playback_stop`). L'arrêt sans `jobId` reste accepté par
le serveur (overlays antérieurs).

### 5.7 `media.trigger`

```json
{"v":2,"type":"media.trigger","id":"cli-media-trigger-0001","ts":1794182400000,"payload":{"itemId":"clx7q2x0b0004abcd1234efgh","trigger":"shortcut","message":"Légende locale"}}
```

Parité v1 (`index.ts:73-76`, `socketLoader.ts:277-338`). `trigger` ∈ `shortcut` | `ui`.
`message` est optionnel : la fenêtre de détails de la board y envoie sa légende locale, qui
n'est jamais persistée dans l'item. Serveur : mode lecture seule → ack `read_only` ;
item/média absent ou non `READY` → ack `item_not_found`/`media_not_ready` ; sinon crée un job
`source = BOARD`
(`text = payload.message.trim().slice(0, 500)` quand `message` est présent — une chaîne vide
supprime le texte —, sinon repli sur `item.message.trim().slice(0, 500)` pour les anciens
clients qui n'envoient pas le champ ; `showText = !!text`,
`authorName = session.authorName || item.createdByName`, `authorImage = session.authorImage`),
`ack {ok:true}`, puis `play` du média du board quand la file de la guilde arrive à ce job.
Aucune préemption : si un média joue déjà, celui du board attend la fin du job en cours.

**Coalescence (B-02).** Une session ne garde qu'une exécution de `media.trigger` en vol. Une
répétition du **même `itemId`** dans une fenêtre glissante de 1 s est idempotente : le serveur
ré-acquitte le job déjà créé (`ack {ok:true, jobId, outcome, position}` identiques) **sans**
nouvelle requête SQL ni nouveau job ; la fenêtre glisse à chaque répétition. Un `itemId` différent
passe immédiatement (un vrai changement de média n'est jamais perdu), et le même `itemId` repasse
une fois la fenêtre écoulée. Limites : la garde est **par connexion**, pas globale à la guilde
(deux sockets ou deux overlays de la même guilde peuvent ré-acquitter chacun leur job), et un job
arrêté ou terminé pendant la fenêtre peut être ré-acquitté tel quel.

Compatibilité overlay 3.0.0 : supprimée. L'ancien type `meme.trigger` n'est plus
accepté (la désérialisation échoue, comme tout type inconnu) ; seul
`media.trigger` est valide.

### 5.8 `peers.request`

```json
{"v":2,"type":"peers.request","id":"cli-peers-request-0001","ts":1794182400000,"payload":{}}
```

Force un rafraîchissement : `ack {ok:true}` puis `peers` à la room. Utile au tray overlay et après
reconnexion (v1 : broadcast uniquement à la connexion/déconnexion, `socketLoader.ts:76-86`).

### 5.9 `pause.request`

```json
{"v":2,"type":"pause.request","id":"cli-pause-request-0001","ts":1794182400000,"payload":{"paused":true,"remainingMs":84000}}
```

Payload (rév. 5) : `{ "paused": boolean, "remainingMs"?: number }`. `paused:true` met la lecture de
la guilde en pause pour **tous** ses overlays ; `paused:false` la reprend. `remainingMs` est
facultatif : position demandée, bornée au restant réel du job (un board peut ainsi figer le compte à
rebours sur la même valeur que les autres appareils).

Serveur : `ack {ok:true}` puis `pause` (§6.10) à la room de guilde. Sans job `PLAYING` :
`ack {ok:false, error:{code:"nothing_playing"}}` sans diffusion. Mode lecture seule → `read_only`.
Une demande par seconde maximum (excédent → `rate_limited`), comme `stop.request`.

Une pause **n'arrête pas** le job : il reste `PLAYING` en base, le watchdog ne le libère pas et aucun
`stop` n'est émis. Seuls une reprise (`paused:false`), un arrêt explicite ou la fin du job (§6.10) en
sortent. À la reprise, le temps passé en pause est exclu : `started_at` est décalé d'autant pour que
le `remainingMs` d'un client qui rejoint ensuite reste cohérent avec la position réelle du média.

### 5.10 `seek.request`

```json
{"v":2,"type":"seek.request","id":"cli-seek-request-0001","ts":1794182400000,"payload":{"deltaSec":10}}
```

```json
{"v":2,"type":"seek.request","id":"cli-seek-request-0002","ts":1794182400000,"payload":{"positionRatio":0.5}}
```

Payload (rév. 6) : exactement **un** des deux champs, l'autre omis. `deltaSec` est un déplacement
relatif en secondes (négatif = reculer) ; `positionRatio` est une position relative dans la fenêtre
du job, dans `[0, 1]`. Une demande avec les deux champs, aucun, une valeur non finie ou un ratio
hors bornes est refusée (`bad_request`).

Serveur : `ack {ok:true}` puis `seek` (§6.11) à la room de guilde. Erreurs sans diffusion :
`nothing_playing` (aucun job `PLAYING`), `not_seekable` (média absent ou de kind image/texte),
`rate_limited` (une demande par seconde maximum), `read_only` en session invitée. Le serveur borne
toujours la cible à la fenêtre du job et lui laisse au moins une seconde à jouer ; le client n'a pas
à recalculer les bornes.

Le seek ne change ni `durationSec` ni `startOffsetSec` du job : il déplace seulement `start_at` en
base, donc le restant (`remainingMs`) et la position de reprise des clients qui rejoignent suivent
sans nouvelle forme de payload. Pendant une pause partagée, le seek déplace aussi le `remainingMs`
gelé : les appareils restent figés à la nouvelle position, sans relancer la lecture.

---

## 6. Messages serveur → client (S→C)

| `type` | `payload` | Déclencheur |
|---|---|---|
| `welcome` | `WelcomePayload` | handshake réussi |
| `settings` | `SettingsPayload` | juste après `welcome`, puis à chaque changement de config/mode |
| `peers` | `PeersPayload` | connexion/déconnexion d'un overlay, `peers.request`, gracieux |
| `play` | `PlayPayload` | dispatch d'un job (media signé par client) |
| `stop` | `StopPayload` | arrêt manuel, révocation, purge |
| `pause` | `PausePayload` | pause/reprise partagée de la guilde |
| `seek` | `SeekPayload` | seek partagé de la guilde |
| `ack` | `AckPayload` | réponse à `stop.request`, `pause.request`, `seek.request`, `media.trigger`, `peers.request` |
| `error` | `ServerErrorPayload` | erreur non fatale (dispatch, média indisponible) |
| `media.ingestion` | `MediaIngestionPayload` | fin d'une ingestion asynchrone du board, envoyée aux sockets du client demandeur |
| `board.changed` | `BoardChangedPayload` | ajout/modification/suppression d'un item du board, diffusé à la guilde |
| `soundboard.changed` | `SoundboardChangedPayload` | la soundboard personnelle d'un membre a changé, envoyé aux seuls appareils de ce membre |

### 6.1 `welcome`

```json
{"v":2,"type":"welcome","id":"srv-welcome-0001","ts":1794182400000,"payload":{"protocolVersion":2,"guildId":"123456789012345678","clientId":"clx7q2x0b0000abcd1234efgh","sessionMode":"normal","serverVersion":"3.0.0","serverTime":1794182400000,"config":{"showTextDefault":true,"defaultMediaTime":30,"maxMediaTime":600}}}
```

- `protocolVersion` = **2** (entier). v1 exposait `protocolVersion:"1.2.0"` en REST
  (`index.ts:102-108`) : le champ devient numérique et la version de protocole n'est plus une
  version sémantique d'application.
- `sessionMode` : **autorité serveur** (normalisé `normal`|`invite_read_only`, v1
  `overlayAuth.ts:28-34`).
- `serverVersion` : version sémantique du serveur (rév. 2, §1.6/§15.5), toujours émise.
- `guildName` : nom lisible de la guilde, **omis** quand il est inconnu.
- `guildIconUrl` : URL CDN Discord (`…png?size=128`) de l'icône de la guilde, **omise** quand
  le serveur Discord n'a pas d'icône ou que la guilde n'est pas liée. Utilise l'identifiant Discord
  du serveur, ou l'identifiant de la guilde pour une guilde native.
- `serverTime` : epoch ms serveur (alignement des compte à rebours).
- `config` : mêmes clés que la réponse REST v1 `GET /overlay/config`
  (`overlayRoutes.ts:293-315`), endpoint **supprimé** en v2 (§6.5, §15.4) : `showTextDefault:true`,
  `defaultMediaTime` (sec, `guild.defaultMediaTime ?? env.DEFAULT_DURATION`), `maxMediaTime`
  (sec ou `null`).
- `currentJob` : **présent uniquement s'il y a un job `PLAYING`** au moment du welcome
  (reconnexion, §10). Absent sinon (ne pas émettre `null`). Voir §6.1.1. Invariant serveur : au
  plus **un** job `PLAYING` par guilde (§6.1.1).
- `paused` (rév. 5) : `true` quand la guilde est en pause partagée. Un client qui rejoint pendant la
  pause reçoit `currentJob.remainingMs` **figé** à la valeur de la pause et ne doit pas démarrer la
  lecture. Champ **omis** quand il vaut `false` (compatibilité des welcomes existants).

#### 6.1.1 `currentJob` (reprise après reconnexion)

```json
{"v":2,"type":"welcome","id":"srv-welcome-0002","ts":1794182424000,"payload":{"protocolVersion":2,"guildId":"123456789012345678","clientId":"clx7q2x0b0000abcd1234efgh","sessionMode":"normal","serverVersion":"3.0.0","serverTime":1794182424000,"config":{"showTextDefault":true,"defaultMediaTime":30,"maxMediaTime":600},"currentJob":{"jobId":"clx7q2x0b0001abcd1234efgh","media":{"assetId":"clx7q2x0b0003abcd1234efgh","url":"https://api.livechat.example/overlay/media/clx7q2x0b0003abcd1234efgh?clientId=clx7q2x0b0000abcd1234efgh&exp=1794182700&sig=9f2c4e6a8b1d3f50791b2d4e6f8a0c1e3b5d7f9012a4c6e8b0d2f4a6c8e0b2d4","mime":"video/mp4","kind":"video","durationSec":120,"isVertical":true,"startOffsetSec":12},"text":{"value":"Extrait du direct","enabled":true},"author":{"name":"Streamer","image":null,"enabled":true},"tweetCard":null,"durationSec":108,"startedAt":1794182400000,"remainingMs":84000}}}
```

`currentJob` = **exactement** un `PlayPayload` + deux champs de reprise :

| Champ | Type | Sens |
|---|---|---|
| `startedAt` | entier ms | début de lecture de ce job (horloge serveur) |
| `remainingMs` | entier ms | restant estimé au moment du welcome |

Formule client de reprise : `elapsedSec = max(0, durationSec - ceil(remainingMs/1000))` puis
`seekSec = (media.startOffsetCs != null ? media.startOffsetCs / 100 : media.startOffsetSec ?? 0) + elapsedSec`.
Un seek partagé déplace `startedAt` de la même quantité que la cible : la formule reste valable pour
un client qui rejoint après un seek, et `remainingMs` (rév. 6) reflète directement la nouvelle
position.
`startOffsetCs` (centièmes) porte l'offset précis d'un média de board et prime sur
`startOffsetSec`, qui reste l'entier de compatibilité. Si `currentJob` est absent : le client
efface tout état de lecture local et attend le prochain `play`.

**Invariant (rév. 2, §15.3)** : au plus **un** job `PLAYING` par guilde, garanti par le scheduler
(Phase 4). Si le serveur détecte malgré tout plusieurs jobs `PLAYING` (anomalie de données), il
choisit celui dont `startedAt` est le plus récent et journalise un `warn` — il n'émet qu'un seul
`currentJob`. Aucun changement de type n'est associé à cette décision.

### 6.2 `play`

```json
{"v":2,"type":"play","id":"srv-play-0001","ts":1794182400000,"payload":{"jobId":"clx7q2x0b0001abcd1234efgh","media":{"assetId":"clx7q2x0b0003abcd1234efgh","url":"https://api.livechat.example/overlay/media/clx7q2x0b0003abcd1234efgh?clientId=clx7q2x0b0000abcd1234efgh&exp=1794182700&sig=9f2c4e6a8b1d3f50791b2d4e6f8a0c1e3b5d7f9012a4c6e8b0d2f4a6c8e0b2d4&startOffsetSec=12#t=12","mime":"video/mp4","kind":"video","durationSec":120,"isVertical":true,"startOffsetSec":12},"text":{"value":"Extrait du direct","enabled":true},"author":{"name":"Streamer","image":null,"enabled":true},"tweetCard":null,"durationSec":108}}
```

Le payload `play` est **strictement** celui de v1 (`index.ts:26-48`,
`messagesWorker.ts:44-113`, copie scheduler `playbackScheduler.ts:48-117`), à quatre exceptions
près :

1. `media.url` est une **URL signée** (§8), valable 300 s, signée pour le `clientId` de la
   connexion destinataire — donc `play` est émis **par socket** (`socket.emit`), pas en broadcast
   de room.
2. `media.startOffsetSec` reste **toujours émis** (entier ou `null`) comme en v1
   (`messagesWorker.ts:81-91`) ; `media.startOffsetCs` (entier, optionnel) l'accompagne pour un
   offset de board au centième et prime sur lui côté client. Un média audio/vidéo encore
   `PROCESSING` (servi par un flux progressif) ajoute `media.progressiveStartCs` (entier,
   optionnel) : sa `url` porte `startCs` et le flux commence déjà à cette position, donc le client
   ne doit **pas** re-seeker avec `startOffsetCs`/`startOffsetSec`.
3. Les champs inconnus de `tweetCard` sont admis (voir §6.2.1).
4. `payload.durationCs` (entier, optionnel, en centièmes de seconde) porte la durée réellement
   jouée **exactement** ; `durationSec = ceil(durationCs / 100)` reste émis pour les clients
   historiques. Un serveur historique n'émet que `durationSec` : son absence est le comportement
   de compatibilité, pas une erreur.

Champs de durée du payload :

| Champ | Type | Unité | Présence | Sens |
|---|---|---|---|---|
| `durationCs` | entier | centièmes de seconde | optionnel ; omis par un serveur historique | durée réellement jouée, exacte |
| `durationSec` | entier | secondes | toujours émis | `ceil(durationCs / 100)` ; fait foi quand `durationCs` est absent |

`durationCs` est la **source de vérité** de la durée jouée. Le client démarre le compte à rebours
de l'overlay sur `durationCs / 100` (6.4 s pour `640`), et seulement en son absence sur
`durationSec` ; un `durationCs` null, nul, négatif ou non entier est ignoré au profit de
`durationSec`. Le client ne dépasse jamais la fin réelle du média : l'affichage est plafonné par
`duration - currentTime` de l'élément qui joue, même quand `durationCs` est plus grand.

Rappels de construction v1 conservés :
- `media.kind = asset.kind.toLowerCase()` (base en MAJUSCULES `IMAGE`/`AUDIO`/`VIDEO`) ;
  `media` = `null` si le job n'a pas de média (`messagesWorker.ts:81-91`).
- `media.durationSec` = durée de l'asset (ou `null`), `play.durationSec` = durée effective du job
  = `job.durationSec - startOffsetSec` pour un média non `IMAGE`, minimum 1
  (`messagesWorker.ts:26-42`) ; c'est le plafond (`ceil`) de `durationCs`, émis quand le serveur
  connaît la durée exacte.
- `text.value` = caption tweet si carte tweet, sinon caption riche média, sinon `job.text ?? ""` ;
  `text.enabled` = `caption.length > 0` si carte tweet, sinon `job.showText`
  (`messagesWorker.ts:66-72`).
- `author.enabled` = `false` si carte tweet, sinon `!!job.authorName` ; `author.name` =
  `job.authorName ?? ""` ; `author.image` = `job.authorImage ?? null` (`messagesWorker.ts:100-104`).
- `tweetCard` toujours émis : objet ou `null` (`messagesWorker.ts:105-110`).
- **job texte-seul (rév. 3, COR-07)** : si le job n'a pas de média (`media_asset_id` nul), `play` est
  tout de même émis vers chaque socket connecté avec `media:null` (aucune URL à signer) ; le job
  passe `PLAYING` et n'est **pas** marqué `FAILED` par le moteur au motif « aucun overlay ».

#### 6.2.1 `tweetCard` riche (parité de forme, clés optionnelles tolérées)

Le type v1 `OverlayTweetCard` (`index.ts:18-24`) ne décrit que 5 clés, mais le payload réellement
émis est le spread du `TweetCardPayload` serveur
(`server/src/services/messages/richOverlayPayload.ts:3-19`) : `url`, `html`, `authorName`,
`authorUrl` (nullable), `caption` (nullable, ajouté à l'émission), plus, optionnellement :
`currentStatusId`, `videoUrl`, `videoMime`, `videoIsVertical`, `videos[]`
(`{url, mime|null, isVertical|null, sourceStatusId|null, durationSec|null}`).
Le renderer, conservé, lit ces clés : la spec les **gèle** (parité obligatoire). Le crate
`lc-protocol` type les 5 clés de base et conserve les autres dans `extra` (round-trip exact).

Exemples : `v2_play_tweet_card.json` (forme minimale) et `v2_play_tweet_card_rich.json`
(avec `videoUrl`/`videos[]`).

### 6.3 `stop`

```json
{"v":2,"type":"stop","id":"srv-stop-0001","ts":1794182400000,"payload":{"reason":"manual","jobId":"clx7q2x0b0001abcd1234efgh"}}
```

`reason` :

| `reason` | Sens v1 | `jobId` |
|---|---|---|
| `manual` | arrêt utilisateur/commande/admin (v1 sentinelle `jobId:"manual-stop"` émise par `manualStop.ts:9-60`, consommée par `socketLoader.ts:256-275`) | id du job `PLAYING` si unique, sinon `null` |
| `preempt` | valeur héritée v1 (job suspendu pour un média du board) ; conservée pour la compatibilité de désérialisation, **plus jamais émise** par le serveur | id du job (si émis par un ancien serveur) |
| `revoked` | jeton révoqué (v1 : simple `socket.disconnect(true)`, `socketLoader.ts:88-104` ; admin `adminRoutes.ts:2884-2892`) | `null` ; fermeture `4402` juste après |
| `purge` | purge admin de la guilde (v1 : arrêt manuel loggué « Admin panel purge », `adminRoutes.ts:2747,2776-2831`) | `null` |

Comportement client sur `stop` : vider immédiatement média/texte/compte à rebours, **sans**
envoyer `playback.ended` en réponse (l'état serveur est déjà libéré ; une émission tardive serait
idempotente mais inutile). En mode lecture seule, `stop` reste reçu et appliqué (c'est le serveur
qui décide).

### 6.4 `peers`

```json
{"v":2,"type":"peers","id":"srv-peers-0001","ts":1794182400000,"payload":{"guildId":"123456789012345678","peers":[{"clientId":"clx7q2x0b0000abcd1234efgh","label":"Overlay salon"},{"clientId":"clx7q2x0b0009abcd1234efgh","label":"unknown-device"}]}}
```

Parité v1 (`index.ts:78-86`) : dédupliqué par `clientId`, `label = authorLabel || deviceLabel ||
'unknown-device'`, trié par `label` puis `clientId` (`socketLoader.ts:76-86`). **Plafond : 8 pairs
maximum** (`MAX_PEERS`, dédupliqués) ; au-delà, la liste est tronquée après tri (ordre déterministe).
`v2_peers_empty.json` représente une room sans overlay.

### 6.5 `settings`

```json
{"v":2,"type":"settings","id":"srv-settings-0001","ts":1794182400000,"payload":{"guildId":"123456789012345678","sessionMode":"normal","showTextDefault":true,"defaultMediaTime":30,"maxMediaTime":600}}
```

- Émis juste après `welcome` puis à chaque changement : configuration de guilde
  (`defaultMediaTime`/`maxMediaTime`/`showTextDefault`) ou `sessionMode` du client.
- `GET /overlay/config` est **supprimé** du protocole v2 (rév. 2, §15.4) : la config n'est
  délivrée que par `welcome.config` puis `settings`. `/overlay/pair/consume` renvoie uniquement
  `clientToken`, `guildId` et `sessionMode` ; l'overlay ne fait plus aucune requête REST de config
  (`overlayRoutes.ts:293-315` pour l'ancien contrat v1).
- `showTextDefault` v1 est constant `true` ; conservé pour parité.
- Client : apply idempotent (les `settings` peuvent être dupliqués).

### 6.6 `ack`

```json
{"v":2,"type":"ack","id":"srv-ack-0001","ts":1794182400000,"payload":{"ref":"cli-stop-request-0001","ok":true}}
```

```json
{"v":2,"type":"ack","id":"srv-ack-0003","ts":1794182400000,"payload":{"ref":"cli-media-trigger-0002","ok":false,"error":{"code":"read_only","message":"Session en lecture seule : déclenchement refusé."}}}
```

```json
{"v":2,"type":"ack","id":"srv-ack-0004","ts":1794182400000,"payload":{"ref":"cli-media-trigger-0003","ok":true,"outcome":"queued","position":2,"jobId":"clx7q2x0b0005abcd1234efgh"}}
```

- `ref` = `id` de la trame C→S acquittée.
- `ok:true` → `error` omis. `ok:false` → `error {code, message}`.
- `outcome` (optionnel) : résultat d'un `media.trigger` accepté, `"playing"` si le média démarre
  immédiatement, `"queued"` s'il attend dans la file de la guilde. Omis pour les autres `ack` et
  quand le statut du job n'a pas pu être relu.
- `position` (optionnel) : rang **1-based** du job parmi les jobs `PENDING` de la guilde, dans
  l'ordre du moteur (`submissionDate ASC`, `id ASC`). Présent avec
  `outcome:"queued"` lorsque le rang est connu, omis sinon.
- `jobId` (optionnel) : identifiant canonique du job créé par un `media.trigger` accepté. Toujours
  présent quand `ok:true`, omis pour les autres requêtes et pour un échec d'enfilement.
- Les trois champs sont **omis** (`skip_serializing_if`) quand ils sont absents ; un client qui ne
  les connaît pas reste compatible.
- Codes d'erreur d'ack : `read_only`, `item_not_found`, `media_not_ready`, `invalid_payload`,
  `bad_request`, `not_seekable`, `rate_limited`, `nothing_playing`, `internal_error`.
- Les messages de flux (`playback.state`, `playback.ended`, `heartbeat`, `error`) ne sont
  **jamais** acquittés (économie de trames) ; seules les requêtes (`stop.request`,
  `pause.request`, `seek.request`, `media.trigger`, `peers.request`) le sont.

### 6.7 `error` (S→C)

```json
{"v":2,"type":"error","id":"srv-error-0001","ts":1794182400000,"payload":{"code":"dispatch_failed","message":"Aucun overlay actif n'a pu charger le média.","jobId":"clx7q2x0b0001abcd1234efgh"}}
```

Erreur **non fatale** : la connexion reste ouverte. `ref` et `jobId` sont facultatifs (omis si
absents). Codes : `dispatch_failed`, `media_unavailable`, `internal_error`. Utilisation : le
serveur signale un échec de dispatch/chargement média que l'overlay peut afficher discrètement
(v1 n'avait aucun équivalent S→C : l'`overlay:error` v1 est C→S uniquement
`server/src/types/module.d.ts:38-61`). Le client ne doit jamais fermer ni réessayer à cause de ce
message. **Émission effective (rév. 4)** : `dispatch_failed` est émis quand un `play` avec média
n'a pu être délivré à aucun socket de la room alors que des overlays y sont connectés ; `internal_error`
est émis quand un `stop.request` échoue côté moteur après son `ack`. Un échec d'enfilement de
`media.trigger` est désormais signalé par l'`ack` `ok:false` (`internal_error`), sans trame `error`
supplémentaire. `media_unavailable` reste réservé aux hooks média Phase 5.

### 6.8 `media.ingestion`

```json
{"v":2,"type":"media.ingestion","id":"srv-ingestion-000001","ts":1794182400000,"payload":{"ingestionId":"0b0e7f5c-6f4b-4f1e-9d6a-6a0f7c2f1a11","ok":true,"created":true,"itemId":"clx7q2x0b0004abcd1234efgh"}}
```

```json
{"v":2,"type":"media.ingestion","id":"srv-ingestion-000002","ts":1794182400000,"payload":{"ingestionId":"1c1f8a6d-7a5c-4a2f-8e7b-7b1a8d3a2b22","ok":false,"error":{"code":"unsupported_media"}}}
```

- Émis à la fin d'une ingestion asynchrone lancée par `POST /overlay/media-board/items`
  ou `/upload` (réponse `202 {ingestionId}`).
- Destinataire : **toutes** les sockets WebSocket du client overlay demandeur (même
  `clientId`), y compris une socket ouverte après la requête HTTP.
- `ok:true` : `created` (`true` = nouvel item, `false` = média déjà épinglé) et
  `itemId` sont présents. `ok:false` : `error {code, message?}` avec le vocabulaire
  REST (`media_ingestion_failed`, `unsupported_media`, `internal_error`, ...).
- Si aucun socket n'est connecté, le résultat reste disponible via
  `GET /overlay/media-board/ingestions` pendant une heure.

### 6.9 `board.changed`

```json
{"v":2,"type":"board.changed","id":"srv-board-000001","ts":1794182400000,"payload":{"change":"added","itemId":"clx7q2x0b0004abcd1234efgh"}}
```

- `change` ∈ `added` | `updated` | `deleted` ; `itemId` est l'identifiant canonique de
  l'item concerné.
- Diffusé à toutes les sockets de la guilde après chaque mutation du board : ajout
  (overlay, `POST /ingest` avec `saveToBoard`, commande Discord `/media-add`),
  modification (`PATCH`) et suppression (`DELETE`, purge du board depuis le panneau).
- Pour une ingestion asynchrone, `added` n'est émis que si `created:true` ; un média
  déjà épinglé ne produit pas de second `board.changed`.
- Fin d'un flux progressif : `updated` quand le média est prêt. En cas d'échec, la
  carte créée par l'ajout est retirée (`deleted`) ; une carte qui existait avant
  (média remplacé) reste et reçoit `updated` : relue, elle porte `processing:false`
  et `failed:true` (champs de l'item, `server-overlay.md`).

### 6.9.1 `soundboard.changed`

```json
{"v":2,"type":"soundboard.changed","id":"srv-soundboard-changed-0001","ts":1794182400000,"payload":{"guildId":"123456789012345678"}}
```

- La soundboard personnelle du membre a changé (réglage d'un son, catégorie, ordre) :
  l'overlay relit `GET /overlay/soundboard` (`docs/rust/server-overlay.md` §7.7).
- Envoyé **seulement** aux sockets des appareils actifs de ce membre dans la guilde, jamais à
  la room entière : la soundboard d'un membre ne regarde pas les autres.
- Aucun détail du changement dans le payload : la soundboard tient en une lecture, l'overlay
  la relit en entier.
- Un média qui entre au board ou en sort change toutes les soundboards de la guilde sans
  `soundboard.changed` : le `board.changed` diffusé à la guilde (`added`, `deleted`) suffit
  pour relire.
- Un overlay antérieur ne connaît pas ce type : il l'ignore et garde sa session
  (`apps/lc-overlay/src/net/ws.rs`, `unknown_server_message_type`).

### 6.10 `pause`

```json
{"v":2,"type":"pause","id":"srv-pause-0001","ts":1794182400000,"payload":{"paused":true,"jobId":"clx7q2x0b0001abcd1234efgh","remainingMs":84000}}
```

```json
{"v":2,"type":"pause","id":"srv-pause-0002","ts":1794182400000,"payload":{"paused":false,"jobId":"clx7q2x0b0001abcd1234efgh"}}
```

- Émis à toute la room de guilde après un `pause.request` accepté (§5.9), y compris à
  l'appareil demandeur : l'état partagé est la seule source de vérité, chaque renderer applique la
  pause/résumé sans renvoyer de nouvelle demande.
- La reprise est aussi émise, sans demande, quand le job en pause se termine autrement que par un
  `stop` (fin sur un overlay, libération après une révocation) : les autres le garderaient figé.
- `paused` : `true` = lecture figée pour tous les appareils. `jobId` : job concerné, omis si la
  reprise ne vise plus de job. `remainingMs` : présent à la pause et omis à la reprise.
- Un overlay qui rejoint pendant la pause reçoit aussi `welcome.paused:true` et un `currentJob` au
  `remainingMs` figé (§6.1) ; il rend le média sans le lancer.
- La pause n'est pas un `stop` : aucun `playback.ended`, aucune libération du job. À la reprise, le
  job repart de `startedAt` comme si le temps ne s'était pas écoulé.

### 6.11 `seek`

```json
{"v":2,"type":"seek","id":"srv-seek-0001","ts":1794182400000,"payload":{"jobId":"clx7q2x0b0001abcd1234efgh","positionMs":65000,"remainingMs":55000,"paused":false}}
```

- Émis à toute la room de guilde après un `seek.request` accepté (§5.10), y compris à l'appareil
  demandeur : chaque renderer applique la position sans renvoyer de demande.
- `jobId` : job déplacé. `positionMs` : position **absolue** dans le média, offset de départ compris
  (`startOffsetCs/100` sinon `startOffsetSec`, plus le déplacement dans le job) : le renderer peut
  l'affecter directement à `currentTime`. `remainingMs` : restant du job après le seek, au moins
  1 000 ms. `paused` : `true` si la guilde était en pause partagée au moment du seek ; le renderer
  reste alors figé et ne relance pas la lecture.
- Le seek ne modifie ni `durationSec` ni `startOffsetSec` : la fenêtre du job reste la même, seule
  l'ancre de lecture (`startedAt`) est déplacée. Un overlay qui rejoint ensuite reçoit un
  `currentJob` cohérent via la formule §6.1.1, sans message supplémentaire.

---

## 7. Structures de payload — référence

Notation : `T?` = champ optionnel omis si absent ; `T|null` = toujours émis, `null` autorisé ;
`T[]` = tableau JSON.

### 7.1 `HelloPayload`
`{ token: string, appVersion: string, clientId?: string, sessionMode?: SessionMode }`
(v1 : `handshake.auth.token` + `handshake.auth.sessionMode`, `socket-service.ts:145-148` ;
`appVersion` = `getAppVersion()` v1 heartbeat `socket-service.ts:63-74`).

### 7.2 `HeartbeatPayload`
`{ clientId: string, guildId: string, appVersion: string, sessionMode?: SessionMode|null }`
(`index.ts:54-59`).

### 7.3 `PlaybackStatePayload`
`{ jobId: string, state: "playing"|"paused", remainingMs: number|null }`
(`index.ts:67-71`, `legacy-playback-session-utils.ts:77-152` : émission immédiate `playing` puis
1 Hz).

### 7.4 `PlaybackEndedPayload`
`{ jobId: string, reason: "completed"|"manual"|"error" }` (remplace la fin v1
`state:"ended"` + `overlay:stop`, `legacy-playback-session-utils.ts:154-172`).

### 7.5 `ClientErrorPayload`
`{ jobId: string, code: string, message: string }` (`index.ts:61-65`).

### 7.6 `StopRequestPayload` / `PauseRequestPayload` / `PeersRequestPayload`
`StopRequestPayload = { jobId?: string, source?: "user"|"hotkey"|"admin" }` (rév. 2) : `jobId`
absent/null = tous les jobs de la guilde ; `source` informatif, défaut serveur `user`.
`v2_stop_request.json` = `{}` ; `v2_stop_request_user.json` = `{jobId, source:"user"}`.
`PauseRequestPayload = { paused: boolean, remainingMs?: number }` (rév. 5) : `paused:false` =
reprise ; `remainingMs` borné au restant réel du job. `v2_pause_request.json` /
`v2_resume_request.json`.
`SeekRequestPayload = { deltaSec?: number, positionRatio?: number }` (rév. 6) : exactement un des
deux champs ; `positionRatio` dans `[0, 1]` ; les valeurs sont finies.
`PeersRequestPayload = {}` (objet vide obligatoire).

### 7.7 `MediaTriggerPayload`
`{ itemId: string, trigger: "shortcut"|"ui", message?: string }` (`index.ts:73-76`,
`meme-bindings-service.ts:78-116`). `message` a été ajouté après coup : il est absent des
anciens JSON (désérialisé en `None`) et omis à la sérialisation quand il vaut `None`.

### 7.8 `WelcomePayload`
`{ protocolVersion: 2, guildId: string, clientId: string, sessionMode: SessionMode,
serverVersion: string, serverTime: number, config: WelcomeConfig, paused?: boolean,
currentJob?: CurrentJob }`
`WelcomeConfig = { showTextDefault: boolean, defaultMediaTime: number, maxMediaTime: number|null }`
`CurrentJob = PlayPayload & { startedAt: number, remainingMs: number }`
`serverVersion` (rév. 2) : semver simple du serveur, toujours émis ; `currentJob` : au plus un job
`PLAYING` par guilde (§6.1.1) ; `paused` (rév. 5) : pause partagée en cours, omis quand `false`.
(v1 config : `overlayRoutes.ts:293-315`, endpoint supprimé §15.4.)

### 7.9 `PlayPayload`
```
{
  jobId: string,
  media: MediaPayload|null,
  text: { value: string, enabled: boolean },
  author: { name: string, image: string|null, enabled: boolean },
  tweetCard: TweetCardPayload|null,
  durationSec: number,
  durationCs?: number,
  ...champs inconnus tolérés
}
MediaPayload = {
  assetId: string, url: string, mime: string,
  kind: "image"|"audio"|"video"|"live",
  durationSec: number|null, isVertical: boolean,
  startOffsetSec: number|null,
  startOffsetCs?: number|null
}
TweetCardPayload = {
  url: string, html: string, authorName: string,
  authorUrl: string|null, caption: string|null,
  currentStatusId?, videoUrl?, videoMime?, videoIsVertical?, videos?: TweetCardVideo[],
  ...champs inconnus tolérés
}
TweetCardVideo = { url: string, mime: string|null, isVertical: boolean|null,
                   sourceStatusId: string|null, durationSec: number|null }
```
(v1 `index.ts:18-48`, `messagesWorker.ts:44-113`, carte riche
`richOverlayPayload.ts:3-19`).

`durationCs` (entier, optionnel, centièmes de seconde) : durée réellement jouée exacte ;
`durationSec = ceil(durationCs / 100)`. Omis par un serveur historique, auquel cas `durationSec`
fait foi. Le client ne dépasse jamais la fin réelle du média même si `durationCs` est plus grand.
`currentJob` (§6.1.1) étant un `PlayPayload`, il porte le même champ.

**Direct (`kind: "live"`)** : `url` pointe sur `GET /overlay/live/{jobId}?clientId&exp&sig`
(signature sur la clé `live:{jobId}`, durée de vie bornée par `LIVE_URL_TTL_MAX_SEC`), un MP4
fragmenté relayé par le serveur depuis l'endroit où en est le direct. `durationSec`/`durationCs`
ne sont que le garde-fou du serveur (`MEDIA_LIVE_MAX_DURATION_SEC`, 12 h par défaut, réglable à
chaud) : le client n'affiche ni compte à rebours ni progression, n'applique aucun
`startOffset*` et ne quitte l'écran que sur un `stop`. Un flux coupé est rouvert sur la même URL.
Un direct refuse la pause (`ack` `not_pausable`) et le déplacement.

**Clés inconnues (rév. 4)** : `lc-protocol` conserve les clés non modélisées de `PlayPayload` et
`TweetCardPayload` dans un champ `extra` (`#[serde(flatten)] serde_json::Map`), ré-émises à
l'identique lors de la sérialisation (une map vide n'émet aucune clé). Ce round-trip fidèle est
vérifié par un test dédié des fixtures golden.

### 7.10 `StopPayload` / `PausePayload` / `SeekPayload`
`StopPayload = { reason: "manual"|"preempt"|"revoked"|"purge"|"live_ended"|"live_limit", jobId: string|null }`.
`live_ended` : la plateforme a coupé le direct ; `live_limit` : le garde-fou de durée l'a arrêté.
`PausePayload = { paused: boolean, jobId?: string, remainingMs?: number }` (rév. 5) : `remainingMs`
présent à la pause, omis à la reprise ; `jobId` omis quand aucun job n'est visé.
`SeekPayload = { jobId: string, positionMs: number, remainingMs: number, paused: boolean }`
(rév. 6) : `positionMs` absolu dans le média (offset de départ inclus), `remainingMs` au moins
1 000 ms, `paused` reflète la pause partagée au moment du seek.

### 7.11 `PeersPayload`
`{ guildId: string, peers: { clientId: string, label: string }[] }` (`index.ts:78-86`).

### 7.12 `SettingsPayload`
`{ guildId: string, sessionMode: SessionMode, showTextDefault: boolean,
defaultMediaTime: number, maxMediaTime: number|null }`.

### 7.13 `AckPayload`
`{ ref: string, ok: boolean, error?: { code: string, message: string } }`.

### 7.14 `ServerErrorPayload`
`{ code: string, message: string, jobId?: string, ref?: string }`.

### 7.15 `SessionMode`
`"normal" | "invite_read_only"` (`index.ts:16`).

### 7.16 `MediaIngestionPayload`
`{ ingestionId: string, ok: boolean, created?: boolean, itemId?: string,
error?: { code: string, message?: string } }`.
Champs optionnels omis (jamais `null`) : `created`/`itemId` pour un succès, `error` pour
un échec.

### 7.17 `BoardChangedPayload`
`{ change: "added"|"updated"|"deleted", itemId: string }`.

### 7.18 `SoundboardChangedPayload`
`{ guildId: string }` : guilde de la soundboard qui a changé.

---

## 8. URLs média signées (HMAC)

### 8.1 Format

```
{API_URL}/overlay/media/{assetId}?clientId={clientId}&exp={exp}&sig={sig}[&startOffsetSec={n}][#t={n}]
{API_URL}/overlay/media/{assetId}?clientId={clientId}&exp={exp}&sig={sig}[&startCs={cs}]
```

- `exp` : epoch **secondes** UTC = `now + ttl`, avec (rév. 2, §15.1) :
  - `ttl = 300` s pour une **image** (ou une durée inconnue) ;
  - `ttl = clamp(durationSec + 120, 300, 86 400)` pour une **vidéo/audio** dont `durationSec` est
    connu.
  Constantes : `MEDIA_URL_TTL_SEC=300` (plancher), `MEDIA_URL_EXPIRY_MARGIN_SEC=120`,
  `MEDIA_URL_TTL_MAX_SEC=86_400` (plafond 24 h).
- `sig` : `HMAC-SHA256(MEDIA_URL_SECRET, "assetId|clientId|exp")` en **hex minuscule** (64
  caractères). Message signé exactement `{assetId}|{clientId}|{exp}`, sans espaces, `exp` en
  décimal.
- `clientId` : id du client destinataire ; **la signature lie l'URL à ce client**.
- `startOffsetSec` et le fragment `#t=` reproduisent l'URL v1
  (`messagesWorker.ts:74-79`) pour le renderer conservé ; ils ne sont **pas** couverts par la
  signature (impact uniquement sur le seek local, pas sur l'autorisation).
- `startCs` (centièmes de seconde) remplace `startOffsetSec`/`#t=` pour un média progressif :
  il demande une **fenêtre** du même média qui démarre déjà à cette position (le flux grandissant
  n'a pas de taille connue, donc pas de `Range`). Il n'est pas couvert par la signature :
  il choisit une position, pas un accès. Le client lit ces fenêtres lui-même (`fetch` + Media
  Source Extensions) et garde ce qu'il a reçu pendant la lecture : une position déjà reçue ne
  redemande pas de fenêtre, tant que le navigateur ne l'a pas oubliée faute de place.
- `MEDIA_URL_SECRET` : secret serveur (env, `docs/rust/migration-plan.md:150`), jamais exposé.
- Le jeton `?token=` v1 est supprimé ; les URLs signées sont la seule authentification du média.

### 8.2 Émission

- `play` et `welcome.currentJob` portent une URL signée **par client** : ces deux messages sont
  donc émis **socket par socket** (`clientId` du socket) et non en broadcast de room.
- À chaque émission de `play` (y compris dispatch après attente en file ou reconnexion), `exp` est
  recalculé : un job resté longtemps en attente est re-signé au moment du dispatch.
- `stop`, `peers`, `settings`, `welcome` (hors `currentJob`) ne contiennent pas d'URL et peuvent
  être diffusés à la room.
- Un `HEAD`/`Range` doit arriver **avant `exp`**. Une pause prolongée au-delà du TTL n'est **pas**
  supportée en v2 : le client reprend la lecture avec une **nouvelle** URL signée émise par un
  nouveau dispatch `play` ; l'URL existante n'est jamais prolongée silencieusement (rév. 2,
  §15.1).

### 8.3 Vérification serveur (`GET /overlay/media/:assetId`)

| Condition | Réponse |
|---|---|
| `clientId`/`exp`/`sig` absents ou malformés | `403 {"error":"media_url_invalid"}` |
| `sig` invalide | `403 {"error":"media_url_invalid"}` |
| `exp` dépassé | `403 {"error":"media_url_expired"}` |
| asset absent, expiré ou non `READY` | `404 {"error":"media_not_found"}` |
| fichier absent du disque | `404 {"error":"media_not_found_on_disk"}` |
| OK | `200`/`206` stream, `Cache-Control: no-store`, `Accept-Ranges: bytes`, `Content-Type: <mime>` |

Comparaison HMAC en temps constant. `HEAD` supporté (mêmes headers, sans corps). `Range`
invalide → `416` (parité v1 `overlayRoutes.ts:147-198,317+`). Pour un média audio/vidéo,
`startCs` ajoute : `400 {"error":"media_bad_position"}` s'il n'est pas un entier,
`416 {"error":"media_position_out_of_range"}` s'il atteint une durée connue, et
`503 {"error":"media_window_unavailable"}` avec `Retry-After: 1` quand la fenêtre est
refusée (momentanément) ; l'overlay redemande alors la même fenêtre (5 fois, à 1 s
d'intervalle), puis lit le flux depuis son début. Il traite de même `404` et `5xx` ; un
`403` (adresse refusée ou expirée, jamais ré-autorisée) termine la lecture en erreur sans
nouvel essai. Seul `416` marque la fin du média.

> **Décision gelée (rév. 2, §15.1)** : TTL **adaptatif** (formule §8.1). Un `HEAD`/`Range` arrivant
> après `exp` reçoit `403 media_url_expired` et n'est **jamais** ré-autorisé en silence. Une pause
> ou un seek au-delà de `exp` n'est pas supporté : le serveur re-signe l'URL lors du prochain
> dispatch `play` (nouveau message, nouvelle URL), ce qui couvre les jobs longs sans allonger
> indéfiniment la fenêtre de validité.

---

## 9. Modes `normal` / `invite_read_only`

- Mode autoritaire = serveur (`overlay_clients.session_mode` / `sessionMode` du welcome et des
  `settings`), normalisé par `overlayAuth.ts:28-34`.
- `invite_read_only` : le serveur **refuse** `media.trigger` et `stop.request` avec
  `ack {ok:false, error:{code:"read_only"}}`. Les autres messages restent acceptés : `heartbeat`,
  `playback.state`, `playback.ended`, `error`, `peers.request`, et les flux S→C (`play`, `stop`,
  `settings`, `peers`) continuent normalement.
- `hello.sessionMode` et `heartbeat.sessionMode` sont **diagnostiques** : le serveur journalise
  une divergence mais ne modifie pas le mode sur la foi du client (contrairement à v1 où le
  heartbeat écrasait `socket.data.overlaySessionMode`, `socketLoader.ts:199-219`). Un changement
  de mode est poussé par `settings`.
- L'overlay applique aussi localement le mode invité (désactivation préventive des raccourcis,
  v1 `meme-bindings-service.ts:51-116` : refus `guest_mode`), mais **la sécurité est serveur**.

---

## 10. Reconnexion et reprise

- Délais : `1 s → 2 s → 3 s → 3 s → …` (parité v1 socket.io
  `reconnectionDelay:1000, reconnectionDelayMax:3000`,
  `overlay/src/main/services/socket-service.ts:138-149`), sans jitter, compteur remis à 1 s après
  un `welcome` reçu.
- Fermetures `4402` et `4403` : **ne pas retenter** (état terminal, message utilisateur : appareil
  révoqué / overlay obsolète). `4401` : retenter avec backoff mais afficher l'erreur.
- `4403` (rév. 2) : la `reason` est le JSON `{"minVersion":"x.y.z"}` (§1.6) ; le client l'affiche
  et ne retente pas.
- `4409` (rate limit, précision rév. 2) : le client applique un **backoff exponentiel** (1 s, 2 s,
  4 s… plafonné à 30 s) et **jamais plus d'une tentative de reconnexion par seconde** — une boucle
  de reconnexion > 1/s est interdite (protection serveur et respect du quota 20 msg/s).
- À la reconnexion, le client :
  1. ouvre `/ws`, envoie `hello` (mêmes token/appVersion/clientId/sessionMode) ;
  2. attend `welcome` ; si `currentJob` présent, il **adopte** ce job (seek §6.1.1) et remet son
     compte à rebours à `remainingMs` ;
  3. si `currentJob` absent, il efface tout état de lecture local ;
  4. il **jette** les trames `playback.state`/`playback.ended` en attente d'envoi (v1 les
     rejouait après connexion, `socket-service.ts:105-124`) : le `welcome.currentJob` fait foi et
     un `playback.ended` périmé tuerait le job repris ;
  5. il envoie un `heartbeat`, puis reprend la boucle 15 s.
- Plusieurs sockets pour un même `clientId` sont tolérées **dans les plafonds de la rév. 3** :
  au plus **3 par client** et **16 par guilde** (§4) ; au-delà, la nouvelle socket est fermée
  `4409 too_many_connections` sans `welcome`. `peers` déduplique par `clientId` (plafond 8) ;
  `play`/`stop` atteignent tous les sockets de la room. Le serveur ne déconnecte pas l'ancien socket
  sous le plafond ; il disparaît par timeout `45 s` ou déconnexion du client.
- Origine refusée (`1008 origin_not_allowed`) : erreur de configuration, pas de reconnexion
  automatique ; ajouter l'origine côté serveur (`WS_ALLOWED_ORIGINS`/`ADDITIONAL_CORS_ORIGINS`).
- Redémarrage serveur : close `1001` (`server_shutdown`) → reconnexion 1 s, `welcome` sans
  `currentJob` (le scheduler repart de la base), état local effacé.
- Révocation pendant la connexion : le serveur envoie `stop {reason:"revoked", jobId:null}` puis
  ferme `4402` (v1 : `disconnectOverlayClient`, `socketLoader.ts:88-104`, appelé par
  l'admin/ingest après mise à jour de `revoked_at`).

---

## 11. Mapping v1 → v2

| v1 (socket.io / REST) | v2 | Delta de payload |
|---|---|---|
| `connect` avec `handshake.auth.{token,sessionMode}` + `connect_error` | `hello` → `welcome` + close 4401/4402/4403 | token déplacé dans la trame ; erreurs explicites |
| — (nouveau) | `hello.appVersion` < `MIN_OVERLAY_VERSION` → close `4403` + `{"minVersion":"x.y.z"}` | plancher de version overlay (§1.6) |
| `overlay:play` | `play` | mêmes clés ; `media.url` signée et par client |
| `overlay:stop` `{jobId}` | `stop` `{reason, jobId}` | `reason` ajouté ; sentinelle `manual-stop` supprimée |
| `overlay:heartbeat` | `heartbeat` | identique |
| `overlay:error` | `error` (C→S) | identique |
| `overlay:playback-state` (`playing`/`paused`/`ended`) | `playback.state` (`playing`/`paused`) + `playback.ended` | `ended` extrait dans un message dédié |
| `overlay:playback-stop` (renderer → serveur) | `playback.ended` | `reason` ajouté |
| `overlay:meme-trigger` | `media.trigger` | identique |
| `overlay:peers` | `peers` | identique ; `peers.request` ajouté |
| `overlay:stop {jobId:'manual-stop'}` (client) | `stop.request {jobId?, source?}` | `jobId` ciblé, `source` informatif (rév. 2) |
| `overlay:stop {jobId:'manual-stop'}` (serveur) | `stop {reason:'manual', jobId}` | plus de sentinelle |
| révocation = `socket.disconnect(true)` | `stop {reason:'revoked'}` + close `4402` | explicite |
| `GET /overlay/config` (Bearer) | `welcome.config` + `settings` | endpoint **supprimé** (§15.4) ; `serverVersion` dans `welcome` |
| `GET /overlay/media/:assetId` (Bearer ou `?token=`) | URL signée `?clientId&exp&sig` | plus de jeton ; HMAC, TTL adaptatif §8.1 |
| reconnexion socket.io 1 s→3 s | reconnexion native 1 s→3 s + `welcome.currentJob` | reprise d'état ajoutée |
| `/socket.io/` accepté | `426 overlay_outdated` | échec rapide v1 |

---

## 12. Parité des clés JSON (camelCase conservé)

Aucune clé ne change de casse ; le renderer conservé lit les mêmes noms qu'en v1.

| Structure | Clés (camelCase) | Source v1 |
|---|---|---|
| Enveloppe | `v`, `type`, `id`, `ts`, `payload` | nouvelle |
| `hello` | `token`, `appVersion`, `clientId`, `sessionMode` | handshake.auth (`socket-service.ts:145-148`) |
| `play` | `jobId`, `media`, `text`, `author`, `tweetCard`, `durationSec`, `durationCs` (optionnel) | `index.ts:26-48` + nouveau |
| `play.media` | `assetId`, `url`, `mime`, `kind`, `durationSec`, `isVertical`, `startOffsetSec` | `index.ts:28-36` |
| `play.text` | `value`, `enabled` | `index.ts:37-40` |
| `play.author` | `name`, `image`, `enabled` | `index.ts:41-45` |
| `play.tweetCard` | `url`, `html`, `authorName`, `authorUrl`, `caption`, `currentStatusId`, `videoUrl`, `videoMime`, `videoIsVertical`, `videos` | `index.ts:18-24` + `richOverlayPayload.ts:3-19` |
| `videos[]` | `url`, `mime`, `isVertical`, `sourceStatusId`, `durationSec` | `richOverlayPayload.ts:3-19` |
| `stop` | `reason`, `jobId` | `index.ts:50-52` + nouveau |
| `heartbeat` | `clientId`, `guildId`, `appVersion`, `sessionMode` | `index.ts:54-59` |
| `error` C→S | `jobId`, `code`, `message` | `index.ts:61-65` |
| `playback.state` | `jobId`, `state`, `remainingMs` | `index.ts:67-71` |
| `playback.ended` | `jobId`, `reason` | nouveau |
| `media.trigger` | `itemId`, `trigger` | `index.ts:73-76` |
| `stop.request` | `jobId` (optionnel), `source` (optionnel : `user`/`hotkey`/`admin`) | nouveau (rév. 2) |
| `peers` | `guildId`, `peers[].clientId`, `peers[].label` | `index.ts:78-86` |
| `welcome` | `protocolVersion`, `guildId`, `clientId`, `sessionMode`, `serverVersion`, `serverTime`, `config`, `currentJob` | nouveau + `index.ts:102-108` |
| `welcome.config` | `showTextDefault`, `defaultMediaTime`, `maxMediaTime` | `index.ts:102-108` |
| `currentJob` | clés `play` + `startedAt`, `remainingMs` | nouveau |
| `settings` | `guildId`, `sessionMode`, `showTextDefault`, `defaultMediaTime`, `maxMediaTime` | `index.ts:102-108` |
| `ack` | `ref`, `ok`, `error.code`, `error.message` | nouveau |
| `error` S→C | `code`, `message`, `jobId`, `ref` | nouveau |
| URL média (query) | `clientId`, `exp`, `sig`, `startOffsetSec` (option) | remplace `?token=`/`?startOffsetSec=` |

REST conservé hors WS (rév. 2 : inventaire **22 → 21 endpoints**, `GET /overlay/config` supprimé) :
`POST /overlay/pair/consume` (renvoie `clientToken`, `guildId`, `sessionMode` ;
`overlayRoutes.ts:202-291`), `GET|POST /overlay/media-board/items`,
`GET /overlay/media-board/ingestions`, `/overlay/media-board/uploads` (envoi en parties),
`GET /overlay/media-board/media/:assetId`, `/health`, admin
(`docs/rust/migration-plan.md:135-140` — l'annexe A du plan doit être alignée sur ce retrait).

---

## 13. Traitement serveur (mapping vers le scheduler v1)

| Message v2 | Effet serveur v1 équivalent |
|---|---|
| `hello` | auth (§1.2), `join('overlay-guild-'+guildId)`, broadcast `peers`, envoie `welcome`+`settings` |
| `heartbeat` | `updateMany lastSeenAt` ; log divergence de mode (`socketLoader.ts:199-219`) |
| `playback.state` | `scheduler.onPlaybackState` : `playing`/`paused` → `busyUntil` + watchdog (`playbackScheduler.ts:178-237`) |
| `playback.ended` | `completed`/`error` → `onPlaybackEnded` ; `manual` → `onPlaybackStopped` (`playbackScheduler.ts:239-346`) |
| `error` | log structuré uniquement (`socketLoader.ts:221-227`) |
| `stop.request` | `{jobId?, source?}` (source défaut `user`, sans `jobId` = tous les jobs) → `executeManualStopForGuild` ciblé → `stop {reason:'manual'}` (`manualStop.ts:9-60`) |
| `media.trigger` | validation item/média + `createPlaybackJob(source=BOARD)` + `engine.enqueue` → `play` quand la file le réclame, sans interruption du job en cours (`socketLoader.ts:277-338`, `playbackScheduler.ts:922-997`) |
| `peers.request` | broadcast `peers` (`socketLoader.ts:76-86`) |
| envoi `stop {reason:'revoked'}` | après `revoked_at`, **diffusion room du `stop` puis close `4402`** (ordre garanti par la file du socket) ; libération moteur sans second `stop` (`Hub::close_client`, rév. 3) |
| purge admin | `stop {reason:'purge', jobId:null}` via `broadcast_purge` (`engine.stop_all_with_reason`) + libération de tous les jobs (rév. 3 ; v1 `adminRoutes.ts:2747,2776-2831`) |
| plafonds / origine `/ws` | vérifiés à `Hub::register` (3/client, 16/guilde) et à l'upgrade (`Origin` allowlist) ; closes `4409 too_many_connections` / `1008 origin_not_allowed` (rév. 3) |
| dispatch d'un job | `play` émis **par socket** avec URL signée (cf. §8.2) ; `busyUntil = startedAt + durationCs*10 + lock_padding_ms` (durée exacte en centièmes, `lock_padding_ms` inchangé ; parité `playbackScheduler.ts:849-918`) ; job texte-seul = `play` `media:null` compté comme servi (§6.2) |

---

## 14. Fixtures golden

Dossier : `crates/lc-protocol/tests/fixtures/`. Chaque fichier est une trame complète
(enveloppe comprise) ; les tests `tests/fixtures_roundtrip.rs` vérifient syntaxe, type, version 2
et round-trip serde exact.

| Fichier | Sens | `type` | Particularité |
|---|---|---|---|
| `v2_hello_normal.json` | C→S | `hello` | token + clientId + normal |
| `v2_hello_invite_read_only.json` | C→S | `hello` | sessionMode invité |
| `v2_hello_minimal.json` | C→S | `hello` | `clientId`/`sessionMode` omis |
| `v2_welcome_initial.json` | S→C | `welcome` | `serverVersion`, sans currentJob |
| `v2_welcome_reconnect_current_job.json` | S→C | `welcome` | `currentJob` + `startedAt`/`remainingMs` |
| `v2_play_media_resume.json` | S→C | `play` | vidéo, `isVertical:true`, `startOffsetSec:12`, URL signée + fragment |
| `v2_play_text_author.json` | S→C | `play` | `media:null`, texte + auteur actifs |
| `v2_play_tweet_card.json` | S→C | `play` | carte tweet minimale, `media:null` |
| `v2_play_tweet_card_rich.json` | S→C | `play` | carte riche `videoUrl`/`videos[]` (extras `tweetCard`) |
| `v2_stop_manual.json` | S→C | `stop` | `reason:"manual"`, jobId |
| `v2_stop_preempt.json` | S→C | `stop` | `reason:"preempt"`, jobId suspendu |
| `v2_stop_revoked.json` | S→C | `stop` | `reason:"revoked"`, `jobId:null` |
| `v2_stop_purge.json` | S→C | `stop` | `reason:"purge"`, `jobId:null` |
| `v2_peers.json` | S→C | `peers` | 2 overlays triés par label |
| `v2_peers_empty.json` | S→C | `peers` | room vide |
| `v2_settings_normal.json` | S→C | `settings` | mode normal |
| `v2_settings_invite_read_only.json` | S→C | `settings` | mode invité, `maxMediaTime:null` |
| `v2_ack_stop_request_ok.json` | S→C | `ack` | `ok:true` |
| `v2_ack_media_trigger_ok.json` | S→C | `ack` | `ok:true` |
| `v2_ack_read_only.json` | S→C | `ack` | `ok:false`, `error.code:"read_only"` |
| `v2_error_render_failed.json` | C→S | `error` | code renderer `render_failed` |
| `v2_error_dispatch_failed.json` | S→C | `error` | non fatal, `jobId` |
| `v2_heartbeat.json` | C→S | `heartbeat` | parité v1 |
| `v2_playback_state.json` | C→S | `playback.state` | `playing`, remainingMs |
| `v2_playback_ended.json` | C→S | `playback.ended` | `completed` |
| `v2_media_trigger.json` | C→S | `media.trigger` | `shortcut` |
| `v2_media_ingestion_ready.json` | S→C | `media.ingestion` | `ok:true`, `created:true`, `itemId` |
| `v2_media_ingestion_failed.json` | S→C | `media.ingestion` | `ok:false`, `error.code` |
| `v2_board_changed.json` | S→C | `board.changed` | `change:"added"`, `itemId` |
| `v2_soundboard_changed.json` | S→C | `soundboard.changed` | `guildId` seul |
| `v2_stop_request.json` | C→S | `stop.request` | payload vide = tous les jobs |
| `v2_stop_request_user.json` | C→S | `stop.request` | `jobId` + `source:"user"` (rév. 2) |
| `v2_peers_request.json` | C→S | `peers.request` | payload vide |

Constantes partagées par les fixtures : `GUILD=123456789012345678`,
`CLIENT=clx7q2x0b0000abcd1234efgh`, `JOB=clx7q2x0b0001abcd1234efgh`,
`ASSET=clx7q2x0b0003abcd1234efgh`, `ts=1794182400000` ms, `exp=1794182700` s
(`ts` + 300 s), signature factice de 64 hex (non vérifiée par les tests de round-trip).

---

## 15. Décisions

Décisions prises en Phase 0 (rév. 1, validées par le Lead) :

1. **`playback.state` sans `ended`** : `ended` est extrait dans `playback.ended` avec `reason`.
   Une valeur `ended` reçue → close `1002` (`bad_playback_state`). Le renderer doit être adapté.
2. **`stop.request` remplace `overlay:stop {jobId:'manual-stop'}`** ; la sentinelle disparaît du
   fil.
3. **`welcome.currentJob` enrichi** de `startedAt` + `remainingMs` (le plan ne disait que
   `currentJob?`) pour permettre le seek de reprise.
4. **`settings` poussé après `welcome` et à chaque changement** ; l'overlay ne fait plus
   `GET /overlay/config`.
5. **URL média par client** : `clientId` en query (en plus de `exp`/`sig`) car le serveur doit
   vérifier la signature, et signature `HMAC-SHA256(secret, "assetId|clientId|exp")` hex minuscule.
   `startOffsetSec`/fragment `#t=` non signés (seek local uniquement).
6. **`play`/`welcome.currentJob` émis en unicast par socket** (URL signée par client) ;
   `stop`/`peers`/`settings` en broadcast de room.
7. **Codes de fermeture ajoutés** : `1002`, `1003`, `4408`, `4409`, `1001` (timeout liveness et
   arrêt serveur), en plus des 4401/4402/4403/1011 du plan.
8. **Rate limit 20 msg/s = close 4409** (fail-fast) ; `playback.state` excédentaire =
   ignoré ; `peers.request` excédentaire = ignoré. Le client applique un backoff exponentiel et ne
   reconnecte jamais plus d'une fois par seconde (§10).
9. **`hello.sessionMode`/`heartbeat.sessionMode` informationnels** ; mode autoritaire serveur,
   poussé par `settings` (v1 laissait le client écraser `socket.data`).
10. **Pas de remplacement de socket** : plusieurs sockets par clientId tolérés (parité v1), peers
    dédupliqué.

### 15.1 TTL média adaptatif (rév. 2)

Décision Lead : `exp = now + clamp(durationSec + 120, 300, 86 400)` pour une vidéo/audio dont
`durationSec` est connu ; `300` s fixes pour une image sans durée. Le plafond de 24 h est aligné
sur `MAX_PLAYBACK_REMAINING_MS` et couvre les médias longs ; le TTL du board (vignettes) reste à
1 h. Les requêtes `HEAD`/`Range`
doivent arriver **avant `exp`** ; une pause prolongée au-delà du TTL n'est pas supportée en v2 —
le client redémarre le média avec une **nouvelle URL signée** sur un nouveau dispatch `play`.
La signature reste `HMAC-SHA256(MEDIA_URL_SECRET, "assetId|clientId|exp")` (§8.1, §8.2).
Implémenté par `media_url_ttl_sec` dans `crates/lc-protocol/src/lib.rs` et couvert par un test.

### 15.2 `stop.request` : `jobId` et `source` (rév. 2)

Décision Lead : payload `{ "jobId"?: string, "source"?: "user"|"hotkey"|"admin" }`. `source` est
purement informatif (défaut serveur `"user"`) ; `jobId` absent/null = arrêt de **tous** les jobs
de la guilde. Fixtures : `v2_stop_request.json` (payload vide) et
`v2_stop_request_user.json` (`jobId` + `source:"user"`). Type Rust `StopRequestPayload`
(+ enum `StopRequestSource`).

### 15.3 Invariant « au plus un job `PLAYING` » (rév. 2)

Décision Lead : invariant documenté et garanti par le scheduler (Phase 4) : **au plus un job
`PLAYING` par guilde**. Si le serveur détecte plusieurs `PLAYING` (anomalie), il choisit le plus
récent par `startedAt` et journalise un `warn`. Aucun changement de type : `welcome.currentJob`
reste un objet unique (§6.1.1).

### 15.4 `GET /overlay/config` supprimé (rév. 2)

Décision Lead : `GET /overlay/config` est **supprimé** du protocole v2 ; la config n'est délivrée
que par `welcome.config` puis `settings`. `POST /overlay/pair/consume` renvoie uniquement
`clientToken`, `guildId` et `sessionMode` ; `apiBaseUrl`/config ne sont plus dupliqués. L'inventaire
REST passe de **22 à 21 endpoints** — à répercuter en Phase 3 (REST serveur) et Phase 8 (bridge
overlay) et dans l'annexe A de `docs/rust/migration-plan.md` (owner du plan).

### 15.5 `MIN_OVERLAY_VERSION` et `welcome.serverVersion` (rév. 2)

Décision Lead : env `MIN_OVERLAY_VERSION` (défaut `"3.0.0"`, parse semver simple), close `4403`
avec `reason` JSON `{"minVersion":"<x.y.z>"}`, et `welcome` gagne `serverVersion` (string).
Règle de comparaison : `major.minor.patch` lexicographique, suffixe de pré-version ignoré, version
illisible = obsolète (§1.6). Constantes Rust `DEFAULT_MIN_OVERLAY_VERSION`,
`outdated_protocol_reason`, `parse_simple_version`, `is_version_below`.

### 15.6 Durcissement `task-40` / COR-06 & COR-07 (rév. 3)

Décisions appliquées par la rév. 3, sans rupture des structures de payload existantes :

1. **Plafonds de sockets (COR-06)** : `MAX_SOCKETS_PER_CLIENT = 3`, `MAX_SOCKETS_PER_GUILD = 16`
   (constantes du crate serveur `apps/lc-server/src/ws/hub.rs`) ; comptage sous verrou à
   `Hub::register`, close `4409` reason `too_many_connections` avant `welcome`, libération à
   `unregister` (§4).
2. **Origine `/ws`** : allowlist configurable (origine `API_URL`, `http(s)://tauri.localhost`,
   `ADDITIONAL_CORS_ORIGINS`, env serveur `WS_ALLOWED_ORIGINS`, loopback en dev uniquement) ;
   `Origin` hors liste → close `1008` reason `origin_not_allowed` avant `hello` ; absence d'`Origin`
   acceptée. `lc-protocol::close_code` ne contient pas `1008` (code de politique hors spec Rust) :
   le serveur ws utilise la constante littérale `1008` et la raison `origin_not_allowed` (§3).
3. **Jobs texte-seul (COR-07, AUD-A1-001)** : `play` émis avec `media:null` pour les jobs sans
   média ; le socket est compté comme servi (moteur `on_play` > 0) et le job passe `PLAYING`
   (§6.2, §13).
4. **Révocation (COR-07, AUD-A1-002)** : `stop {reason:"revoked", jobId:null}` diffusé à la room
   **avant** la close `4402`, puis libération moteur (`release_playing_without_stop`) sans second
   `stop` (§10, §13).
5. **Purge (COR-07, AUD-A1-003)** : raison dédiée `purge` avec `jobId:null` via
   `AdminHub::broadcast_purge` / `Hub::broadcast_purge` (§6.3, §13) ; `/stop` admin reste `manual`.
6. **Liveness (AUD-A1-008)** : timeout de 45 s mesuré sur le dernier `Pong` reçu (§4).
7. **Peers (AUD-A1-004)** : plafond de **8** pairs explicitement gelé (§6.4).
8. **Timeout HTTP global** : hors protocole WS, diff proposé à l'owner d'`app.rs` (jamais appliqué
   à `/ws`, `/overlay/media/`, `/overlay/media-board/media/` ni `/ingest` ; `408 request_timeout`
   ailleurs) — voir `docs/rust/server-ws.md` §12 et `docs/rust/audit/p1-correctifs.md` (COR-06).

### 15.7 Dette `task-48` / P2-A (rév. 4)

Décisions appliquées par la rév. 4, sans rupture de structure :

1. **Trame > 256 Kio → `4408` (AUD-A1-006)** : la borne d'upgrade passe de 256 Kio à **1 Mio** pour
   que le serveur lise la trame et réponde `4408 frame_too_large` au lieu de laisser axum fermer
   `1006` ; la limite applicative reste 64 Kio (§2, §4). Seul un dépassement > 1 Mio échappe au code
   applicatif.
2. **Validation de `id` (AUD-A1-007)** : `id` vide, uniquement d'espaces, ou > 64 caractères →
   `1002 protocol_error` avant tout traitement du message (§2, §4) ; implémenté par
   `validate_request_id` et testé.
3. **Liveness Pong stricte (AUD-A1-008)** : le tracker `PongLiveness` ne mesure que les `Pong`
   réels ; un `heartbeat` applicatif (ou tout autre message) ne rafraîchit pas la fenêtre, et le
   timeout reste 45 s (§4, §10).
4. **`error` S→C émis** : `dispatch_failed` (aucun socket n'a pu recevoir un `play` média) et
   `internal_error` (échec post-ack de `stop.request`/`media.trigger`) deviennent effectifs ; l'`ack`
   reste la voie des rejets synchrones (§6.6, §6.7). `ref` reste optionnel et n'est pas utilisé par
   le serveur actuel.
5. **Clés inconnues conservées** : `play`/`tweetCard` gagnent `extra` (`#[serde(flatten)]`) avec
   round-trip exact, sans modifier les fixtures golden existantes (§2, §7.9, §16).
6. **Timeout HTTP** : diff hors protocole WS ; exemptions resserrées sur les routes réellement
   *streaming* : `/ws` (exact), `/ingest` (exact/méthodes d'upload), préfixes `/overlay/media/` et
   `/overlay/media-board/media/` ; le reste de l'API reçoit `408 request_timeout` à 30 s — voir
   `docs/rust/server-ws.md` §12. Depuis, `/ingest` n'est plus exemptée : elle garde un budget
   propre de `MEDIA_INGEST_TIMEOUT_MS + 60 s` (`504 ingest_timeout`), cf.
   `docs/rust/server-ingest.md` §3.

Aucun point ouvert protocole : les 5 points (a)–(e) de la rév. 1 sont soldés par §15.1–§15.5, le
durcissement COR-06/07 est acté par §15.6 et la dette P2-A par §15.7.

---

## 16. Implémentation Rust (`crates/lc-protocol`)

- `PROTOCOL_VERSION: u8 = 2` ; constantes : `HELLO_TIMEOUT_MS=5_000`, `MAX_FRAME_BYTES=65_536`,
  `MAX_CLIENT_MESSAGES_PER_SECOND=20`, `PLAYBACK_STATE_MIN_INTERVAL_MS=1_000`,
  `HEARTBEAT_INTERVAL_MS=15_000`, `PING_INTERVAL_MS=15_000`, `PONG_TIMEOUT_MS=45_000`,
  `MEDIA_URL_TTL_SEC=300`, `MEDIA_URL_EXPIRY_MARGIN_SEC=120`, `MEDIA_URL_TTL_MAX_SEC=86_400`,
  `DEFAULT_MIN_OVERLAY_VERSION="3.0.0"`, `PEERS_REQUEST_MIN_INTERVAL_MS=2_000`,
  `MAX_PLAYBACK_REMAINING_MS=86_400_000`, `MAX_MEDIA_TEXT_CHARS=500`, `WS_PATH="/ws"`,
  `LEGACY_SOCKET_IO_PATH="/socket.io/"`, `HTTP_UPGRADE_REQUIRED=426`.
- Types : `Envelope<M>` (implémentation manuelle de `Serialize`/`Deserialize` : les champs
  `type`/`payload` de l'enum sont aplatis au même niveau que `v`/`id`/`ts`), `ClientMessage`/
  `ServerMessage` (enums adjacents `#[serde(tag="type", content="payload")]`), payloads en
  structs camelCase, mode `SessionMode`, `MediaKind`, `PlaybackState`, `PlaybackEndedReason`,
  `StopReason`, `MediaTrigger`, `StopRequestSource`. `WelcomePayload` porte `server_version`
  (obligatoire) ; `StopRequestPayload` porte `job_id`/`source` optionnels ;
  `CurrentJobPayload` aplatit `PlayPayload` + `startedAt`/`remainingMs`.
  Depuis la rév. 4, `PlayPayload` et `TweetCardPayload` possèdent `#[serde(flatten)] extra:
  serde_json::Map<String, Value>` (clés inconnues fidèlement ré-émises) et `PlayPayload` implémente
  `Default` (map vide) pour que les constructeurs hors crate n'aient pas à dépendre de `serde_json`.
- Aides : `close_code::*`, `close_reason::*`, `msg_type::*`,
  `media_signature_input(assetId, clientId, exp)`, `media_url_ttl_sec(kind, durationSec)`,
  `outdated_protocol_reason(minVersion)`, `parse_simple_version`, `is_version_below`,
  `is_frame_too_large(len)`.
- Vérification : `cargo test -p lc-protocol` — tests de `tests/fixtures_roundtrip.rs` :
  round-trip exact des fixtures golden (table fichier → sens → `type`, égalité de
  `serde_json::Value`), rejet de l'ancien nom `meme.trigger`, couverture exhaustive du dossier
  `tests/fixtures/`, constantes, codes de fermeture, séparation
  des sens de message, reprise `welcome.currentJob`, TTL média adaptatif, règle semver,
  `welcome.serverVersion` et préservation des clés inconnues (`unknown_play_and_tweet_card_fields_are_preserved`).
