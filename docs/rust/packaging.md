# Packaging et déploiement du serveur Rust — Phase 9b

> Statut : Phase 9b (2026-11-10). Contrat de l'image de production `lc-server`, workflow
> de publication GHCR, procédure de migration et runbook de rollback.
> Source de vérité du comportement du serveur : `docs/rust/server-core.md` ; persistance :
> `docs/rust/lc-db.md` et `docs/rust/migrator.md` ; plan de bascule :
> `docs/rust/migration-plan.md` §5/§9.

## 1. Objectif et périmètre

L'ancienne image Node 2.x (Node 20 + `pnpm dev`, archivée au tag `legacy-ts-2.0.2`) était un des problèmes de l'audit
(migration-plan, S7) : image de développement, pas de healthcheck, pas de migration au
boot, exécution en root. La Phase 9b la remplace par une image de production :

- binaire Rust `lc-server` compilé en `--release --locked` (version du workspace, **3.1.0**,
  protocole **v2**) ;
- base d'exécution Debian slim, utilisateur **non-root**, `tini` comme PID 1,
  `HEALTHCHECK` sur `/health`, arrêt propre sur `SIGTERM` ;
- `ffmpeg`/`ffprobe` (sondage et transcodage médias) et `yt-dlp` épinglé (ingestion
  TikTok/Twitter) ;
- publication GHCR par CI (tags `server-v*`), avec job de smoke test.

**Hors périmètre Phase 9b** : la bascule de production elle-même (fenêtre de maintenance,
publication de l'overlay, surveillance 30 min) — voir migration-plan §9 ; les handlers
admin et médias complets (Phases 7b/3b) ; la terminaison TLS (assurée par le reverse
proxy, le serveur écoute en HTTP sur le réseau interne).

## 2. Livrables

| Fichier | Rôle |
| --- | --- |
| `deploy/server.Dockerfile` | Image multi-stage builder + runtime. |
| `deploy/server.Dockerfile.dockerignore` | Contexte Docker minimal (BuildKit) : le dépôt pèse ~23 Go. |
| `deploy/docker-compose.yml` | Compose de production (service `lc-server`, volume `./data`, healthcheck JSON) — voir §10. |
| `.github/workflows/server-image.yml` | CI : buildx amd64, push GHCR (**propriétaire unique des tags `livechat-server`**), provenance, smoke test ; actions épinglées par SHA. |
| `docs/rust/packaging.md` | Ce document (contrat, runbooks, mesures, limites). |

Chaîne de release : `server-image.yml` est le **seul** workflow qui publie l'image GHCR.
Le serveur Node et l'overlay Electron 2.x, ainsi que leurs workflows, ont été supprimés du
dépôt ; leurs sources restent consultables au tag `legacy-ts-2.0.2`.

## 3. Contrat de l'image

### 3.1 Stages et reproductibilité

| Élément | Valeur |
| --- | --- |
| Builder | `rust:1.99.1-trixie` (digest `sha256:8a4e90c7946b74626488b1446f712c0fe0ed1a596cbd3d871684bc9c5433ae07`) |
| Runtime | `debian:trixie-slim` (digest `sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0`) |
| Console admin | `node:24-trixie-slim` (même `DEBIAN_RELEASE`) |
| Toolchain Rust | `1.99.1` (host `x86_64-unknown-linux-gnu`), forcée via `RUSTUP_TOOLCHAIN` |
| Build cargo | `cargo build --release --locked -p lc-server --bin lc-server` |
| Parallélisme | `CARGO_BUILD_JOBS=4` (override du `.cargo/config.toml` du dépôt, `jobs=8`) |
| Verrouillage | `Cargo.lock` (`--locked`), base et toolchain épinglées par tag/digest |

**Cache de couches — pas de cargo-chef.** Le workspace contient `apps/lc-overlay`
(Tauri 2 : `build.rs` + dépendances WebKit/GTK). `cargo chef cook` travaille à l'échelle
du workspace et tenterait de compiler ces dépendances, qui ne sont pas installables dans
une image slim (et ne concernent pas le serveur). L'image utilise donc le pattern
« manifestes seuls + sources factices » :

1. copie de `Cargo.toml`/`Cargo.lock`/`rust-toolchain.toml`/`.cargo/config.toml` et des
   `Cargo.toml` de tous les membres du workspace ;
2. génération de sources factices (`src/lib.rs` vide, `src/main.rs` vide, `build.rs` vide
   pour `lc-overlay`) puis `cargo build --release -p lc-server` : seules les dépendances
   de `lc-server` sont compilées, dans une couche qui ne dépend que des manifestes ;
3. `COPY` des vraies sources puis rebuild : seules les crates du workspace local
   (`lc-*`, `lc-server`) sont recompilées.

Résultat : une modification de code ne recompile pas les ~600 dépendances (serenity,
axum, sqlx, tokio, rustls…). Le cache registre/git est monté via
`--mount=type=cache,target=/usr/local/cargo/registry` (+ `git`) ; il est local au démon et
n'est pas nécessaire en CI (cache GHA de `docker/build-push-action`).

### 3.2 Utilisateur, processus, signaux

| Élément | Valeur |
| --- | --- |
| Utilisateur | `livechat` (uid **10001**, gid **10001**), `/bin/false`, home `/app` |
| PID 1 | `tini -- /usr/local/bin/lc-server` (récolte des zombies, forward des signaux) |
| Arrêt | `STOPSIGNAL SIGTERM` → `lc-server` draine (`DRAIN_TIMEOUT = 10 s`) puis ferme SQLite et sort 0 |
| Binaire | `/usr/local/bin/lc-server` (strippé, `--release`) |

Le serveur **n'a pas de flag CLI** : `apps/lc-server/src/main.rs` appelle
`Config::from_env()` puis `lc_server::run(config)`. Toute la configuration est
environnementale ; `LISTEN_ADDRESS` et `PORT` pilotent le bind (`0.0.0.0:PORT` par défaut),
il n'existe pas de `--bind`.
Une configuration invalide ⇒ message `configuration invalide : …` sur stderr et **exit 1**
(sans panic) ; un signal `SIGTERM` ⇒ arrêt propre (code 0 attendu).

### 3.3 Ports, volumes, système de fichiers

| Élément | Valeur |
| --- | --- |
| Port | `3000/tcp` (`EXPOSE 3000`), bind `0.0.0.0:3000` |
| Volume | `/app/data` (`VOLUME`), propriétaire `10001:10001` |
| Base SQLite | `/app/data/livechat.sqlite` (+ `-wal`, `-shm` en WAL) |
| Médias | `/app/data/media` (`MEDIA_STORAGE_DIR`) |

Le volume `/app/data` est **obligatoire** en production (base + médias). Sans volume,
les données vivent dans la couche inscriptible du conteneur et sont perdues au
remplacement. Un volume nommé vide hérite des droits de l'image (uid 10001) : le
processus non-root peut créer la base au premier démarrage (vérifié en smoke).

### 3.4 Variables d'environnement

Défauts posés **dans l'image** (surchargeables par `docker run -e` ou l'orchestrateur) :

