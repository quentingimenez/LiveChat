# Développer LiveChat

Ce guide complète le [README](../README.md) : prérequis, commandes par zone, overlay en
local, vérification et releases.

## Prérequis

- Rust stable (voir [`rust-toolchain.toml`](../rust-toolchain.toml)).
- `tauri-cli` 2 pour l'overlay : `cargo install tauri-cli --version ^2`.
- Node 20+ pour l'extension, la console d'administration et les tests JS de l'overlay.
- JDK 21 et SDK Android pour l'app Android.

## Commandes

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p lc-server
node --test apps/lc-overlay/dev/tests/*.mjs       # tests JS de l'overlay
npm --prefix extension run ci:check               # extension : typecheck, lint, tests, build
(cd android && ./gradlew verify)                  # app Android : ktlint, Lint, tests, build
```

Sous Windows, `LISTEN_ADDRESS=127.0.0.1` évite la question du pare-feu au lancement du
serveur : il n'écoute alors que sur cette machine (défaut : `0.0.0.0`, tout le réseau).

## Console d'administration

`cargo build`/`cargo test` sur `lc-server` construit la console d'administration
automatiquement (`npm ci` puis `npm run build` depuis `apps/lc-server/build.rs`) quand
`apps/lc-admin-web` a changé ; sans Node, l'étape est ignorée avec un avertissement et le
serveur sert la page « console non construite ». `LC_ADMIN_WEB_BUILD=0` désactive cette
construction (l'image Docker fournit `dist/`). La console a aussi ses tests unitaires
(`npm test` dans `apps/lc-admin-web`) et des tests E2E Playwright contre le vrai
serveur (`npm run e2e`).

## Overlay en local

Sous Windows, sans clé de signature des mises à jour. `build-mic.ps1` construit le
composant micro de la soundboard et le second `--config` l'embarque dans l'installeur,
comme en CI :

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
`apps/lc-overlay/dev/board-mock.html` (voir
[`apps/lc-overlay/dev/README.md`](../apps/lc-overlay/dev/README.md)). Les captures du
README en viennent (`board-mock.html?media`).

## Vérification

Le pipeline de vérification (propriétés, contrats, fuzz, mutation, charge, chaos,
canary) est décrit dans [`docs/rust/verification.md`](rust/verification.md) : la
batterie locale tient en `cargo xtask verify --offline` (plus `--mutants` pour la
mutation, kill-or-justify), le nightly
[`verification-nightly.yml`](../.github/workflows/verification-nightly.yml) note les
scores contre [`scripts/mutants-baseline.json`](../scripts/mutants-baseline.json), et le
skill [`/verify`](../.claude/skills/verify/SKILL.md) encadre tout changement écrit par un
agent jusqu'au canary, avant tout déploiement.

La CI Rust ([`rust.yml`](../.github/workflows/rust.yml)) vérifie le formatage, clippy
(`-D warnings`), la MSRV, les tests (Linux et Windows, doctests inclus), la console
d'administration (typecheck, tests, build, E2E), la construction de l'image Docker
avec smoke test, `cargo deny` et `cargo audit`.

## Releases

Une release se prépare avec [`scripts/release.ps1`](../scripts/release.ps1) (`plan`,
`bump`, `check`, `deploy-server`) en suivant le skill
[`/release`](../.claude/skills/release/SKILL.md) : PR `release/*` qui change les
versions, puis au merge [`release.yml`](../.github/workflows/release.yml) pose les tags
ci-dessous sur le commit de merge et lance les builds. Le serveur est ensuite
déployé, puis la release overlay publiée en *Latest*.
[`release-check.yml`](../.github/workflows/release-check.yml) refuse une PR où un
composant n'a pas la même version dans tous ses fichiers.

| Composant | Tag | Résultat |
| --- | --- | --- |
| Serveur | `server-v*` | Image versionnée correspondante et `:latest` sur GHCR, publiée après un smoke test du conteneur ([`server-image.yml`](../.github/workflows/server-image.yml)) |
| Overlay | `overlay-v*` (= `version` de [`apps/lc-overlay/tauri.conf.json`](../apps/lc-overlay/tauri.conf.json)) | Brouillon de release avec l'installeur signé et `latest.json` ([`overlay-tauri.yml`](../.github/workflows/overlay-tauri.yml)) |
| Extension | `extension-v*` (= `version` de `extension/package.json`) | Release GitHub avec les deux zips, publication Chrome Web Store et addons.mozilla.org ([`extension.yml`](../.github/workflows/extension.yml)) |
| App Android | `android-v*` (= `version` de `android/version.json`) | Release GitHub avec l'APK signé, et release glissante `android-latest` (APK du QR code d'installation, `version.json` lu par les apps installées) ([`android.yml`](../.github/workflows/android.yml)) |

La release `extension-latest` est recompilée en continu depuis `main`.

L'overlay se met à jour tout seul à partir de la release marquée **Latest** : il
vérifie à chaque ouverture de la board, télécharge la nouvelle version en arrière-plan
et l'installe au clic de l'utilisateur. Publier le brouillon d'une release overlay et
le marquer *Latest* déclenche donc la mise à jour de tous les overlays installés ;
seules les releases stables de l'overlay doivent être *Latest* (les releases de
l'extension et de l'app Android ne le sont jamais). Détails :
[`docs/rust/overlay-release.md`](rust/overlay-release.md).

## Historique

Avant la réécriture en Rust, le dépôt contenait un serveur Node/Prisma et un overlay
Electron ; ces sources ont été retirées du dépôt et archivées au tag git
`legacy-ts-2.0.2` (`git checkout legacy-ts-2.0.2 -- server overlay`). Les chemins
`server/…` et `overlay/…` cités en commentaire dans le code Rust renvoient à ce tag.
