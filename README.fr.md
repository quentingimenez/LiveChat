<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/brand/logo/livechat-logo-on-dark.svg">
  <img src="docs/brand/logo/livechat-logo-on-light.svg" width="96" alt="Logo LiveChat">
</picture>

# LiveChat

**Vidéos, images, sons et directs partagés avec tout un serveur Discord,<br>
affichés au même moment par-dessus le jeu de chacun.**

[![CI Rust](https://github.com/quentingimenez/LiveChat/actions/workflows/rust.yml/badge.svg)](https://github.com/quentingimenez/LiveChat/actions/workflows/rust.yml)
[![Release overlay](https://img.shields.io/github/v/release/quentingimenez/LiveChat?filter=overlay-v*&label=overlay&color=F2B544)](https://github.com/quentingimenez/LiveChat/releases/latest)
[![Release Android](https://img.shields.io/github/v/release/quentingimenez/LiveChat?filter=android-v*&label=android&color=F2B544)](https://github.com/quentingimenez/LiveChat/releases?q=%22LiveChat+Android%22&expanded=true)
[![Release extension](https://img.shields.io/github/v/release/quentingimenez/LiveChat?filter=extension-v*&label=extension&color=F2B544)](https://github.com/quentingimenez/LiveChat/releases?q=%22LiveChat+Extension%22&expanded=true)
![Overlay Windows](https://img.shields.io/badge/overlay-Windows-171B25)
![Rust et Tauri 2](https://img.shields.io/badge/Rust-Tauri%202-171B25?logo=rust)

[English](README.md) · **Français**

[Installation](#installation) · [Fonctionnalités](#fonctionnalités) · [Architecture](#architecture) · [Développement](docs/development.md)

</div>

<table>
  <tr>
    <td width="33%"><a href="docs/screenshots/board.png"><img src="docs/screenshots/board.png" width="100%" alt="La board : bibliothèque de médias du serveur, média en cours et rail des serveurs"></a></td>
    <td width="33%"><a href="docs/screenshots/soundboard.png"><img src="docs/screenshots/soundboard.png" width="100%" alt="La soundboard : sons rangés par catégories avec leurs raccourcis clavier"></a></td>
    <td width="33%"><a href="docs/screenshots/overlay.png"><img src="docs/screenshots/overlay.png" width="100%" alt="Une vidéo affichée par-dessus le jeu, avec auteur, légende et compte à rebours"></a></td>
  </tr>
  <tr>
    <td align="center"><b>Board</b><br><sub>bibliothèque du serveur et file d'attente</sub></td>
    <td align="center"><b>Soundboard</b><br><sub>les sons joués dans le micro</sub></td>
    <td align="center"><b>Overlay</b><br><sub>le média par-dessus le jeu</sub></td>
  </tr>
</table>

<sub>Captures du harnais de développement de l'overlay
([`apps/lc-overlay/dev/`](apps/lc-overlay/dev)), données de démonstration.</sub>

## Fonctionnalités

- **Envoyer de partout** : commandes slash Discord (`/msg`, `/dire` lu par une voix de
  synthèse, `/media-add`…), extension Chromium et Firefox (YouTube, TikTok, X, Twitch),
  menu Partager de l'iPhone et d'Android, ou la board elle-même.
- **Toutes les sources** : vidéos YouTube, TikTok et X, tweets en carte, pages Open Graph,
  directs TikTok, YouTube et Twitch ([détails](docs/directs-live.md)). Le serveur convertit
  avec yt-dlp et ffmpeg, normalise le volume et lance la lecture pendant la conversion.
- **Synchronisé** : le même média au même moment chez chacun, dans une zone de l'écran
  choisie, bandes noires masquées ; pause partagée, arrêt chez soi ou pour tout le serveur.
- **La board** : bibliothèque par serveur (recherche, favoris, filtres, sélection
  multiple), file d'attente et historique, éditeur d'image, montage audio/vidéo
  multi-pistes, raccourcis clavier globaux.
- **Soundboard dans le micro** : un effet audio Windows (APO) mélange les sons à la voix,
  Discord et les jeux les entendent sans câble virtuel. Catégories, un raccourci par son,
  volume jusqu'à 200 % ([micro](docs/rust/soundboard-mic.md),
  [moteur](docs/rust/soundboard-engine.md)).
- **Replay** : une fois activé, garde en mémoire les dernières secondes du micro, de la
  soundboard et de chaque application, à ouvrir dans l'éditeur
  ([détails](docs/rust/soundboard-recorder.md)).
- **Console d'administration** sur `/admin/` : santé du serveur, membres, appareils,
  codes d'appairage, droits par rôle, cache média, journal d'activité.
- **Mises à jour automatiques** de l'overlay, signées et annoncées dans la board.

## Installation

| Composant | Où le trouver | Guide |
| --- | --- | --- |
| **Overlay** (Windows) | `LiveChat_<version>_x64-setup.exe` de la [dernière release](https://github.com/quentingimenez/LiveChat/releases/latest), sans droits admin | appairage depuis la board, code `/pair-code` sur Discord |
| **Serveur** | image Docker `ghcr.io/quentingimenez/livechat-server` | [`packaging.md`](docs/rust/packaging.md), [`docker-compose.yml`](deploy/docker-compose.yml) |
| **Extension** | Chrome Web Store, addons.mozilla.org, ou zips des [releases](https://github.com/quentingimenez/LiveChat/releases) | [`extension/README.md`](extension/README.md) |
| **Android** | APK de la release `android-latest`, QR code dans la board | [`android-share.md`](docs/android-share.md) |
| **iPhone** | Raccourci signé du menu Partage | [`ios-share-shortcut.md`](docs/ios-share-shortcut.md) |

> [!NOTE]
> Le composant micro de la soundboard s'installe à part, depuis **Paramètres → Micro
> (soundboard)** : il demande l'accord administrateur et redémarre le son quelques
> secondes. La désinstallation de l'overlay le retire.

> [!IMPORTANT]
> Le conteneur du serveur n'écoute que sur `127.0.0.1` : placez-le derrière un reverse
> proxy TLS. Secrets dans `deploy/.env`, modèle [`deploy/.env.example`](deploy/.env.example).

## Architecture

```mermaid
flowchart LR
  sources["Discord · extension<br/>iPhone · Android"] -->|commandes, /ingest| server
  board[Board de l'overlay] -->|API REST| server
  server["lc-server<br/>bot Discord + API (Rust)"] -->|WebSocket v2| overlay["lc-overlay<br/>Tauri 2, un par membre"]
  overlay -->|soundboard| mic[Micro Windows]
```

<details>
<summary><b>Contenu du dépôt</b></summary>

| Dossier | Rôle |
| --- | --- |
| [`apps/lc-server`](apps/lc-server) | Bot Discord, API overlay et ingestion, WebSocket v2, console d'administration embarquée |
| [`apps/lc-overlay`](apps/lc-overlay) | Overlay Tauri 2 (Windows) : affichage, board, soundboard, replay |
| [`apps/lc-mic-setup`](apps/lc-mic-setup) | Assistant administrateur qui installe, répare ou retire le composant micro |
| [`apps/lc-admin-web`](apps/lc-admin-web) | Console d'administration (Preact + TypeScript), servie sur `/admin/` |
| [`crates/`](crates) | Protocole, domaine, SQLite, pipeline média, lecture, Discord ; côté overlay, moteur audio, replay, audio Windows, effet micro (APO) |
| [`extension/`](extension) | Extension MV3 (Chromium + Firefox) |
| [`android/`](android) · [`ios/`](ios) | App Android (Kotlin) et Raccourcis iOS du menu Partager |
| [`deploy/`](deploy) | Dockerfile de production et Docker Compose |
| [`docs/`](docs) | Documentation technique (`docs/rust/`) et charte graphique (`docs/brand/`) |
| [`scripts/`](scripts) · [`xtask/`](xtask) · [`fuzz/`](fuzz) | Release, CI, `cargo xtask verify`, cibles de fuzzing |

</details>

## Développement

Prérequis : Rust stable, Node 20+ et `tauri-cli` 2 pour l'overlay.

```bash
cargo test --workspace
cargo run -p lc-server
cargo xtask verify --offline
```

Overlay en local, tests par zone, vérification et releases :
[`docs/development.md`](docs/development.md).

Les guides liés ici sont en anglais ; les spécifications de `docs/rust/` sont en français.
