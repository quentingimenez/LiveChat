<p align="center">
  <img src="docs/brand/logo/livechat-logo-current-color.svg" width="112" alt="Logo LiveChat" />
</p>

# LiveChat

[![CI Rust](https://github.com/quentingimenez/LiveChat/actions/workflows/rust.yml/badge.svg)](https://github.com/quentingimenez/LiveChat/actions/workflows/rust.yml)

LiveChat partage des médias entre les membres d'un serveur Discord. Une vidéo,
une image, un son, un texte ou un direct envoyé depuis Discord, le navigateur, le
téléphone ou la board s'affiche au même moment chez tous ceux qui ont l'overlay :
une fenêtre transparente posée par-dessus le jeu ou le bureau, sur chaque PC.

L'overlay embarque aussi une **soundboard** qui joue les sons du serveur dans le
micro — les autres les entendent dans Discord ou en jeu, sans câble audio virtuel —,
un **enregistreur de replay** et un **éditeur de montage**.

```mermaid
flowchart LR
  discord[Discord<br/>commandes slash] --> server
  extension[Extension navigateur<br/>YouTube, TikTok, X, Twitch] -->|POST /ingest| server
  shortcut[Raccourci iOS] -->|POST /ingest/file| server
  android[App Android] -->|POST /ingest, /ingest/file| server
  board[Board de l'overlay<br/>médias, file, upload, soundboard] -->|API REST| server
  server[lc-server<br/>Rust, bot Discord + API] -->|WebSocket v2| overlay[lc-overlay<br/>Tauri 2, Windows<br/>un par membre]
  overlay -->|sons de la soundboard| mic[Micro Windows<br/>lu par Discord et les jeux]
```

## Aperçu

**La board** — la fenêtre de contrôle de l'overlay : bibliothèque de médias du
serveur Discord (vidéos, images, sons, directs), média en cours et file d'attente,
rail des serveurs.

[![La board de l'overlay LiveChat : bibliothèque de médias, média en cours et rail des serveurs](docs/screenshots/board.png)](docs/screenshots/board.png)

**La soundboard** — les sons de la board rangés par catégories, chacun avec son
raccourci clavier global ; un clic ou une touche le joue dans le micro.

[![La soundboard de LiveChat : sons rangés par catégories avec leurs raccourcis clavier](docs/screenshots/soundboard.png)](docs/screenshots/soundboard.png)

**L'affichage des médias** — le média posé par-dessus le jeu : cadre vidéo,
auteur, légende et compte à rebours ; tout le reste de l'écran reste transparent.

[![L'overlay LiveChat affichant une vidéo par-dessus le jeu, avec auteur et légende](docs/screenshots/overlay.png)](docs/screenshots/overlay.png)

*Captures réalisées avec le harnais de développement de l'overlay
([`apps/lc-overlay/dev/`](apps/lc-overlay/dev), `board-mock.html?media`) — données
de démonstration.*

## Fonctionnalités

### Envoyer un média

- **Depuis Discord** : `/msg` affiche un lien, un fichier ou un texte, `/dire` fait
  lire un texte par une voix de synthèse (côté serveur), `/cmsg` et `/cdire` font
  de même sans dire qui l'envoie, `/media-add` ajoute un média à la board.
- **Depuis le navigateur** : extension Chromium et Firefox, avec un bouton sur
  YouTube, TikTok, X et Twitch, un menu contextuel et une popup pour ajouter un texte.
- **Depuis le téléphone** : menu Partager de l'iPhone (Raccourci) ou d'Android
  (app), pour jouer un média tout de suite ou l'ajouter à la board.
- **Depuis la board** : un lien, un fichier local, ou « Dire » pour un texte lu.
- **Sources** : vidéos YouTube, TikTok et X, tweets affichés en carte, toute page
  qui déclare un média (Open Graph), et les directs TikTok, YouTube et Twitch,
  relayés tant qu'ils durent (voir [`docs/directs-live.md`](docs/directs-live.md)).
  Le serveur convertit avec yt-dlp et ffmpeg et normalise le volume ; un média
  commence à jouer pendant sa conversion.

### L'overlay (Windows)

- Affichage transparent par-dessus le jeu ou le bureau, dans une zone placée depuis
  la board ; les bandes noires des vidéos sont masquées.
- Le même média au même moment chez tous les membres connectés ; arrêt chez soi ou
  pour tout le serveur, pause partagée, volume et son coupé par serveur.
- Mises à jour automatiques signées, annoncées en haut de la board.

### La board

- Bibliothèque de médias par serveur Discord : recherche, favoris, filtres, fenêtre
  de détail d'un média, sélection multiple (jouer, favori, copier les liens ou les
  médias vers un autre serveur, supprimer).
- File d'attente et historique, « Jouer une fois » sans ajouter à la board, uploads
  locaux.
- Éditeur d'image et d'audio/vidéo, montage multi-pistes.
- Raccourcis clavier globaux, une seule touche possible.
- Réglages de l'appareil et du serveur, appairage par code, profil.

### La soundboard

- Chaque média sonore de la board (un son, ou une vidéo qui a une piste audio) y
  apparaît, rangé par catégories, avec son volume (jusqu'à 200 %).
- **Joué dans le micro** : un effet audio Windows (APO) posé sur le micro mélange
  les sons à la voix. Discord et les jeux lisent le micro comme avant ; sans
  overlay actif, le micro passe tel quel. Aussi dans le casque, au choix.
- Un raccourci global par son, un raccourci « aléatoire » par catégorie ; un son
  coupe le précédent ou se superpose ; la touche de push-to-talk peut être tenue
  pendant le son.
- Détails : [`docs/rust/soundboard-mic.md`](docs/rust/soundboard-mic.md) (le micro)
  et [`docs/rust/soundboard-engine.md`](docs/rust/soundboard-engine.md) (le moteur).

### L'enregistreur de replay

- Éteint par défaut. Une fois activé, il garde en mémoire les dernières secondes
  du micro, de la soundboard et de chaque application qui joue du son, une piste
  chacune.
- « Sauver le replay » (bouton ou raccourci) ouvre ces pistes dans l'éditeur de
  montage ; le résultat rejoint la board. Rien n'est écrit sur le disque ni envoyé
  avant. Détails : [`docs/rust/soundboard-recorder.md`](docs/rust/soundboard-recorder.md).

### Le serveur et la console d'administration

- **Serveur** : bot Discord (commandes slash), conversion des médias, URLs média
  signées, droits par rôle, base SQLite, WebSocket v2 avec heartbeat, endpoint
  `/health` pour la supervision.
- **Console d'administration** (servie sur `/admin/`) : santé du serveur, guildes et
  membres, appareils overlay et ingestion, codes d'appairage, cache média, droits par
  rôle, journal d'activité ; connexion par secret ou compte Discord.

## Installation

### Overlay Windows

Installeur `LiveChat_<version>_x64-setup.exe` de la
[dernière release](https://github.com/quentingimenez/LiveChat/releases/latest) :
installation par utilisateur dans `%LOCALAPPDATA%`, sans droits admin.
L'appairage avec un serveur Discord se fait depuis la board, avec un code
`/pair-code` tapé sur Discord ou une invitation créée par un admin.

Le composant micro de la soundboard s'installe à part, depuis **Paramètres →
Micro (soundboard)** : il demande l'accord administrateur et redémarre le son
quelques secondes. La désinstallation de l'overlay le retire.

### Serveur

Image Docker `ghcr.io/quentingimenez/livechat-server` (`:latest` ou une version
épinglée), exemple de déploiement dans [`deploy/docker-compose.yml`](deploy/docker-compose.yml)
(secrets dans `deploy/.env`, modèle [`deploy/.env.example`](deploy/.env.example)) et
procédure complète dans [`docs/rust/packaging.md`](docs/rust/packaging.md). Le
conteneur n'écoute que sur `127.0.0.1` : placez-le derrière un reverse proxy TLS.

```bash
docker pull ghcr.io/quentingimenez/livechat-server:latest
```

### Extension navigateur (Chromium + Firefox)

Zips attachés aux [releases](https://github.com/quentingimenez/LiveChat/releases) —
la release `extension-latest` est recompilée en continu depuis `main` — ou
chargement en mode développeur, voir [`extension/README.md`](extension/README.md).
La version Firefox est publiée comme add-on listé sur
[addons.mozilla.org](https://addons.mozilla.org/) (elle se met à jour toute seule) ;
la version Chromium passe par le Chrome Web Store.

### Raccourci iOS

Le menu Partage d'iOS peut envoyer un média à LiveChat via un Raccourci, sans
app native ni compte Apple Developer : configuration depuis la board, import des
raccourcis signés, limites et révocation dans
[`docs/ios-share-shortcut.md`](docs/ios-share-shortcut.md).

### App Android

APK attaché aux [releases](https://github.com/quentingimenez/LiveChat/releases)
(`android-latest`), hors Play Store. La board affiche un QR code d'installation
et un QR code d'appairage (Mon profil → Ajouter un appareil → Android) ;
installation, mise à jour, limites et révocation dans
[`docs/android-share.md`](docs/android-share.md).

## Contenu du dépôt

| Dossier | Rôle |
| --- | --- |
| [`apps/lc-server`](apps/lc-server) | Serveur : bot Discord, API overlay et ingestion, WebSocket v2, console d'administration embarquée |
| [`apps/lc-overlay`](apps/lc-overlay) | Overlay desktop Tauri 2 (Windows) : affichage des médias, board, soundboard, enregistreur de replay |
| [`apps/lc-mic-setup`](apps/lc-mic-setup) | Assistant lancé en administrateur qui installe, répare, désactive ou retire le composant micro de la soundboard |
| [`apps/lc-admin-web`](apps/lc-admin-web) | Console d'administration (Preact + TypeScript), compilée par Vite et embarquée dans le serveur, servie sur `/admin/` |
| [`crates/`](crates) | Bibliothèques : protocole (`lc-protocol`), domaine (`lc-domain`), base SQLite (`lc-db`), pipeline média yt-dlp + ffmpeg (`lc-media`), lecture (`lc-playback`), Discord (`lc-discord`) ; côté overlay, moteur audio de la soundboard (`lc-audio`), enregistreur de replay (`lc-recorder`), appels audio Windows (`lc-win-audio`), effet audio du micro (`lc-mic-apo`) et sa mémoire partagée (`lc-mic-ring`) |
| [`extension/`](extension) | Extension navigateur MV3 (Chromium + Firefox) qui envoie des liens (YouTube, TikTok, X, directs Twitch) vers `/ingest` |
| [`android/`](android) | App Android (Kotlin) : cibles du menu Partager qui envoient liens et fichiers vers `/ingest` |
| [`ios/`](ios) | Raccourcis iOS signés du menu Partage (lien, photo, vidéo) |
| [`deploy/`](deploy) | Dockerfile de production et Docker Compose du serveur |
| [`docs/`](docs) | Documentation technique (`docs/rust/`) et charte graphique (`docs/brand/`) |
| [`scripts/`](scripts) | Release ([`release.ps1`](scripts/release.ps1)), scripts de CI, baseline de mutation |
| [`fuzz/`](fuzz) | Cibles cargo-fuzz (pages HTML, en-têtes et URLs de médias, trames du protocole, anneau du micro), lancées par le nightly |
| [`xtask/`](xtask) | Outillage du workspace : `cargo xtask verify`, harnais de parité, etc. |

## Développement

Prérequis : Rust stable (voir [`rust-toolchain.toml`](rust-toolchain.toml)),
`tauri-cli` 2 pour l'overlay (`cargo install tauri-cli --version ^2`) et Node 20+
pour l'extension, la console d'administration et les tests JS de l'overlay.

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p lc-server
node --test apps/lc-overlay/dev/tests/*.mjs       # tests JS de l'overlay
npm --prefix extension run ci:check               # extension : typecheck, lint, tests, build
(cd android && ./gradlew verify)                  # app Android : ktlint, Lint, tests, build (JDK 21 + SDK Android)
```

Sous Windows, `LISTEN_ADDRESS=127.0.0.1` évite la question du pare-feu au lancement du
serveur : il n'écoute alors que sur cette machine (défaut : `0.0.0.0`, tout le réseau).

`cargo build`/`cargo test` sur `lc-server` construit la console d'administration
automatiquement (`npm ci` puis `npm run build` depuis `apps/lc-server/build.rs`) quand
`apps/lc-admin-web` a changé ; sans Node, l'étape est ignorée avec un avertissement et le
serveur sert la page « console non construite ». `LC_ADMIN_WEB_BUILD=0` désactive cette
construction (l'image Docker fournit `dist/`). La console a aussi ses tests unitaires
(`npm test` dans `apps/lc-admin-web`) et des tests E2E Playwright contre le vrai
serveur (`npm run e2e`).

Overlay en local, sous Windows, sans clé de signature des mises à jour.
`build-mic.ps1` construit le composant micro de la soundboard et le second
`--config` l'embarque dans l'installeur, comme en CI :

```powershell
powershell -ExecutionPolicy Bypass -File apps/lc-overlay/scripts/build-mic.ps1
cd apps/lc-overlay
cargo tauri build --config tauri.unsigned.conf.json --config tauri.mic.conf.json
```

Le code audio Windows (`lc-win-audio`, `lc-mic-apo`, `lc-mic-setup`) est derrière
`cfg(windows)` : la CI le vérifie sur un runner Windows. Le moteur de la soundboard
(`lc-audio`) et l'enregistreur (`lc-recorder`) n'ont pas de code OS et se testent
aussi sous Linux.

La board peut aussi tourner dans un navigateur, sans Tauri ni serveur, avec le harnais
`apps/lc-overlay/dev/board-mock.html` (voir [`apps/lc-overlay/dev/README.md`](apps/lc-overlay/dev/README.md)).

## Vérification

Le pipeline de vérification (propriétés, contrats, fuzz, mutation, charge, chaos,
canary) est décrit dans [`docs/rust/verification.md`](docs/rust/verification.md) :
la batterie locale tient en `cargo xtask verify --offline` (plus `--mutants` pour la
mutation, kill-or-justify), le nightly [`verification-nightly.yml`](.github/workflows/verification-nightly.yml)
note les scores contre [`scripts/mutants-baseline.json`](scripts/mutants-baseline.json),
et le skill [`/verify`](.claude/skills/verify/SKILL.md) encadre tout changement écrit
par un agent jusqu'au canary, avant tout déploiement.

## Releases

Une release se prépare avec [`scripts/release.ps1`](scripts/release.ps1) (`plan`,
`bump`, `check`, `deploy-server`) en suivant le skill
[`/release`](.claude/skills/release/SKILL.md) : PR `release/*` qui change les
versions, puis au merge [`release.yml`](.github/workflows/release.yml) pose les tags
ci-dessous sur le commit de merge et lance les builds. Le serveur est ensuite
déployé, puis la release overlay publiée en *Latest*.
[`release-check.yml`](.github/workflows/release-check.yml) refuse une PR où un
composant n'a pas la même version dans tous ses fichiers.

| Composant | Tag | Résultat |
| --- | --- | --- |
| Serveur | `server-v*` | Image versionnée correspondante et `:latest` sur GHCR, publiée après un smoke test du conteneur ([`server-image.yml`](.github/workflows/server-image.yml)) |
| Overlay | `overlay-v*` (= `version` de [`apps/lc-overlay/tauri.conf.json`](apps/lc-overlay/tauri.conf.json)) | Brouillon de release avec l'installeur signé et `latest.json` ([`overlay-tauri.yml`](.github/workflows/overlay-tauri.yml)) |
| Extension | `extension-v*` (= `version` de `extension/package.json`) | Release GitHub avec les deux zips, publication Chrome Web Store et addons.mozilla.org ([`extension.yml`](.github/workflows/extension.yml)) |
| App Android | `android-v*` (= `version` de `android/version.json`) | Release GitHub avec l'APK signé, et release glissante `android-latest` (APK du QR code d'installation, `version.json` lu par les apps installées) ([`android.yml`](.github/workflows/android.yml)) |

L'overlay se met à jour tout seul à partir de la release marquée **Latest** : il
vérifie à chaque ouverture de la board, télécharge la nouvelle version en arrière-plan
et l'installe au clic de l'utilisateur. Publier le brouillon d'une release overlay et
le marquer *Latest* déclenche donc la mise à jour de tous les overlays installés ;
seules les releases stables de l'overlay doivent être *Latest* (les releases de
l'extension et de l'app Android ne le sont jamais). Détails :
[`docs/rust/overlay-release.md`](docs/rust/overlay-release.md).

La CI Rust ([`rust.yml`](.github/workflows/rust.yml)) vérifie le formatage, clippy
(`-D warnings`), la MSRV, les tests (Linux et Windows, doctests inclus), la console
d'administration (typecheck, tests, build, E2E), la construction de l'image Docker
avec smoke test, `cargo deny` et `cargo audit`.

## Historique

Avant la réécriture en Rust, le dépôt contenait un serveur Node/Prisma et un overlay
Electron ; ces sources ont été retirées du dépôt et archivées au tag git
`legacy-ts-2.0.2` (`git checkout legacy-ts-2.0.2 -- server overlay`). Les chemins
`server/…` et `overlay/…` cités en commentaire dans le code Rust renvoient à ce tag.
