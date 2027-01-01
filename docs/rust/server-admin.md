# Panneau d'administration — implémentation Rust (Phase 7b)

> Document de référence (SSOT) pour le panneau d'administration du serveur Rust
> 3.0. Contrat fonctionnel d'origine : `docs/rust/admin-panel.md` (analyse du
> legacy `server/src/components/admin/adminRoutes.ts`). Ce document décrit
> l'**implémentation** : fichiers, décisions, contrats exacts, divergences et
> procédures.
>
> Statut : implémenté en Phase 7b (lane `task-18`). Périmètre : panneau
> d'administration uniquement ; la page HTML, le CSS et le JS livrés en Phase 7a
> (`static/admin/`) sont repris **tels quels**, sans modification.

## 1. Périmètre et découpage

Le panneau est servi par le serveur Rust sous le préfixe `/admin` :

| Élément | Décision |
|---|---|
| Page et assets (`/admin/`, `/admin/app.js`, `/admin/styles.css`) | **publics** : aucun token requis pour charger la coquille HTML/JS/CSS |
| 17 routes JSON (`/admin/api/...`) | **protégées** par le token d'administration |
| Token | `ADMIN_UI_TOKEN`, transmis en `Authorization: Bearer` **uniquement** (repli `?token=` supprimé, AUD-COR-05) |
| Restriction réseau | `ADMIN_UI_LOCAL_ONLY=true` (défaut) : seules les connexions loopback |

### Décision E9 — page publique, API protégées

L'analyse de sécurité (`docs/rust/admin-panel.md`, point E9) relevait un
problème d'ergonomie : le JS a besoin du token (`?token=`) puis le stocke en
`localStorage`, mais la page elle-même ne contient aucune donnée sensible. En
v1, la page était **protégée** ; en v2 elle est **publique** (assets seulement).
Le token reste obligatoire pour chaque appel `/admin/api/...`, et cette
décision est couverte par des tests (`page_admin_publique_mais_api_protegee`).
Depuis AUD-COR-05, le token n'est plus accepté dans l'URL : le JS le lit dans le
champ de la page et le conserve en `localStorage`.

## 2. Fichiers livrés

Tout est sous `apps/lc-server/src/http/admin/` (aucun autre fichier du crate
n'a été modifié) :

| Fichier | Rôle |
|---|---|
| `mod.rs` | routeur `/admin`, couche d'en-têtes `secure`, helpers partagés |
| `auth.rs` | extracteur `AdminAccess` (503/403/401), `Authorization: Bearer` uniquement (AUD-COR-05) |
| `hub.rs` | trait `AdminHub`, `NoopAdminHub`, installation `OnceLock` |
| `static_files.rs` | `ServeDir` sur `static/admin`, redirection `/admin` → `/admin/` |
| `overview.rs` | `GET /admin/api/overview` |
| `runtime_settings.rs` | `GET`/`PATCH /admin/api/runtime-settings`, fichier JSON |
| `ingest_authors.rs` | `GET /admin/api/ingest-authors`, `POST /admin/api/ingest-clients` |
| `guilds.rs` | settings partiels, stop, purge, révocation groupée, vidage du board média, détachement Discord d'une guilde |
| `clients.rs` | révocation des clients overlay et ingest |
| `pairings.rs` | liste / purge des expirés / révocation des codes de pairing |
| `queries.rs` | requêtes SQL brutes que les repositories de `lc-db` ne couvrent pas |
| `error.rs` | `AdminError` → `ApiError` (`{"error": code, "message": phrase}`) |
| `tests.rs` | 52 tests d'intégration via `crate::app::router()` |

Les routes sont montées par `admin::router()` appelé sans argument depuis
`http/mod.rs` (fichier hors périmètre de cette lane).

## 3. Montage et ordre des couches

```text
app::router()
  └─ merge …
      ├─ admin::router()
      │    ├─ Router::new()
      │    │    ├─ 17 routes /admin/api/...        (handlers)
      │    │    └─ layer(admin_headers)            ─┐
      │    ├─ merge static_files::router()           │ secure() : no-store,
      │    │    ├─ GET /admin → 308 /admin/          │ nosniff, DENY, CSP admin,
      │    │    └─ nest_service("/admin/", ServeDir) │ Permissions-Policy
      │    └────────────────────────────────────────┘
      └─ autres routeurs (root, health, ws, overlay, ingest…)
  └─ couches globales (ordre extérieur → intérieur) :
       SetRequestId → PropagateRequestId → trace → security_headers
       → cors → CompressionLayer → normalize_errors → rate_limit
       → DefaultBodyLimit(1 Mio)
```

Trois conséquences importantes :

1. **`/admin*` n'est plus exempté du rate limit** (AUD-COR-10) : le panneau est
   soumis au budget « auth » (100 requêtes / 15 min / IP, partagé avec la
   consommation des codes d'appairage) et un bruteforce reçoit
   `429 Too Many Requests` avec `Retry-After`. Seule l'exemption loopback du
   mode développement (`NODE_ENV=development`) subsiste pour les tests locaux.
2. La couche `security.rs` globale posait ses en-têtes en **écrasant** ceux des
   handlers ; le Lead l'a corrigée en `entry(...).or_insert(...)`. La couche
   admin peut donc poser sa CSP stricte avec `insert` sans être écrasée.
3. La même couche `admin_headers` journalise un **audit minimal** des mutations
   (`POST`/`PATCH`/`PUT`/`DELETE` sur `/admin/api/**`) : méthode, chemin seul,
   statut, IP du client et `x-request-id` (corrélation), target
   `lc_server::admin_audit` (AUD-COR-10/A3-012). Ni la query string ni les
   en-têtes ne sont journalisés, pour ne pas exposer un jeton (AUD-COR-05).
4. Autour de cet audit, la couche `http::carry_through` mène chaque mutation à son
   terme, trace comprise, même si le client s'en va ou si le délai de la requête
   expire. Le corps est lu avant, donc toujours borné par ce délai. Un corps de
   plus de 1 Mio ou interrompu est refusé avant le handler par
   `refuse_uncarried`, posé à l'intérieur de `secure()` : la tentative reste
   journalisée, avec son `413` ou son `400`. Les routes
   de connexion en sont exclues : une session que personne ne reçoit est inutile.

### Middleware d'en-têtes (et non `tower-http::set-header`)

`tower_http::set_header` aurait été l'outil naturel, mais la feature
`set-header` n'est pas activée pour `lc-server` et `Cargo.toml` est hors
périmètre de la lane. La couche `secure()` est donc un middleware maison :

```rust
pub(crate) fn secure(router: Router<AppState>) -> Router<AppState> {
    router.layer(middleware::from_fn(admin_headers))
}
```

`admin_headers` pose les en-têtes sur **toutes** les réponses `/admin`
(statique compris) :

| En-tête | Valeur |
|---|---|
| `cache-control` | `no-store` |
| `x-content-type-options` | `nosniff` |
| `x-frame-options` | `DENY` |
| `referrer-policy` | `no-referrer` |
| `permissions-policy` | héritée de la couche globale `http::security` : `camera=(), microphone=(), geolocation=(), payment=(), usb=()` (le panneau ne la redéfinit pas ; la couche globale étant extérieure, elle s'applique après les handlers) |
| `cross-origin-opener-policy` | `same-origin`, posé par la couche globale `http::security` (AUD-COR-18) |
| `strict-transport-security` | `max-age=31536000; includeSubDomains`, posé par la couche globale **uniquement** si le navigateur est en HTTPS (directement ou via `X-Forwarded-Proto: https`) |
| `content-security-policy` | CSP admin (voir ci-dessous) |

### CSP admin

```text
default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline';
img-src 'self' https://cdn.discordapp.com https://media.discordapp.net;
connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'none';
frame-ancestors 'none'
```

- `style-src 'unsafe-inline'` est requis par les deux barres de progression
  d'occupation (le JS pose `style="width:…%"` via `innerHTML`, point E6 connu).
- `img-src` autorise les avatars Discord et les médias servis par le serveur.
- Le test `csp_admin_et_csp_globale_ne_se_recouvrent_pas` vérifie, via
  `app::router()`, que `/admin/` renvoie la CSP admin et que `/health` continue
  de renvoyer la CSP globale (`http::security::CONTENT_SECURITY_POLICY`) sans
  hériter du `no-store`.

## 4. Authentification

L'authentification est un **extracteur axum**, pas un middleware. Un
`middleware::from_fn` posé sur un `Router<AppState>` avant l'hydratation de
l'état ne peut pas extraire `State<AppState>` (et `admin::router()` est appelé
sans argument), d'où le choix suivant :

```rust
pub struct AdminAccess; // Debug + Clone + Copy, sans donnée

impl FromRequestParts<AppState> for AdminAccess {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response>;
}
```

Chaque handler JSON déclare `_access: AdminAccess` en paramètre : la
vérification a lieu **avant** l'exécution du handler, et la signature garantit
qu'un futur endpoint ne peut pas oublier l'authentification.

### Ordre de vérification (identique au legacy)

1. `ADMIN_UI_TOKEN` vide/espaces → **503**
   `{"error":"admin_ui_disabled","message":"La console d'administration est désactivée sur ce serveur."}`
2. `ADMIN_UI_LOCAL_ONLY=true` et IP non loopback → **403**
   `{"error":"admin_local_only","message":"La console d'administration est accessible uniquement depuis le réseau local."}`
   - connect info absent (ex. test unitaire sans `ConnectInfo`) ⇒ considéré non
     loopback, donc **refus**.
3. Token absent ou différent → **401**
   `{"error":"unauthorized","message":"Authentification requise."}`.
4. **Mutations uniquement** (`POST`/`PATCH`/`PUT`/`DELETE`) : origine absente,
   opaque (`null`) ou étrangère → **403**
   `{"error":"invalid_origin","message":"Origine de requête non autorisée."}`
   (AUD-COR-14, voir « Défense CSRF » ci-dessous).
5. Sinon le handler s'exécute.

### Défense CSRF (AUD-COR-14)

Les mutations exigent une origine vérifiée, en plus du Bearer :

- origine lue dans `Origin:` ; à défaut, origine déduite du `Referer:` ;
- acceptée si son autorité correspond à celle de l'en-tête `Host` (même origine
  que le panneau) **ou** à l'origine publique `API_URL` (déploiement derrière un
  reverse proxy qui réécrit `Host`) ;