| Variable | Défaut image | Obligatoire | Note |
| --- | --- | --- | --- |
| `PORT` | `3000` | non | port d'écoute |
| `LISTEN_ADDRESS` | `0.0.0.0` (défaut du binaire) | non | adresse IP d'écoute ; ne pas la changer dans un conteneur (le port publié n'atteint pas `127.0.0.1`) |
| `API_URL` | `http://localhost:3000` | **oui** (défaut posé) | URL absolue http(s) ; origine CORS + base des URL médias (`{API_URL}/overlay/media/{assetId}`). **À surcharger avec l'origine publique réelle.** |
| `DATABASE_URL` | `sqlite:///app/data/livechat.sqlite` | non | absent/vide ⇒ base désactivée (`/health db=disabled`) ; si configurée mais KO ⇒ exit 1 |
| `MEDIA_STORAGE_DIR` | `/app/data/media` | non | stockage des médias ingérés |
| `BACKUP_DIR` | — (compose : `/app/data/backups`) | non | dossier des instantanés de la base ; absent/vide ⇒ sauvegarde désactivée (`/health backup=disabled`) — §7.3 |
| `BACKUP_INTERVAL_HOURS` | `6` | non | écart entre deux instantanés, de 1 à 168 |
| `BACKUP_KEEP` | `28` | non | instantanés gardés dans `BACKUP_DIR`, de 1 à 1000 (28 = 7 jours) |
| `BACKUP_OFFSITE_MAX_AGE_HOURS` | — | non | de 1 à 720 ; posé, un marqueur `offsite-ok` plus vieux (ou absent) rend `backup=stale` — §7.3 |
| `RUST_LOG` | `info` | non | prioritaire sur `LOG` |
| `ADMIN_UI_LOCAL_ONLY` | `true` | non | AUD-COR-10 : l'API admin n'accepte que le loopback (défaut serveur). Dans un conteneur bridge, le serveur voit l'IP de la passerelle : passer à `false` pour utiliser le panneau (protégé par le bind et `ADMIN_UI_TOKEN`) — §10.4 |
| `MIN_OVERLAY_VERSION` | `3.0.0` | non | contrat 426 `/socket.io` |
| `ADMIN_UI_TOKEN` | `""` | **prod : oui** | secret ; vide ⇒ endpoints admin `503 admin_ui_disabled` ; non vide : ≥ 32 caractères, ≥ 8 distincts, sans motif répété (refus au démarrage — changement cassant ; `openssl rand -base64 32`) |
| `INGEST_API_TOKEN` | `""` | **prod : oui** | secret d'ingestion |
| `MEDIA_URL_SECRET` | `""` | **prod : oui** | clé HMAC des URL médias signées |
| `DISCORD_TOKEN`/`DISCORD_CLIENT_ID` | — | non | optionnels, mais fournis **ensemble** ; absents ⇒ `discord=disabled` |

Secrets : jamais dans l'image ; fournis par l'orchestrateur (variables d'environnement,
secret manager). `Config` masque les secrets dans ses `Debug` et ne lit pas de `.env`.

### 3.5 Healthcheck

`HEALTHCHECK --interval=15s --timeout=3s --start-period=15s --retries=3` exécute
`curl -fsS http://127.0.0.1:${PORT}/health`. Le contrat `/health` répond **toujours
HTTP 200**, y compris `degraded` : le healthcheck Docker valide donc la disponibilité du
processus HTTP, pas la santé métier. Les sondes d'orchestration qui doivent distinguer
`degraded` lisent le JSON (`status`, `db`, `discord`). La clé `backup` (`ok`, `stale`,
`disabled`) ne change pas `status` : le serveur sert toujours ; la sonde externe la lit
(§7.3).

### 3.6 Migrations SQLite

`apps/lc-server/src/app.rs` ouvre la base avec `DbConfig::default()` : `run_migrations =
true`, `check_schema_version = true`, pool max 5, `busy_timeout` 5 s, WAL + FK. Les
migrations embarquées (`sqlx::migrate!` compilé dans le binaire) sont appliquées **au
démarrage**, de façon idempotente, puis `app_metadata.schema_version` doit valoir
`3.0.0`, sinon le démarrage échoue (exit 1).

Conséquences opérationnelles :

- pas de commande/sous-commande de migration dans le binaire serveur (aucun `--migrate`) :
  le démarrage du conteneur migre le schéma ; c'est le comportement actuel de la Phase 3a,
  documenté ici pour ne pas le découvrir en prod ;