- `null`, les schémas non HTTP(S) et les origines étrangères sont refusés ;
- les requêtes sûres (`GET`, `HEAD`, `OPTIONS`) ne sont pas concernées ;
- l'authentification reste prioritaire : sans jeton valide, la réponse est
  `401`, l'origine n'étant évaluée qu'après (une mutation authentifiée sans
  origine reçoit `403 invalid_origin`).

Cela prépare une éventuelle session cookie et couvre le cas d'un `Referer`/`Host`
détourné ; aujourd'hui le Bearer seul rend déjà le CSRF inexploitable (un site
tiers ne peut pas poser d'en-tête `Authorization`), c'est une défense en
profondeur. Tests : `csrf_mutation_sans_origine_refusee`,
`csrf_mutation_origine_hostile_refusee`,
`csrf_referer_origine_identique_accepte`,
`csrf_origine_api_url_acceptee_derriere_proxy`,
`csrf_get_avec_origine_hostile_reste_accepte`.

### Lecture du token

- `Authorization: Bearer <token>` **uniquement** (scheme insensible à la casse,
  token trimé non vide). Le repli `?token=` du legacy a été **supprimé**
  (AUD-COR-05) : un jeton ne doit jamais figurer dans une URL, où il finit dans
  les journaux, l'historique du navigateur ou un en-tête `Referer`.
- `app.js` lit le jeton dans le champ de la page et le conserve en
  `localStorage` ; il ne le remet plus dans l'URL (`syncTokenInUrl` /
  `history.replaceState` retirés, vérifiés par le test statique
  `app_js_ne_propage_pas_le_jeton_dans_l_url`).
- Comparaison **à temps constant** : égalité de longueur puis
  `subtle::ConstantTimeEq` (identique à `safeTokenEquals` du legacy).
- Le jeton n'est **jamais** journalisé : ni le middleware de trace (chemin seul),
  ni la normalisation d'erreurs, ni l'audit des mutations (chemin seul).

### IP loopback

Sont acceptés : `127.0.0.0/8` (`Ipv4Addr::is_loopback`), `::1`, et les adresses
IPv4-mappées (`::ffff:127.x.x.x` via `to_ipv4_mapped`). La confiance dans
`ConnectInfo` repose sur `axum::serve(... into_make_service_with_connect_info)`
utilisé par `lib.rs`. Par défaut (`ADMIN_TRUST_FORWARDED_FOR=false`),
`X-Real-IP` et `X-Forwarded-For` ne sont pas consultés pour l'admin : le legacy
suivait `trustProxyHeaders`, mais l'admin reste réservé au loopback sauf
configuration explicite ci-dessous.

Conséquence **derrière un reverse proxy** (AUD-COR-14/A3-011) : le serveur voit
l'IP du proxy (ex. la passerelle bridge Docker), pas celle de l'administrateur.
`ADMIN_UI_LOCAL_ONLY=true` répond alors `403 admin_local_only` même depuis la
machine administrée. Trois options :

1. **recommandé** : garder le serveur lié à `127.0.0.1` (compose par défaut),
   accéder à `/admin/` en local et **ne pas** déclarer `127.0.0.1` dans
   `TRUSTED_PROXIES` (sinon une requête directe sans chaîne échoue fermé) ; le
   token Bearer reste la seule barrière,
2. **proxy local de confiance** : déclarer l'adresse exacte de chaque proxy de
   la chaîne dans `TRUSTED_PROXIES` (liste d'IP séparées par des virgules, pas
   de CIDR) et activer `ADMIN_TRUST_FORWARDED_FOR=true`. `X-Forwarded-For` est
   alors parcouru de droite à gauche : les sauts qui sont eux-mêmes des proxys
   déclarés sont sautés, le premier saut non déclaré est le client. Un client
   dont le pair direct n'est **pas** dans la liste reste jugé sur sa propre
   adresse, même s'il forge un `X-Real-IP: 127.0.0.1` (fail-closed, aucune
   confiance par défaut). Le proxy doit **écraser** `X-Real-IP` et **ajouter**
   (pas recopier) `X-Forwarded-For`. Avec `ADMIN_UI_LOCAL_ONLY=true`, si
   l'adresse cliente résolue est elle-même une adresse de proxy déclarée
   (typiquement `127.0.0.1`), l'accès admin échoue fermé (voir le cas ambigu
   plus bas) : pour administrer à travers un proxy, utiliser l'option 3,
3. si un reverse proxy est indispensable sans proxy déclaré :
   `ADMIN_UI_LOCAL_ONLY=false` **et** exposer l'admin uniquement derrière une
   authentification proxy/TLS, sur un bind réseau restreint
   (`docs/rust/packaging.md` §10.4).

`TRUST_PROXY_HEADERS` (défaut `false`) n'affecte que le rate-limit et obéit à la
même liste. Pour l'admin, l'option dédiée `ADMIN_TRUST_FORWARDED_FOR` (défaut
`false`, AUD-COR-14) est **implémentée** : elle ne prend effet que si le pair
direct figure dans `TRUSTED_PROXIES` ; sans liste, les en-têtes sont ignorés et
un avertissement est journalisé au démarrage. Les deux options résolvent la
**chaîne** `X-Forwarded-For` (`http/proxy.rs`) : `X-Real-IP` ne sert que de repli
quand l'en-tête de chaîne est absent ou ne contient aucun saut non vide (proxy
unique qui l'écrase). Le premier saut étant écrit par le client, un
`X-Forwarded-For: 127.0.0.1` forgé ne passe donc pas pour local.

**Précédence (migration)** : `X-Forwarded-For` prime désormais sur
`X-Real-IP`. Un proxy qui ne pose que `X-Real-IP` en laissant passer un
`X-Forwarded-For` fourni par le client est **non conforme et dangereux** : le
client choisit alors son IP d'audit et de rate-limit, car la chaîne est lue en
premier. Un proxy doit garantir que le saut le plus à droite de
`X-Forwarded-For` est l'adresse de son pair : soit il ajoute son pair à la
chaîne reçue (les sauts forgés à gauche sont alors ignorés), soit il remplace ou
supprime la chaîne reçue ; `X-Real-IP` seul ne suffit plus.

Chaîne absente ou sans saut non vide : repli `X-Real-IP` (validé strictement).
Saut invalide ou non UTF-8 rencontré **avant** le client (donc à sa droite), ou
chaîne entièrement composée de proxys déclarés : échec fermé, aucune IP client
n'est retenue. Un saut invalide situé à gauche du client n'est jamais lu.

Deux proxys chaînés (par exemple NPM puis un second reverse proxy) doivent tous
deux figurer dans `TRUSTED_PROXIES` ; sinon le saut le plus à droite est pris
pour le client et tous les clients derrière lui partagent le même bucket de
rate-limit. L'IP journalisée dans l'audit suit la même résolution : l'adresse du
proxy déclaré n'est jamais enregistrée comme client, une chaîne non résoluble
laisse `clientIp` à `NULL` (voir `docs/rust/admin-console-api.md`).

Cas ambigu et configuration du loopback : avec `127.0.0.1` déclaré dans
`TRUSTED_PROXIES` et `ADMIN_TRUST_FORWARDED_FOR=true`, toute requête dont le
pair direct est ce proxy est jugée sur la chaîne. Une requête **directe** depuis
`127.0.0.1` (sans chaîne) échoue donc fermé, et un client résolu en `127.0.0.1`
aussi (ce saut est lui-même un proxy déclaré) : l'accès direct ne contourne pas
ce cas. Ne pas laisser non plus un proxy loopback **non déclaré** devant
l'admin : son pair `127.0.0.1` serait pris pour un client local, donc tous ses
clients passeraient. Configurations recommandées : soit aucun proxy devant
l'admin, accès direct, et `127.0.0.1` absent de `TRUSTED_PROXIES` ; soit proxy
déclaré avec `ADMIN_UI_LOCAL_ONLY=false`, authentification proxy/TLS et bind
restreint (`docs/rust/packaging.md` §10.4). `ADMIN_TRUST_FORWARDED_FOR=false` ne
change rien au cas d'un proxy loopback non déclaré.

## 5. Assets statiques

### Résolution du dossier

`static_files::router()` cherche, dans l'ordre :

1. variable d'environnement `ADMIN_STATIC_DIR` ;
2. `static/admin` relatif au répertoire courant ;
3. `static/admin` à côté de `current_exe()` ;
4. `current_exe()/../../static/admin` (dev : `target/debug/…`) ;
5. `CARGO_MANIFEST_DIR/../../static/admin` (tests et `cargo run`).