- ne **jamais** pointer `DATABASE_URL` vers la base legacy Prisma : le serveur 3.0.0
  appliquerait ses migrations dans ce fichier. La migration de données legacy → schéma 3.0
  est un outil **hors runtime** (`cargo xtask migrate-legacy`, one-shot, base legacy
  ouverte en lecture seule), voir `docs/rust/migrator.md` ;
- mettre à jour une instance = nouveau conteneur sur le même volume : les migrations sqlx
  passent à jour et sont tracées dans `_sqlx_migrations`.

## 4. Build local

Depuis la racine du dépôt (Docker 28.5.2, BuildKit) :

```powershell
docker build -f deploy/server.Dockerfile -t livechat-server:3.1.0 .
docker run --detach --name lc-server-test `
  --publish 127.0.0.1:3000:3000 `
  --volume lc-server-test-data:/app/data `
  livechat-server:3.1.0
```

Rebuild exact (après changement de code, cache deps conservé) :
`docker build -f deploy/server.Dockerfile -t livechat-server:<version> .`

Mise à jour de `yt-dlp` : bumper `ARG YTDLP_VERSION` et `ARG YTDLP_SHA256` en tête du
stage `runtime` (hash officiel dans `SHA2-256SUMS` de la release), rebuild, smoke.

## 5. Mesures locales

<!-- MESURES:DÉBUT -->
Mesures du 2026-11-10, Docker 28.5.2 (BuildKit, context `desktop-linux`, machine Windows 11
8 cœurs/16 threads), image finale `livechat-server:3.0.0`
(id `sha256:6f12a09d2aac18ecf1d0cad29c49cfefa95b738d89bc55b2186a1316e117cf15`).
Deux builds ont été mesurés : un build dit « snapshot » (validation, sources du commit
`068face`) puis le build final depuis l'arbre de travail une fois la lane `http-core`
stabilisée (voir la note en fin de section).

| Mesure | Valeur |
| --- | --- |
| Build à froid, toutes couches (snapshot HEAD) | **116 s** — deps builder 101 s, build des sources réelles 9,7 s, apt/ffmpeg 53 s (stages builder et runtime en parallèle) |
| Rebuild cache chaud (arbre de travail, deps en cache) | **27,6 s** (aucune dépendance recompilée : couches manifests/deps réutilisées ; seules les crates `lc-*` et le binaire sont rebuildés) |
| Contexte Docker transféré | **1,45 Mo** (dépôt complet ~23 Go ; `.dockerignore` BuildKit) |
| Taille image | **575,2 MiB (603,1 Mo — 603 149 752 octets)** — cible < 250 Mo **dépassée ×2,3** (voir ci-dessous) |
| Couche de base | `debian:bookworm-slim` 74,9 Mo |
| Couche ffmpeg/apt | **468 Mo** (`ffmpeg` Debian 5.1.9 + dépendances : libLLVM-15 112 Mo, libicudata 30 Mo, mesa/dri 25 Mo, libz3 23 Mo, x265 16 Mo… ; `--no-install-recommends` déjà utilisé) |
| Couche yt-dlp | 41,2 Mo (binaire standalone épinglé, SHA-256 vérifié au build) |
| Binaire `lc-server` | 19,37 Mo (release strippé, arbre de travail complet — 9,98 Mo sur le snapshot HEAD, la lane Discord étant alors incomplète) |
| Démarrage `docker run` → `/health` 200 | **432 ms** au premier run à froid (page cache vide), **35 ms** à chaud ; `startup_ms` interne du serveur = **30 ms** |
| `/health` (runtime réel) | 200 `{"status":"ok","version":"3.0.0","protocolVersion":2,"db":"ok","discord":"disabled","uptimeSec":0,"activeJobs":0}` ; base SQLite ouverte, migrations sqlx appliquées, `schema_version=3.0.0` |
| Utilisateur | `uid=10001(livechat) gid=10001(livechat)` — non-root ; PID 1 = `tini` |
| `ffmpeg`/`ffprobe` | 5.1.9-0+deb12u1 |
| `yt-dlp` | 2026.10.26 |
| HEALTHCHECK | `healthy` constaté après 20 s (`start_period` 15 s, interval 15 s, exit 0) |
| Données | `/app/data/livechat.sqlite` + `-wal`/`-shm` créés au premier boot, propriétaire 10001:10001, média dir `/app/data/media` ; volume inscriptible (write test OK) ; après arrêt propre le WAL est checkpointé à 0 |
| Arrêt SIGTERM (`docker stop`) | **exit code 0 en 412–456 ms** (drain < 10 s) ; logs : « signal d'arrêt reçu ; arrêt gracieux demandé » → « base SQLite fermée » → « serveur HTTP arrêté proprement » |
| Redémarrage sur le même volume | base persistée (`db:"ok"`) et `/health` 200 en **moins d'1 s** (559 ms au run à froid ; re-mesure à chaud trop rapide pour être significative) |
| `GET /` | `{"service":"livechat-server","status":"ok"}` |
| `GET /socket.io/` | 426 `overlay_outdated` (`minOverlayVersion: 3.0.0`) |
| Mémoire au repos | **≈ 5,9 MiB RSS** (`docker stats`, 12 échantillons : 5,55–5,93 MiB), serveur + `tini` |

**Budget taille : cible < 250 Mo non atteinte (575,2 MiB).** Le surcoût vient à ~78 % de
`ffmpeg` Debian et de ses dépendances d'accélération (LLVM, Mesa/Vulkan, codecs). Pistes,
par ordre de préférence :

1. **ffmpeg statique minimal** compilé dans le builder (seuls les codecs réellement
   utilisés par `lc-media` : H.264/AAC, VP9/AV1 en lecture, remux MP4/WebM) : supprime
   ~400 Mo de bibliothèques partagées ; image estimée ≈ 150–220 Mo. Coût : +5–10 min de
   build (couche mise en cache), options `--disable-everything` + `--enable-*`.
2. **Séparer le worker média** (`ffmpeg`/`yt-dlp`) du serveur HTTP : image serveur
   ≈ 90 Mo, worker dédié (déjà envisagé par l'architecture Phase 4 : ingestion
   asynchrone) — préférable à moyen terme.
3. Accepter 575 Mo en connaissance de cause : budget de stockage/registre GHCR
   confortable, redémarrages fréquents (couples registry→nœud) pénalisés.

Le choix n'est pas tranché en Phase 9b (hors périmètre) ; le contrat ci-dessous est
indépendant de la variante retenue.

**Note sur les builds mesurés.** Un premier build de validation a été fait sur un snapshot
`git archive HEAD` (commit `068face`) car la lane `http-core` modifiait `apps/lc-server` à
cet instant (modules `discord/event_handler.rs` et `discord/runtime.rs` absents → E0583) ;
`deploy/` avait été copié dans le snapshot. Une fois la lane stabilisée (`cargo check -p
lc-server --locked` OK en 32 s), l'image a été rebuildée depuis l'arbre de travail en
27,6 s de cache chaud : c'est cette image (id `6f12a09d…`) qui est mesurée ci-dessus. Le
Dockerfile est inchangé ; en CI, le build se fait toujours sur un checkout propre du tag.
<!-- MESURES:FIN -->

**Passage à Debian trixie (mesures du 2026-12-11).** Le runtime passe de bookworm
(`ffmpeg` 5.1.9-0+deb12u1) à trixie (`ffmpeg` 7.1.6-0+deb13u1). Image locale du même
commit comparée à l'image de production `3.28.0` :

| Mesure | bookworm (`3.28.0`) | trixie |
| --- | --- | --- |
| Taille image | 862 Mo | 859 Mo |
| Couche de base | 74,9 Mo | 78,8 Mo |
| Couche apt (`ffmpeg`, polices, `curl`, `tini`) | 523 Mo | 515 Mo |

Commandes `ffmpeg` du serveur (mêmes arguments que `lc-media`, `-fps_mode cfr` compris),
chronométrées sur l'hôte de production avec son GPU (partagé, `--cpu-shares=256`),
trois tours alternés entre les deux images, médiane en secondes :

| Source | Commande | 5.1 | 7.1 |
| --- | --- | --- | --- |
| H.264 1080p25, 122 s | transcodage NVENC | 10,69 | 8,32 |
| | lecture progressive NVENC | 11,26 | 7,65 |
| | transcodage libx264 | 11,05 | 7,39 |
| H.264 720p60, 120 s | transcodage NVENC | 11,84 | 8,07 |
| | lecture progressive NVENC | 10,69 | 7,71 |
| | transcodage libx264 | 10,59 | 7,35 |
| VP9 1080p25, 60 s | transcodage NVENC | 6,59 | 4,33 |
| | lecture progressive NVENC | 6,39 | 4,04 |
| AV1 1080p25, 60 s | transcodage NVENC | 8,32 | 4,08 |
| | lecture progressive NVENC | 6,63 | 4,06 |

La mesure `ebur128` seule ne change pas (0,6 à 1,3 s selon la source). Le gain vient de la
CLI multithreadée de ffmpeg 7 : décodage, filtres et encodage ne s'attendent plus.

## 6. Publication CI et politique de tags

**Propriétaire unique des tags GHCR.** Seul `.github/workflows/server-image.yml` pousse
`ghcr.io/<owner>/livechat-server` (A7-003). Toutes les actions tierces des workflows CI/release
sont épinglées par commit SHA.

`.github/workflows/server-image.yml` :

- déclencheurs : push de tag `server-v*` (release) et `workflow_dispatch`
  (input `version` au format `X.Y.Z`, option `update_latest`) ;
- garde de version : une version finale (sans `-préversion`) doit être celle de
  `[workspace.package]` dans `Cargo.toml`, que le binaire annonce sur `/health` ;
  une préversion (`3.1.0-beta.1`) peut précéder le bump ;
- permissions : `contents: read`, `packages: write` (GHCR via `GITHUB_TOKEN`) ;
- buildx `linux/amd64` (aucun besoin arm64 aujourd'hui), `provenance: true` (attestation
  SLSA du build), cache GHA (`type=gha,mode=max`) ;
- image : `ghcr.io/<owner>/livechat-server` ;
  - tag push `server-v3.1.0` → tags `3.1.0` **et** `latest` ;
  - `workflow_dispatch` → tag `<version>` (et `latest` seulement si
    `update_latest=true`) ;
- job `smoke` (après build) : pull de l'image publiée, `docker run`, attente `/health`
  (≤ 60 s), vérification de `status`, `version` (celle du workspace), `protocolVersion`
  et `db`, uid/gid **10001** non-root, `ffmpeg`/`ffprobe`/`yt-dlp`, persistance SQLite
  sous `/app/data`, puis `docker stop` (SIGTERM) et vérification `ExitCode == 0`.

Politique de rétention : conserver les tags de version de production (pas de `latest`
comme référence de rollback — **toujours** épingler une version) ; la visibilité du
package GHCR est à aligner sur celle du dépôt ; un tag publié est immuable (pas de
réécriture).

## 7. Runbook de déploiement et rollback

### 7.1 Déploiement d'une nouvelle version (résumé ; bascule complète : migration-plan §9)

1. vérifier la publication de l'image (`docker pull ghcr.io/<owner>/livechat-server:X.Y.Z`) ;
2. sauvegarder le volume : arrêter l'instance, copier `/app/data` (SQLite + médias) —
   en WAL, préférer un arrêt propre, `sqlite3 .backup` ou le dernier instantané
   `livechat-*.sqlite` de `BACKUP_DIR` (§7.3), cohérents tous les trois ;
3. démarrer le nouveau conteneur sur le même volume et le même port, avec les secrets
   (procédure compose : §10) ;
4. attendre `/health` à 200 avec `db:"ok"`, `version` attendue, `protocolVersion:2` ;
5. smoke fonctionnel (overlay : connexion WS, `welcome`, `play` ; admin : page et une
   action) ; surveiller 30 min (migration-plan §9 ligne 121) ;
6. conserver l'ancienne image et la sauvegarde pendant 7 jours.

### 7.2 Rollback

Rollback = **image 3.x précédente + sauvegarde du volume prise avant l'upgrade** (§7.1
étape 2) : les migrations au boot ne sont pas réversibles, l'ancienne image ne doit donc
jamais redémarrer sur une base déjà migrée. Procédure :

1. arrêter le conteneur de la nouvelle version ;
2. mettre de côté son volume `/app/data` (ne pas écraser) pour analyse ;
3. restaurer la sauvegarde (SQLite + éventuels `-wal`/`-shm`, médias), ou un
   instantané d'avant l'upgrade (§7.3) ;
4. redémarrer l'image précédente, épinglée par version, et vérifier `/health` ;
5. publier un correctif avant toute nouvelle tentative.

### 7.3 Sauvegarde automatique, copie dans le cloud et restauration

**Sur le serveur** (`BACKUP_DIR` posé, `apps/lc-server/src/backup.rs`) : au démarrage si
le dernier instantané date de plus d'un intervalle, puis toutes les
`BACKUP_INTERVAL_HOURS`, le serveur écrit `livechat-AAAAMMJJ-HHMMSS.sqlite` (UTC) :

1. `VACUUM INTO` vers `<nom>.tmp`, instantané cohérent pendant que l'ingestion écrit,
   en un seul fichier sans `-wal` ;
2. `PRAGMA integrity_check` sur ce fichier, ouvert en lecture seule ;
3. renommage vers le nom final, seulement si le contrôle répond `ok`.

Un échec laisse les instantanés précédents intacts, ne laisse aucun `.tmp` et réessaie
15 minutes plus tard. Seuls les `BACKUP_KEEP` instantanés les plus récents sont gardés ;
aucun autre fichier du dossier n'est supprimé. L'état se lit dans `/health` (`backup`)
et dans la console admin (vérification « Sauvegarde » : date du dernier instantané,
dernière erreur, âge de la copie dans le cloud).

**Sur l'hôte** (`deploy/backup/offsite.sh`, installé par
`release.ps1 install-backup`, planifié toutes les 6 h) : rclone tourne en conteneur
(`rclone/rclone`, version épinglée), sans rien installer sur l'hôte.

1. copie des instantanés vers `<remote>:livechat/db`, puis suppression de ceux de plus
   de 30 jours dans le cloud ;
2. synchronisation des médias vers `<remote>:livechat/media` ; un média supprimé part
   dans `<remote>:livechat/media-deleted/<date>` au lieu d'être perdu ;
3. `rclone check` du dernier instantané ;
4. une fois par semaine (ou avec `--drill`), essai de restauration : le dernier
   instantané est redescendu **depuis le cloud**, démarré avec l'image en service sur
   `127.0.0.1:3002`, et `/health` doit répondre `db:"ok"` ; le conteneur d'essai est
   ensuite supprimé ;
5. le marqueur `backups/offsite-ok` n'est touché que si tout a réussi.

Un échec sort en non-zéro avec `OFFSITE FAILED: …` et laisse vieillir le marqueur : avec
`BACKUP_OFFSITE_MAX_AGE_HOURS` (par exemple `24`), `/health` passe alors en
`backup:"stale"`.

**Alertes** : un Worker Cloudflare (`deploy/uptime/`) lit `/health` toutes les 10 minutes,
hors de l'hôte, et prévient sur Discord quand le serveur ne répond plus, que `db`,
`discord` ou `engine` tombent, ou que `backup` passe à `stale`. Il envoie un rappel toutes
les 6 h tant que le problème dure, puis un message au retour. Une nightly
(`verification-nightly`, `bombadil-nightly`) qui échoue prévient aussi, depuis GitHub.

La sonde n'est pas un workflow GitHub : Bot Fight Mode défie les runners de GitHub (et ne
se contourne pas par une règle sur l'offre gratuite), et GitHub ne lançait le cron
`*/10` que toutes les 3 à 6 h. La requête d'un Worker vers sa propre zone va droit à
l'origine, sans les réglages de sécurité de la zone : le Worker doit donc être dans le
compte Cloudflare qui gère le domaine. Une panne de Cloudflare lui-même n'est pas
signalée.

Mise en place, depuis `deploy/uptime` (Node 22.19 ou plus récent) :

```powershell
npx wrangler@4.176.0 login
```

```powershell
npx wrangler@4.176.0 secret put LIVECHAT_HEALTH_URL
```

```powershell
npx wrangler@4.176.0 secret put DISCORD_ALERT_WEBHOOK
```

```powershell
npx wrangler@4.176.0 deploy
```

`deploy` crée l'espace KV `UPTIME_STATE` (état du passage précédent) la première fois, et
peut écrire son `id` dans `wrangler.jsonc` : ne pas le committer. La même commande met le
Worker à jour. `npx wrangler@4.176.0 tail livechat-uptime` montre les passages : une ligne
`state: ok` toutes les 10 minutes. Le webhook sert aussi aux nightlies, sous le même nom,
dans les secrets GitHub.

**Restaurer depuis le cloud** (perte du disque de l'hôte, base corrompue) :

1. arrêter le conteneur et mettre de côté son dossier de données, sans l'écraser ;
2. lister les instantanés :
   `docker run --rm -v <rclone.conf>:/config/rclone/rclone.conf:ro rclone/rclone:1.68.2 lsf <remote>:livechat/db` ;
3. redescendre l'instantané choisi et les médias dans un dossier de données neuf :
   `docker run --rm -v <rclone.conf>:/config/rclone/rclone.conf:ro -v <données>:/data rclone/rclone:1.68.2 copy <remote>:livechat/db/<instantané> /data/`,
   puis la même commande avec `copy <remote>:livechat/media /data/media` ;
4. renommer l'instantané en `livechat.sqlite` (aucun `-wal`/`-shm` à côté), puis
   `chown -R 10001:10001 <données>` ;
5. redémarrer l'image **de la version qui a écrit l'instantané ou plus récente** (les
   migrations au boot ne reviennent pas en arrière, §7.2), puis vérifier `/health`
   (`db:"ok"`) et le board.

## 8. Limites, risques et dette

| Sujet | Constat | Mitigation / suite |
| --- | --- | --- |
| Taille d'image | Voir §5 ; `ffmpeg` Debian tire des dépendances d'accélération (LLVM/Mesa/Vulkan) lourdes | Cible < 250 Mo à réévaluer ; options : build ffmpeg statique minimal, ou image média séparée (worker) |
| `ffmpeg` | version Debian trixie `7:7.1.6-0+deb13u1`, mise à jour liée à la distro ; le job CI `media-ffmpeg` tourne sur le même Debian (`DEBIAN_RELEASE` lu dans le Dockerfile) | acceptée (codecs H.264/AAC/VP9/AV1 présents) ; monter de base = rebuild. Depuis ffmpeg 7, l'entrée est lue dans son propre thread : une lecture coupée tôt sur une entrée encore ouverte (stdin) est arrêtée par le serveur, pas par `-t` ; et tout encodage vidéo demande `-fps_mode cfr`, que ffmpeg 5.1 et 6.1 choisissaient seuls pour un MP4 |
| `yt-dlp` | binaire standalone épinglé, mise à jour manuelle (ARG + SHA256) | cadence de revue trimestrielle ou à incident ; vérifier le hash au build |
| TLS | le serveur écoute en HTTP | terminaison TLS au reverse proxy ; `API_URL` doit être l'URL publique https — procédure §10.4 |
| `ADMIN_UI_LOCAL_ONLY` | `true` par défaut depuis AUD-COR-10 ; en conteneur bridge le serveur voit la passerelle | bind `127.0.0.1:3000` par défaut (non joignable LAN) ; pour le panneau : proxy TLS + `ADMIN_UI_LOCAL_ONLY=false` + `ADMIN_UI_TOKEN` long, ou `network_mode: host` — §10.4 |
| Secrets | fournis par l'environnement (pas de fichiers/dotenv) | secret manager / variables d'orchestrateur ; jamais dans l'image ni les logs |
| SQLite | un seul écrivain, volume local | une seule réplique ; instantanés automatiques copiés dans le cloud, restauration essayée chaque semaine (§7.3) ; pas de multi-nœuds partagés |
| Migrations auto au boot | comportement Phase 3a | documenté §3.6 ; sauvegarde avant upgrade ; ne jamais pointer une base legacy |
| Attestations/provenance | `provenance: true` en CI | vérifier l'attestation au pull (`docker buildx imagetools inspect`) |
| Smoke CI | vérifie `/health` et le non-root, pas le comportement fonctionnel complet | tests de parité Phase 9a (harnais) en complément |

## 9. Écarts constatés par rapport au brief initial

- **`API_URL` n'était pas listé dans les variables du brief** : c'est pourtant la seule
  variable *requise* de `Config::from_env()`. L'image pose un défaut
  `http://localhost:3000` (démarrage possible) et la documentation impose de la
  surcharger avec l'origine publique.