En dernier recours, le chemin `static/admin` est utilisé (un `warn!` est
journalisé si aucun candidat n'existe). Le dossier est résolu **au démarrage**,
pas à chaque requête.

### Routes statiques

- `GET /admin` → **308** `Location: /admin/` (le JS construit des URLs
  absolues ; le slash final est obligatoire, point E15).
- `GET /admin/` → `ServeDir` avec `append_index_html_on_directories(true)`
  (sert `index.html`).
- `GET /admin/app.js`, `/admin/styles.css` → fichiers tels quels, en-têtes
  `secure()` appliqués (dont `no-store`).

## 6. Trait `AdminHub`

Le panneau ne dépend **pas** directement du hub WebSocket réel : il dialogue via
un trait porté par l'état applicatif. `protocole-v2` (`task-17`) implémente ce
trait sur le hub réel ; le câblage est fait dans `serve()`
(`AppState::with_admin_hub(Arc<dyn AdminHub>)`, AUD-COR-14) et `wiring.rs`.

```rust
#[async_trait::async_trait]
pub trait AdminHub: Send + Sync {
    // Synchrone : interrogation d'état, utilisable dans l'overview sans await.
    fn connected_count(&self) -> usize;
    fn connected_for_guild(&self, guild_id: &GuildId) -> usize;
    fn is_connected(&self, client_id: &Uuid) -> bool;
    fn close_client(&self, client_id: &Uuid, code: u16) -> bool;

    // Asynchrone : diffusion d'ordres aux sockets.
    async fn broadcast_stop(&self, guild_id: &GuildId) -> usize;
    async fn broadcast_purge(&self, guild_id: &GuildId) -> usize; // défaut = broadcast_stop
    async fn broadcast_settings(&self, guild_id: &GuildId) -> usize;
}
```

- `NoopAdminHub` (0 / `false`) est l'implémentation par défaut : le panneau
  fonctionne sans hub (utilisé par tous les tests).
- `AppState::with_admin_hub(Arc<dyn AdminHub>)` injecte le hub réel ; plus de
  `OnceLock` global (AUD-COR-14), donc tests hermétiques et double démarrage
  sans réutilisation silencieuse.
- `admin_hub(&AppState)` renvoie `Arc::clone(&state.admin_hub)`.
- Les handlers font `await` sur les broadcasts ; la sémantique des compteurs
  renvoyés (nombre de sockets touchés) est celle de l'implémentation réelle.

## 7. Contrats des 17 routes

Tous les corps sont en JSON, en `camelCase`, dates ISO 8601 UTC
(`to_rfc3339_opts(SecondsFormat::Millis, true)`, suffixe `Z`). Tous exigent
l'authentification (§4). Toute erreur de validation renvoie
`{"error":"<code>","message":"<phrase française>"}` avec le statut indiqué.

### 7.1 `GET /admin/api/overview`

Agrégat du panneau (une requête par famille de données, en parallèle) :

```json
{
  "generatedAt": "2026-11-10T00:00:00.000Z",
  "cache": {"usedBytes": 0, "maxBytes": 5368709120, "remainingBytes": 5368709120, "usedPercent": 0.0},
  "totals": {"guildCount": 0, "overlayClientCount": 0, "overlayConnectedCount": 0, "ingestClientCount": 0, "pairingCodeCount": 0},
  "pairingCodes": {"active": 0, "expired": 0, "total": 0},
  "guilds": [{
    "id": "42", "name": "Guilde 42", "editableName": "Guilde 42", "busyUntil": null,
    "discord": {"kind": "native", "serverId": "42"},
    "settings": {
      "defaultMediaTime": 5, "maxMediaTime": null, "displayMediaFull": false,
      "overrides": {"defaultMediaTime": null, "maxMediaTime": null, "displayMediaFull": null}
    },
    "overlays": {"total": 0, "connectedCount": 0, "clients": [
      {"id": "…", "label": "…", "authorName": null, "authorImage": null,
       "lastSeenAt": null, "createdAt": "…", "connected": false, "sessionMode": "normal"}
    ]},
    "ingest": {"total": 0, "clients": [{"id": "…", "label": "…", "lastSeenAt": null, "createdAt": "…"}]},
    "mediaBoard": {"itemsCount": 0, "usedBytes": 0, "maxBytes": 16106127360, "remainingBytes": 16106127360, "usedPercent": 0.0},
    "playback": {"pending": 0, "playing": 0, "failed": 0, "done": 0}
  }]
}
```

Règles d'agrégation :

- `guilds` = union triée (`BTreeSet<String>` puis ordre `id`) des guildes
  présentes dans `guilds`, `overlay_clients` (actifs), `ingest_clients` (actifs),
  `media_board_items`, `playback_jobs` et `pairing_codes`, plus les guildes
  présentes dans le hub.
- `name` = nom persisté trimé, sinon `Guild {id}` ; `editableName` = nom persisté
  sinon `""` (champ conservé pour le contrat, inutilisé par le JS — point E7).
- `discord` décrit le rattachement : `kind = "native"` pour une guilde dont
  l'identifiant **est** le serveur Discord (`serverId` = `id`), `"linked"` pour
  une guilde indépendante liée (`serverId` = `discord_guild_id`), `"none"` pour
  une guilde indépendante non liée (`serverId = null`). Une guilde sans ligne
  `guilds` est `native` si son identifiant est entièrement numérique, `none`
  sinon. Le rattachement est lu une seule fois via `list_access()`.
- `settings.defaultMediaTime` = valeur persistée sinon `DEFAULT_DURATION`
  (défaut 5) ; `overrides` distingue explicitement « non défini » (`null`) de la
  valeur par défaut.
- `overlays.clients` ne contient que les clients **actifs** (`revoked_at IS
  NULL`) ; `connected` vient du hub ; `sessionMode` est la valeur **wire**
  (`normal` / `invite_read_only`), priorité à la session du socket connecté.
- `ingest.clients` ne contient que les clients actifs, triés
  `(guild_id, label)` puis regroupés par guilde.
- `mediaBoard.usedBytes` = somme des `size_bytes` des médias du board ;
  `cache.usedBytes` = somme des `size_bytes` des médias `READY` **non** présents
  dans `media_board_items` (les deux ensembles sont disjoints, comme le legacy).
- Bornes : `cache.maxBytes = max(1, MEDIA_CACHE_MAX_TOTAL_MB) * 1024 * 1024`
  (défaut 5120 Mio = 5 Gio) ; `mediaBoard.maxBytes = max(1,
  MEDIA_BOARD_MAX_TOTAL_MB) * 1024 * 1024` (défaut 15360 Mio = 15 Gio).
- `usedPercent` : `toPercent(used, max)` = 0 si `max <= 0`, sinon
  `clamp(0..100, round(used/max*100, 2))` ; renvoyé en nombre.
- `busyUntil`/dates absentes → `null` (jamais de date « epoch »).
- La résolution du nom Discord (`resolveDiscordGuildName` dans le legacy) n'est
  **pas** faite ici : le hub n'expose pas cette information en v2. Le nom
  affiché est le nom persisté ou `Guild {id}` (divergence documentée §10).

### 7.2 `GET` / `PATCH /admin/api/runtime-settings`

```json
GET  → {"hasTikTokCookie": false}
PATCH {"tiktokCookie": "sessionid=…"} → {"updated": true, "hasTikTokCookie": true}
```

- `PATCH` : `tiktokCookie`/`youtubeCookie` doivent être des chaînes (`invalid_payload` sinon, 400) ; un contenu non vide qui ne produit aucun cookie exploitable est refusé (`invalid_source_cookie`, 400) au lieu d'être stocké pour rien.
- Normalisation : préfixe `cookie:`/`Cookie:`/`COOKIE:` retiré, espaces
  extérieurs trimés, puis import des formats acceptés (en-tête `Cookie`, tableau
  des DevTools Chrome, fichier Netscape, JSON Cookie-Editor) vers un en-tête
  canonique `name=value; name=value` filtré par domaine du site.
- Le cookie est **stocké en clair** (parité v1) mais n’est **jamais renvoyé** :
  seul `hasTikTokCookie` indique sa présence. La console permet de le remplacer
  ou de le supprimer sans jamais l’afficher.
- Persistance : fichier JSON à côté de la base (voir §8), relecture à chaque
  GET/PATCH, rechargement au démarrage suivant.
- Écart assumé avec le legacy, qui réécrivait `.env` : le fichier de réglages
  runtime est isolé du `.env` pour éviter de modifier l'environnement d'un
  serveur en service (§10).

### 7.3 `GET /admin/api/ingest-authors`

Fusion des auteurs connus : codes de pairing + clients d'ingestion, par
`createdByDiscordUserId` :

```json
{"items": [{"discordUserId": "1001", "displayName": "Alice", "image": null,
            "lastSeenAt": "2026-11-10T00:00:00.000Z", "source": "pairing"}],
 "count": 1}
```

- `source` ∈ `pairing`, `ingest`, `mixed` (fusion des deux origines).
- `displayName` = dernier nom non vide connu, sinon l'identifiant.
- `image` = dernière image non vide connue.
- `lastSeenAt` = `created_at` le plus récent entre les deux sources.
- Tri : `displayName` (insensible à la casse/accents de base), puis
  `discordUserId` — équivalent de
  `localeCompare(..., {sensitivity:"base"})` du legacy.

### 7.4 `POST /admin/api/ingest-clients`

```json
body: {"guildId": "42", "authorDiscordUserId": "1001", "label": "Chrome"}
→ 200 {"created": true,
       "ingestApiToken": "<64 hex, affiché UNE SEULE FOIS>",
       "client": {"id": "…", "guildId": "42", "label": "Chrome-Alice",
                  "defaultAuthorName": "Alice", "defaultAuthorImage": null,
                  "createdByDiscordUserId": "1001", "createdAt": "…"}}
```

- Erreurs 400 dans cet ordre : `invalid_guild_id`, `invalid_author_discord_user_id`,
  `invalid_label`, `author_not_found`.
- L'auteur doit exister dans la fusion du §7.3 (`author_not_found` sinon).
- Label persisté = `"{label}-{displayName}"` (suffixe identifiant si le nom est
  vide), comme `deviceLabel` du legacy.
- **Bornes des libellés** (AUD-COR-14/A3-008) : `label` saisi ≤ **120
  caractères**, sans caractère de contrôle ; le libellé persisté
  `{label}-{auteur}` ≤ **200 caractères** et sans caractère de contrôle. Toute
  violation ⇒ `400 invalid_label`, avant création du client. La borne finale
  rattrape le cas d'un nom d'auteur anormalement long.
- Token : 32 octets aléatoires (`rand::rng().fill_bytes`) en hexadécimal (64
  caractères). **Seul le SHA-256 hexadécimal est stocké** (`token_hash`) ; le
  token en clair n'apparaît que dans cette réponse — ne jamais le journaliser
  (point E12).

### 7.5 `PATCH /admin/api/guilds/{guildId}/settings`

```json
body: {"defaultMediaTime": 9, "maxMediaTime": null, "displayMediaFull": true}
→ 200 {"updated": true,
       "guild": {"id": "42", "defaultMediaTime": 9, "maxMediaTime": null,
                 "displayMediaFull": true, "busyUntil": null}}
```

- Champs tous optionnels ; au moins un doit être présent
  (`invalid_payload` sinon). Sémantique de conversion identique au legacy
  (`toOptionalGuildSettingInt`) :
  - `undefined` (absent) → on ne touche pas ;
  - `null` ou `""` → `null` ;
  - nombre fini → `Math.floor`, puis `<= 0` → `null` ;
  - autre type → `invalid_payload`.
- Upsert de la ligne `guilds` : les champs absents conservent leur valeur
  existante (fusion explicite relue en base) ; `name` et `busy_until` ne sont
  jamais modifiés.
- Diffusion `hub.broadcast_settings(guild_id)` après écriture (le hub réel
  notifiera les overlays connectés).
- `invalid_guild_id` si l'identifiant n'est pas un `GuildId` valide (trim,
  1..=20 chiffres).

### 7.6 `POST /admin/api/guilds/{guildId}/stop`

```json
→ 200 {"stopped": true, "guildId": "42", "releasedCount": 1}
```

Ordre : `hub.broadcast_stop(guild_id)` (équivalent du `io.to(room).emit(STOP,
{jobId:"manual-stop"})` legacy) → libération SQL des jobs `PLAYING`
(`status=DONE`, `finished_at=now`) → `guilds.busy_until = NULL`. Le compteur
`releasedCount` est le nombre de jobs libérés en base. Le legacy appelait en
plus `playbackScheduler.onManualStop` : le scheduler v2 n'est pas exposé au
panneau (divergence §10).

### 7.7 `POST /admin/api/guilds/{guildId}/purge`

```json
body: {"confirmGuildId": "42", "removeOrphanMedia": true, "leaveDiscord": false}   // 2 champs optionnels
→ 200 {"purged": true, "guildId": "42",
       "stop": {"releasedPlayingJobs": 1, "disconnectedOverlaySockets": 2},
       "deleted": {"guildSettings": 1, "overlayClients": 2, "ingestClients": 1,
                   "pairingCodes": 3, "playbackJobs": 5, "mediaBoardItems": 2,
                   "orphanMediaAssets": 1, "orphanMediaFileDeleteErrors": 0},
       "discord": {"serverId": "123456789012345678", "requested": true,
                   "outcome": "left", "error": null}}
```

- Validation : `invalid_guild_id` ; `confirmGuildId` absent ou différent de
  l'identifiant d'URL → `confirm_guild_id_mismatch` ; `removeOrphanMedia` ou
  `leaveDiscord` présent et non booléen → `invalid_payload`.
- Ordre (identique au legacy) : candidates médias **avant** suppression →
  stop (§7.6) → fermeture des sockets de la guilde → suppression
  ingest/overlay/pairing/jobs/board/guilde → purge des médias orphelins →
  départ Discord éventuel.
- `disconnectedOverlaySockets` = nombre de clients overlay connectés dont la
  socket a été fermée via `hub.close_client(uuid, 1000)` (divergence mineure
  §10 : le legacy comptait les sockets déconnectés, ici les clients distincts).
- Média orphelin : candidat s'il est **référencé par la guilde** (board ou
  playback) et plus référencé par aucun board/job après suppression ; son
  fichier `storage_path` est supprimé (`NotFound` toléré, autre erreur →
  `orphanMediaFileDeleteErrors += 1`), puis la ligne `media_assets`.
- Les échecs de suppression des clients d'ingestion ne bloquent pas la purge
  (compteur 0 + `warn!`), comme le legacy.
- `leaveDiscord` (défaut `false`) fait quitter le bot du serveur Discord associé
  après les suppressions. Le rattachement est lu **avant** toute suppression.
  `discord.serverId` est le serveur visé (ou `null`) ; `requested` reprend le
  booléen ; `outcome` vaut `left`, `not_member`, `skipped` (non demandé ou aucun
  serveur Discord) ou `error` (`error` contient alors le message). Une erreur de
  départ ne fait **jamais** échouer la purge (réponse 200 conservée).
- Cette route est la **suppression complète** utilisée par le bouton
  « Supprimer » : toutes les données de la guilde sont effacées, puis le bot
  quitte Discord si `leaveDiscord` est demandé.

### 7.8 `POST /admin/api/guilds/{guildId}/revoke-clients`

Révoque tous les clients actifs de la guilde sans la supprimer : arrêt de la
lecture (`broadcast_stop`, jobs `PLAYING` libérés, `busyUntil` effacé),
`revoked_at` sur les overlays et les clients d'ingestion, fermeture des sockets
overlay avec le code **4402**, `removed_at` sur les membres actifs, puis
suppression des codes de pairing et des invitations en attente. La règle du
dernier admin est volontairement contournée : un nouveau code admin peut être
émis ensuite.