- **`--bind` n'existe pas** : le brief proposait `lc-server --bind 0.0.0.0:3000` ; le
  binaire n'a aucun flag, le bind vient de `LISTEN_ADDRESS` (défaut `0.0.0.0`) + `PORT`.
- **Migrations** : pas de sous-commande ; auto-migration idempotente au boot
  (`sqlx::migrate!` + `schema_version`), documentée §3.6.
- **Healthcheck `degraded`** : `/health` répond 200 même dégradé ; le healthcheck Docker
  ne détecte donc pas `db=down` (les sondes métier doivent lire le JSON).
- **Budget taille d'image** : 575,2 MiB mesurés pour une cible < 250 Mo ; le surcoût est
  celui de `ffmpeg` Debian et de ses dépendances (~468 Mo). **Accepté pour la 3.0.0 par
  le Lead** (déviation documentée, voir §11) ; follow-up 3.1 : ffmpeg statique minimal ou
  worker média séparé.

## 10. Compose de production (v3)

`deploy/docker-compose.yml` décrit le service `lc-server` en Compose Specification
(Docker Compose v2.40+ ; pas de clé `version:` obsolète).

### 10.1 Contrat du service

| Élément | Valeur |
| --- | --- |
| Image | `${LIVECHAT_IMAGE:-ghcr.io/quentingimenez/livechat-server:3.1.0}` |
| `container_name` / projet | `livechat-server` / projet `livechat` |
| Redémarrage | `restart: unless-stopped` |
| Environnement | `env_file: .env` + surcharges explicites (`PORT=3000`, `DATABASE_URL=sqlite:///app/data/livechat.sqlite`, `MEDIA_STORAGE_DIR=/app/data/media`, `ADMIN_UI_LOCAL_ONLY=true`, `RUST_LOG=info`) |
| `API_URL` | **obligatoire** : `${API_URL:?API_URL requis …}` ⇒ `config`/`up` échouent sans elle (pas de défaut silencieux en production) |
| Ports | `127.0.0.1:3000:3000` (AUD-COR-10) : exposition sur l'hôte uniquement, jamais le LAN par défaut ; le reverse proxy hôte assure TLS et l'exposition publique — §10.4 |
| Données | bind mount `./data:/app/data` (SQLite `livechat.sqlite` + `-wal`/`-shm` + `media/`) |
| Healthcheck | `curl /health` **+ vérification du JSON `db:"ok"`** (un 200 seul ne suffit pas, `/health` répond 200 même dégradé) — interval 15 s, timeout 3 s, start_period 15 s, 3 essais |
| Arrêt | `stop_grace_period: 20s` (drain serveur 10 s + marge, exit 0 attendu) |
| Durcissement | `security_opt: no-new-privileges:true` ; pas de `read_only` (SQLite et l'ingestion média écrivent dans `/app/data`) |
| Logs | `json-file`, rotation `max-size: 10m`, `max-file: 3` |
| Réplicabilité | **une seule instance** (SQLite mono-écrivain) ; limites mémoire commentées (POC ≈ 6 MiB au repos) |

Fichier `deploy/.env` (non versionné, permissions `600`) — modèle :

```dotenv
# deploy/.env — production, ne jamais committer
LIVECHAT_IMAGE=ghcr.io/quentingimenez/livechat-server:3.1.0
API_URL=https://livechat.example.com
ADMIN_UI_TOKEN=<secret admin>
INGEST_API_TOKEN=<secret ingest>
MEDIA_URL_SECRET=<secret URLs médias>
# optionnels (défauts du compose) :
# DATABASE_URL=sqlite:///app/data/livechat.sqlite
# MEDIA_STORAGE_DIR=/app/data/media
# RUST_LOG=info
# paire complète ou aucune :
# DISCORD_TOKEN=<secret>
# DISCORD_CLIENT_ID=<id>
```

`ADMIN_UI_TOKEN`, `INGEST_API_TOKEN` et `MEDIA_URL_SECRET` doivent être fournis par le
secret manager de l'hôte ; `deploy/.env` n'est qu'un point d'injection. **Attention** :
`docker compose config` affiche les valeurs interpolées — ne pas rediriger sa sortie vers
des logs partagés. Follow-up hors périmètre : ajouter `deploy/.env` et `deploy/data/` au
`.gitignore` racine.

### 10.2 Procédure d'exploitation

Depuis la racine du dépôt :

```powershell
# préparation (Linux : mkdir -p data && chown 10001:10001 data ; Docker Desktop : automatique)
docker compose -f deploy/docker-compose.yml config -q      # validation + interpolation
docker compose -f deploy/docker-compose.yml pull           # image GHCR (ou build local, §4)
docker compose -f deploy/docker-compose.yml up -d
docker compose -f deploy/docker-compose.yml ps             # attendre "healthy"
docker compose -f deploy/docker-compose.yml logs -f --tail=100 lc-server
```

Vérification : `/health` doit renvoyer `status:"ok"`, `db:"ok"`, `version:"3.0.0"`,
`protocolVersion:2` ; `docker exec livechat-server id` doit afficher `uid=10001`.
Arrêt/upgrade : `down` (les données de `deploy/data` sont conservées ; le compose n'a
aucun volume nommé), upgrade = `pull` + `up -d` (recréation du conteneur, données
conservées), rollback = §7.2. Sauvegarde : le compose pose
`BACKUP_DIR=/app/data/backups`, les instantanés arrivent donc dans `deploy/data/backups`
(§7.3) ; à la main : arrêt propre puis copie de `deploy/data` (ou
`sqlite3 deploy/data/livechat.sqlite ".backup 'sauvegarde.sqlite'"`).

Smoke local sans GHCR : `LIVECHAT_IMAGE=livechat-server:3.0.0 docker compose -f deploy/docker-compose.yml up -d`
(l'image locale validée au §5).

### 10.3 Vérification locale du 2026-11-10

- Le fichier est un YAML valide (parse `yaml.safe_load` : projet `livechat`, service
  `lc-server`, healthcheck conformé) et `${API_URL:?...}` est bien contraignant : sans
  `API_URL`, `docker compose config` échoue avec
  `required variable API_URL is missing a value: API_URL requis (origine publique, …)`.
- La commande de healthcheck du compose a été validée contre l'image réelle
  (`docker exec` + script via stdin, pour éviter les artefacts de quoting PowerShell) :
  elle sort en **exit 0** sur le `/health` réel et en **exit 1** sur un JSON
  `{"status":"degraded","db":"down"}` — elle détecte donc bien la dégradation SQLite,
  contrairement au seul code HTTP 200.
- La validation complète (`config` rendu, `up -d`, smoke `/health`, `down`) **n'a pas pu
  être exécutée dans cette session** : l'environnement de l'agent interdit l'accès au
  fichier de secrets `deploy/.env` (safety net), et Compose refuse de rendre la config
  tant que ce fichier n'existe pas (`env file … not found`). Ce n'est pas un défaut du
  compose : les commandes de §10.2 sont à exécuter par l'opérateur (ou en CI) après
  création de `deploy/.env`. L'image `livechat-server:3.0.0` est présente sur le poste et
  déjà validée (smoke §5), l'override `LIVECHAT_IMAGE` permet ce smoke sans GHCR.

### 10.4 Exposition réseau, TLS et accès au panneau admin (AUD-COR-10)

Le compose par défaut n'expose le serveur que sur le loopback de l'hôte
(`ports: "127.0.0.1:3000:3000"`) et le serveur garde
`ADMIN_UI_LOCAL_ONLY=true` : le panneau `/admin/` n'est donc **pas joignable
depuis le LAN**, et le reverse proxy est le seul point d'entrée public.

- **Exposition publique avec TLS (recommandé)** : conserver le bind
  `127.0.0.1`, laisser un reverse proxy sur l'hôte (Caddy, nginx, Traefik)
  écouter sur l'IP publique et relayer vers `http://127.0.0.1:3000`. Le serveur
  reste en HTTP (limite assumée, §8) et `API_URL` doit être l'URL **publique
  https**. Exemple Caddy (le proxy doit écraser `X-Real-IP` avec l'adresse du
  pair, jamais recopier l'en-tête client, et **ajouter** son pair à
  `X-Forwarded-For`, jamais recopier la chaîne reçue) :

  ```caddy
  livechat.example.com {
    reverse_proxy 127.0.0.1:3000 {
      header_up X-Real-IP {remote_host}
    }
  }
  ```
  (certificat automatique).
- **Accès au panneau admin via le proxy** : réserver `/admin*` au réseau
  d'administration (règle réseau, basic auth ou mTLS du proxy), puis passer
  `ADMIN_UI_LOCAL_ONLY=false` **avec** `ADMIN_UI_TOKEN` long et aléatoire. Le
  panneau n'accepte que `Authorization: Bearer` (AUD-COR-05) et est soumis au
  budget « auth » du rate limit (AUD-COR-10).
- **Rate limit** : quatre budgets par fenêtre de 15 min et par IP. **Auth** (100) : `/admin*` et la
  consommation des codes d'appairage (`/overlay/pair/consume`,
  `/ingest/pair/consume`), les seules routes qui vérifient un secret
  devinable. **Média** (1 000) : `GET`/`HEAD` sur `/overlay/media/{id}` et
  `/overlay/media-board/media/{id}` (plus l'ancien préfixe
  `/overlay/meme-board/`) ; les vignettes du board et les requêtes `Range` des
  vidéos épuisaient sinon le budget commun. **Legacy** (100) : `/socket.io*`,
  sondé en boucle par les overlays 2.x qui ne reçoivent que `426`.
  **Général** (1 000) : tout le reste (API overlay, upgrade `/ws`, ingestion
  de l'extension, `/health`) ; ces routes exigent un jeton porteur de 256 bits.
  Le 13 novembre 2026, l'ancien budget unique de 100 a été épuisé par un usage
  normal du board, et l'overlay ne pouvait plus rouvrir sa WebSocket.
  Plusieurs overlays derrière la même IP (NAT) partagent ces budgets ;
  derrière un reverse proxy, déclarer l'adresse exacte de **chaque** proxy de la
  chaîne dans `TRUSTED_PROXIES` puis activer `TRUST_PROXY_HEADERS=true` pour
  compter par client réel : la chaîne `X-Forwarded-For` est parcourue de droite
  à gauche en sautant les proxys déclarés, donc deux proxys chaînés résolvent le
  client d'origine au lieu du dernier saut. Le proxy doit **ajouter** son pair à
  `X-Forwarded-For` et **écraser** `X-Real-IP` (repli seulement quand la chaîne
  est absente), jamais recopier l'en-tête reçu du client. Depuis H-02c,
  `X-Forwarded-For` **prime** sur `X-Real-IP` : un proxy qui ne pose que
  `X-Real-IP` en laissant passer un `X-Forwarded-For` client est non conforme et
  dangereux (le client choisit son IP d'audit et de rate-limit) ; il doit
  ajouter son pair à la chaîne ou remplacer/supprimer la chaîne reçue. Sans
  proxy déclaré, les en-têtes sont ignorés. Le compteur est en mémoire : un
  redémarrage du serveur le remet à zéro.
- **Accès admin depuis l'hôte, sans proxy** : dans un conteneur bridge, le
  serveur voit l'IP de la passerelle Docker et non `127.0.0.1` ; avec
  `ADMIN_UI_LOCAL_ONLY=true`, l'API admin répond `403 admin_local_only`. Deux
  options : `ADMIN_UI_LOCAL_ONLY=false` (le bind `127.0.0.1` et le token
  protègent toujours l'accès) ou `network_mode: host`.
- **LAN direct (déconseillé)** : remplacer `127.0.0.1:3000:3000` par
  `3000:3000` ou l'IP LAN, avec TLS au proxy et pare-feu ; ne jamais exposer
  l'API admin hors d'un réseau d'administration.

## 11. Décisions Lead (Phase 9b, 2026-11-10)

| Sujet | Décision | Conséquence |
| --- | --- | --- |
| Budget image | **575,2 MiB accepté pour la 3.0.0** (déviation documentée) ; follow-up 3.1 = ffmpeg statique minimal ou worker média séparé ; pas d'optimisation lourde maintenant | §5, §8 et §9 marquent la déviation comme acceptée ; piste 3.1 conservée |
| `API_URL` requise | acceptée ; l'image garde un défaut `http://localhost:3000` pour le dev, mais le **compose l'exige** (`${API_URL:?...}`) | §3.3, §10.1, §10.3 |
| Migrations sqlx au boot | acceptées et documentées ; **ne jamais pointer la base legacy** ; sauvegarde avant upgrade | §3.6, §8, §9 |
| `/health` 200 même `db=down` | accepté ; les sondes métier lisent le champ JSON `db` (pas le code 200) ; le HEALTHCHECK du compose vérifie `db:"ok"` | §3.5, §8, §10.1 |
| Bind `0.0.0.0` + `PORT` | accepté (le binaire n'a aucun flag CLI) | §3.2, §9 |
| Durcissement admin/compose (AUD-COR-10) | bind `127.0.0.1` + `ADMIN_UI_LOCAL_ONLY=true` par défaut, `/admin*` soumis au rate limit, audit minimal des mutations | §8, §10.1, §10.4 |

Suites hors Phase 9b : follow-up 3.1 taille d'image ; ajout de `deploy/.env` et
`deploy/data/` au `.gitignore` racine ; exécution du smoke compose par l'opérateur/CI.

## 12. Références

- `docs/rust/server-core.md` — contrat serveur Phase 3a (env, `/health`, arrêt gracieux).
- `docs/rust/lc-db.md` — schéma et contrat de persistance SQLite.
- `docs/rust/migrator.md` — migration one-shot des données legacy.
- `docs/rust/migration-plan.md` §5 (rollback), §9 (CI/CD et bascule), S7 (audit).
- `deploy/server.Dockerfile`, `deploy/docker-compose.yml`,
  `.github/workflows/server-image.yml`.