```json
body: {"confirmGuildId": "42"}
→ 200 {"guildId": "42",
       "stop": {"releasedPlayingJobs": 1, "disconnectedOverlaySockets": 2},
       "revoked": {"overlayClients": 2, "ingestClients": 1, "members": 3,
                   "pairingCodes": 2, "invites": 1}}
```

La ligne `guilds`, les réglages, le board média, les jobs de playback, les
médias, la liaison Discord et les codes de liaison Discord sont conservés.
`confirmGuildId` absent ou différent de l'identifiant d'URL → 400
`confirm_guild_id_mismatch`. Une guilde inconnue renvoie 200 avec des compteurs
à zéro.

### 7.9 `POST /admin/api/guilds/{guildId}/media-board/clear`

Supprime uniquement le board média de la guilde, puis les médias devenus
orphelins. Un média encore référencé par un job de playback ou par le board
d'une autre guilde est conservé ; les fichiers ne sont supprimés que sous la
racine média confinée.

```json
body: {"confirmGuildId": "42"}
→ 200 {"guildId": "42",
       "deleted": {"mediaBoardItems": 2, "orphanMediaAssets": 1,
                   "orphanMediaFileDeleteErrors": 0}}
```

La guilde, ses réglages, ses overlays et ses autres données restent intacts.
`confirmGuildId` absent ou différent → 400 `confirm_guild_id_mismatch`.

### 7.10 `POST /admin/api/overlay-clients/{clientId}/revoke`

```json
→ 200 {"found": true, "revoked": true, "clientId": "…", "guildId": "42", "label": "Salon principal"}
```

- `invalid_client_id` (400) si le paramètre est vide ; UUID invalide ou inconnu
  → **404** `overlay_client_not_found` (parité legacy : un identifiant non
  parsable est traité comme introuvable).
- Révoque (`revoked_at = now`) si encore actif ; `revoked` reflète le nombre de
  lignes modifiées (donc `false` au second appel, contrôlé par test).
- Si révoqué, ferme la socket avec le code **4402** via
  `hub.close_client(uuid, 4402)`.

### 7.11 `POST /admin/api/ingest-clients/{clientId}/revoke`

Identique au §7.10, avec 404 `ingest_client_not_found`. Pas de socket à fermer
(les clients d'ingestion sont authentifiés par requête HTTP).

### 7.12 `GET /admin/api/pairing-codes?guildId&status=all|active|expired`

```json
{"items": [{"code": "ACTIF001", "guildId": "42",
            "createdByDiscordUserId": "1001", "authorName": "Alice",
            "expiresAt": "…", "usedAt": null, "createdAt": "…", "isActive": true}],
 "counts": {"total": 1, "active": 1, "expired": 0}}
```

- `isActive` = `usedAt` absent **et** (`expiresAt` absent ou `> now`).
- Le filtre `status` est appliqué **avant** le calcul de `counts` : les
  compteurs portent sur les éléments renvoyés (comportement legacy conservé).
- `guildId` invalide → filtre appliqué mais aucun résultat (pas d'erreur).
- Tri : `created_at` décroissant puis `code`.
- `status` inconnu/vide → `all`.

### 7.13 `DELETE /admin/api/pairing-codes/expired?guildId`

```json
→ 200 {"deletedCount": 1, "guildId": null}
```

Supprime les codes `used_at IS NOT NULL` **ou** `expires_at <= now`,
éventuellement limités à la guilde fournie. `guildId` renvoyé = valeur de la
requête normalisée, `null` si absent.

### 7.14 `POST /admin/api/pairing-codes/{code}/revoke`

```json
→ 200 {"found": true, "revoked": true, "guildId": "42"}
```

- `invalid_code` (400) si le code est vide ; code normalisé en majuscules.
- Introuvable → 404 `pairing_code_not_found`.
- Révoque **seulement** si le code est encore actif (`used_at IS NULL` et non
  expiré) : `used_at = now` **et** `expires_at = now` (comme le legacy : il
  n'existait pas de colonne « révoqué »). Sinon `revoked: false`.

### 7.15 `POST /admin/api/guilds/{guildId}/discord-unlink`

Détache une guilde indépendante de son serveur Discord (sans supprimer la
guilde ni ses données) :

```json
body optionnel: {"leaveDiscord": false}
→ 200 {"unlinked": true, "guildId": "900000000000000001",
       "discord": {"serverId": "123456789012345678", "requested": true,
                   "outcome": "left", "error": null}}
```

- Guilde inconnue → 404 `guild_not_found` ; guilde native (`standalone = 0`) →
  409 `native_guild_unlink` ; guilde indépendante non liée → 409 `not_linked` ;
  `leaveDiscord` présent et non booléen → 400 `invalid_payload`.
- Si la guilde est liée : `discord_guild_id = NULL`, suppression des codes de
  liaison Discord en attente, puis départ éventuel du bot. L'objet `discord` et
  les garanties sont ceux de la purge (§7.7) : `skipped` si non demandé,
  `left` / `not_member` / `error` sinon, et une erreur de départ reste un 200.

## 8. Réglages runtime persistés

Fichier : `admin_runtime.json`, **à côté du fichier SQLite** utilisé par le
serveur.

- Chemin déduit de `DATABASE_URL` (préfixes `sqlite://`, `sqlite:`, `file://`,
  `file:` ; `:memory:`/`mode=memory` → répertoire courant) ;
- Contenu : `{"tiktokCookie": "…"}` (camelCase, JSON indenté) ;
- Écriture **atomique** : écriture de `<fichier>.tmp` puis `rename` — sous
  Windows, `rename` échoue si la destination existe, donc le fichier cible est
  supprimé juste avant ; le reste du système n'observe jamais d'état partiel ;
- Lecture : à chaque GET/PATCH (pas de cache mémoire) ; fichier absent ou
  illisible → valeur par défaut issue de `TIKTOK_COOKIE` (variable
  d'environnement), avec `warn!` si le fichier existait mais était illisible ;
- « Rechargé au boot » = au **prochain démarrage** du serveur, pas en cours
  d'exécution.

## 9. Divergences avec le legacy (assumées et documentées)

| Sujet | Legacy TS | Implémentation v2 | Raison |
|---|---|---|---|
| Page `/admin/` | protégée par token | **publique** (assets), API protégées | décision E9 validée par le Lead |
| `.env` | `PATCH runtime-settings` réécrit `.env` | `admin_runtime.json` à côté de la base | ne pas muter l'environnement d'un process en service ; Lead a validé |
| `disconnectedOverlaySockets` | sockets distincts déconnectés | clients overlay distincts fermés via le hub | le hub v2 (trait) expose les clients, pas les sockets |
| Scheduler | `playbackScheduler.onManualStop` appelé | seul `broadcast_stop` + libération SQL | le scheduler v2 n'est pas exposé au panneau (hub = surface d'intégration) |
| Noms de guilde | `resolveDiscordGuildName` (cache + fetch) | nom persisté sinon `Guild {id}` | pas d'accès Discord dans le panneau ; peut être ajouté plus tard via un service dédié |
| Persistance des codes | `updateMany` Prisma | SQL brut (`queries.rs`) | les repositories de `lc-db` ne couvrent pas ces filtres (guilde, `expires_at` posé à la révocation, suppressions en masse) |
| `editableName` | renvoyé mais inutilisé | renvoyé pour parité | point E7 connu, retrait possible plus tard |

## 10. Tests

Tous les tests passent par `crate::app::router()` — donc à travers les couches
globales (en-têtes, rate limit, limite de corps, normalisation d'erreurs) — et
non seulement par `admin::router()`. Chaque test crée sa propre base SQLite en
mémoire et son dossier temporaire (`DATABASE_URL` pointe dedans), donc
`admin_runtime.json` n'est jamais écrit dans le dépôt.

Fichier : `apps/lc-server/src/http/admin/tests.rs` (52 tests d'intégration,
dont le test statique du JS, plus les tests unitaires de
`auth.rs`/`ingest_authors.rs`).

Couverture par thème :

- **Auth** : 503 token vide ; 403 IP externe ; 401 sans token ; le jeton en
  query string est **refusé** par 401 (AUD-COR-05) ; `ADMIN_UI_LOCAL_ONLY=false`
  accepte un client externe ; page `/admin/` publique alors que l'API est
  protégée.
- **CSRF (AUD-COR-14)** : mutation sans origine → 403 `invalid_origin` ;
  origines hostiles (`https://evil…`, `null`, préfixe trompeur) → 403 ;
  `Referer` de même origine accepté ; origine `API_URL` acceptée derrière proxy ;
  `GET` avec origine hostile toujours accepté. Le harnais pose par défaut
  `Host: 127.0.0.1:40000` et `Origin: http://127.0.0.1:40000` sur les mutations.
- **Jetons hors URL** : `static/admin/app.js` ne contient plus de réécriture
  d'URL avec `token` (test statique `app_js_ne_propage_pas_le_jeton_dans_l_url`).
- **Statique/en-têtes** : 308 `/admin` → `/admin/` ; index + `no-store` + CSP
  admin + Permissions-Policy ; CSP admin (`/admin/`) vs CSP globale (`/health`)
  et absence de `no-store` sur `/health`. HSTS/COOP testés dans
  `http::security` (HSTS émis seulement en HTTPS/`X-Forwarded-Proto`, jamais en
  HTTP direct).
- **Runtime settings** : défauts, PATCH normalisé et persisté
  (`admin_runtime.json` écrit, pas de `.tmp` résiduel), payloads invalides.
- **Overview** : bornes de configuration à vide ; agrégats (board 1 Mio, cache
  2 Mio, 4 statuts de playback, pairing actif/expiré) ; clients actifs
  uniquement et `sessionMode` wire.
- **Guildes** : settings partiels (création puis fusion), erreurs ;
  `stop` libère les jobs `PLAYING` et remet `busy_until` à `NULL` ; purge
  complète (compteurs, fichier orphelin supprimé, média référencé conservé,
  confirmation erronée refusée) ; révocation groupée (clients actifs révoqués,
  membres retirés, pairing/invitations supprimés, guildes/board/liaison
  conservés, guilde inconnue laissée absente) ; vidage du board média (média
  orphelin supprimé, média d'un job conservé, overlays et guilde intacts), avec
  confirmation erronée et token absent refusés.
- **Discord (départ / détachement)** : purge avec `leaveDiscord` sur une guilde
  native (leaver appelé, `left`, ligne supprimée) ; sans `leaveDiscord`
  (`skipped`, leaver non appelé) ; `not_member` et erreur API (200 conservé,
  message renvoyé) ; `leaveDiscord` non booléen → 400. Détachement d'une guilde
  liée (liaison effacée, leaver appelé), refus 409 `native_guild_unlink` /
  `not_linked`, 404 `guild_not_found`. Overview : `kind` `native` / `linked` /
  `none`.
- **Révocations** : overlay (révocation puis `revoked:false`), ingest inconnu
  → 404, UUID invalide → 404 ; route groupée protégée par token et confirmation.
- **Pairing** : liste/filtre/compteurs, purge des expirés, révocation (dates
  posées) et 404.
- **Ingestion** : fusion des auteurs, création de client (token 64 hexadécimal
  affiché une fois, hash SHA-256 en base, label `Chrome-Alice`), erreurs de
  validation, **bornes de libellé** (121 chars → 400, caractère de contrôle →
  400, 120 chars accepté, aucun client en base après refus).
- **Hub** : Noop par défaut, installation unique via `OnceLock` (comportement
  conservé tant que la migration vers `AppState` n'est pas faite par le Lead).

Commandes de vérification (depuis `apps/lc-server`) :

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
$env:CARGO_BUILD_JOBS = "4"
cargo fmt -p lc-server -- --check
cargo clippy -p lc-server --all-targets -- -D warnings
cargo test -p lc-server --lib http::
cargo test -p lc-server
```

### MSRV et CI (AUD-COR-18/A7-012)

`rust-version = "1.85"` est déclaré au workspace mais **invérifiable** avec le
lock actuel : les dépendances Tauri 2 exigent ≥ 1.90 (`tauri-utils 2.10.2`,
`tray-icon 0.25.1`), `time 0.3.55` → 1.88, `uuid 1.29.2` → 1.89. Le job CI
`msrv (1.90)` épingle la MSRV **réelle** vérifiée (`cargo check --workspace
--all-targets --locked`), avec commentaire d'écart dans
`.github/workflows/rust.yml`. Proposition au Lead : aligner
`rust-version`/`clippy.toml:msrv` sur 1.90.

## 11. Runbook et dépannage

### Démarrer le panneau

1. Définir `ADMIN_UI_TOKEN` : vide = connexion par secret désactivée (endpoints admin en 503) ; non vide, il doit contenir au moins 32 caractères, au moins 8 caractères distincts et ne pas répéter un motif plus court, sinon le serveur refuse de démarrer. Changement cassant : un token existant plus court ou trop répétitif bloque le démarrage ; générer un secret avec `openssl rand -base64 32` (voir `deploy/.env.example`).
2. Vérifier que le serveur écoute bien sur la machine administrée
   (`ADMIN_UI_LOCAL_ONLY=true` par défaut, donc accès local uniquement ; en
   conteneur, voir `docs/rust/packaging.md` §10.4).
3. Ouvrir `http://127.0.0.1:<port>/admin/` (slash final obligatoire, la page
   redirige `/admin` → `/admin/`), puis saisir le token dans le champ de la
   page : il n'est plus accepté dans l'URL (AUD-COR-05).

### Problèmes fréquents

| Symptôme | Cause probable | Action |
|---|---|---|
| 503 `admin_ui_disabled` | `ADMIN_UI_TOKEN` vide | définir la variable puis redémarrer |
| 403 `admin_local_only` | accès depuis une IP non loopback ; ou pair direct déclaré (`127.0.0.1`) sans chaîne exploitable ; ou client résolu loopback mais lui-même déclaré proxy (échec fermé) | accéder en direct au serveur **sans** proxy devant l'admin et sans déclarer `127.0.0.1` ; ou proxy déclaré + `ADMIN_UI_LOCAL_ONLY=false` + authentification proxy/TLS (§4 « IP loopback ») |
| 403 `invalid_origin` | mutation sans `Origin`/`Referer`, origine `null` ou étrangère (AUD-COR-14) | envoyer `Origin: <hôte du panneau>` ou `Referer` de même origine ; ne pas appeler l'API depuis un autre site |
| 401 `unauthorized` | token absent/faux | vérifier l'en-tête `Authorization: Bearer` (le `?token=` n'est plus accepté, AUD-COR-05) |
| 429 `too_many_requests` | plus de 100 requêtes / 15 min / IP sur `/admin*` et la consommation des codes d'appairage (budget « auth », AUD-COR-10) | patienter `Retry-After`, ou augmenter la fenêtre si usage légitime |
| 404 `overlay_client_not_found` | identifiant non UUID | le legacy répondait 404 pour un id invalide ; conservé |
| `admin_runtime.json` absent | jamais de PATCH | fichier créé au premier PATCH (défaut = `TIKTOK_COOKIE`) |
| Pas de nom de guilde Discord | pas de résolution Discord en v2 | divergence §9 (nom persisté ou `Guild {id}`) |
| Barres de progression absentes | CSP trop stricte | ne pas retirer `style-src 'unsafe-inline'` (point E6) |

### Sécurité — points d'attention

- Le token admin est comparé à temps constant ; ne jamais le journaliser.
- Les **mutations** exigent en plus une origine vérifiée (`Origin`/`Referer`) —
  défense CSRF même si le Bearer seul rend déjà l'attaque impraticable.
- Les libellés de clients d'ingestion sont bornés (120/200 caractères, pas de
  caractère de contrôle) pour protéger l'UI et la base.
- `security.rs` pose COOP `same-origin` sur toutes les réponses et HSTS
  uniquement quand le navigateur voit du HTTPS (`X-Forwarded-Proto: https`).
- `TRUST_PROXY_HEADERS` ne concerne que le rate-limit ; l'admin lit le socket
  brut, sauf `ADMIN_TRUST_FORWARDED_FOR=true` **et** pair direct déclaré dans
  `TRUSTED_PROXIES` : la chaîne `X-Forwarded-For` est alors parcourue de droite
  à gauche en sautant les proxys déclarés (§4). L'audit journalise cette même
  IP résolue, jamais celle du proxy.
- Le token d'ingestion n'est affiché qu'une seule fois (réponse de création),
  seul son hash est en base.
- La purge est **destructive par défaut** (point E14) et exige
  `confirmGuildId` identique à l'URL.
- La CSP admin et le `no-store` couvrent aussi les assets statiques.

## 12. Hors périmètre / suites possibles

- Résolution du nom de guilde Discord dans l'overview (via un service dédié,
  pas d'appel Discord depuis le panneau).
- Retrait du champ `editableName` si le JS n'en dépend plus (E7).
- Réduction des rafraîchissements automatiques (E11 : overview 2 s, pairing
  12 s) si la charge devient sensible ; depuis AUD-COR-10 `/admin*` est soumis
  au budget « auth » du rate limit (100 req / 15 min / IP), ce plafond est donc à considérer
  avant d'augmenter la fréquence.
- Stockage chiffré du cookie TikTok (actuellement en clair, parité v1).
- Câblage réel du hub : fait (AUD-COR-14, `AppState::with_admin_hub`, plus de
  `OnceLock`).
- **Dette hors lane P2-C** : purge des doublons de dépendances
  `windows-sys`/`winnow` (transitifs Tauri/serenity — seul `windows-sys 0.48.0`,
  inutilisé, peut être purgé en régénérant le lock).
