<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/brand/logo/livechat-logo-on-dark.svg">
  <img src="docs/brand/logo/livechat-logo-on-light.svg" width="96" alt="LiveChat logo">
</picture>

# LiveChat

**Videos, images, sounds and live streams shared with a whole Discord server,<br>
shown at the same moment on top of everyone's game.**

[![Rust CI](https://github.com/quentingimenez/LiveChat/actions/workflows/rust.yml/badge.svg)](https://github.com/quentingimenez/LiveChat/actions/workflows/rust.yml)
[![Overlay release](https://img.shields.io/github/v/release/quentingimenez/LiveChat?filter=overlay-v*&label=overlay&color=F2B544)](https://github.com/quentingimenez/LiveChat/releases/latest)
[![Android release](https://img.shields.io/github/v/release/quentingimenez/LiveChat?filter=android-v*&label=android&color=F2B544)](https://github.com/quentingimenez/LiveChat/releases?q=%22LiveChat+Android%22&expanded=true)
[![Extension release](https://img.shields.io/github/v/release/quentingimenez/LiveChat?filter=extension-v*&label=extension&color=F2B544)](https://github.com/quentingimenez/LiveChat/releases?q=%22LiveChat+Extension%22&expanded=true)
![Windows overlay](https://img.shields.io/badge/overlay-Windows-171B25)
![Rust and Tauri 2](https://img.shields.io/badge/Rust-Tauri%202-171B25?logo=rust)

**English** · [Français](README.fr.md)

[Installation](#installation) · [Features](#features) · [Architecture](#architecture) · [Development](docs/development.md)

</div>

<table>
  <tr>
    <td width="33%"><a href="docs/screenshots/board.png"><img src="docs/screenshots/board.png" width="100%" alt="The board: the server's media library, the media now playing and the server rail"></a></td>
    <td width="33%"><a href="docs/screenshots/soundboard.png"><img src="docs/screenshots/soundboard.png" width="100%" alt="The soundboard: sounds sorted into categories, with their keyboard shortcuts"></a></td>
    <td width="33%"><a href="docs/screenshots/overlay.png"><img src="docs/screenshots/overlay.png" width="100%" alt="A video shown on top of the game, with its author, caption and countdown"></a></td>
  </tr>
  <tr>
    <td align="center"><b>Board</b><br><sub>the server's library and queue</sub></td>
    <td align="center"><b>Soundboard</b><br><sub>sounds played into the microphone</sub></td>
    <td align="center"><b>Overlay</b><br><sub>the media on top of the game</sub></td>
  </tr>
</table>

<sub>Screenshots of the overlay's development harness
([`apps/lc-overlay/dev/`](apps/lc-overlay/dev)), with demo data. The apps' interface is in French only.</sub>

## Features

- **Send from anywhere**: Discord slash commands (`/msg`, `/dire` read aloud by a
  synthetic voice, `/media-add`…), a Chromium and Firefox extension (YouTube, TikTok, X,
  Twitch), the iPhone and Android share menus, or the board itself.
- **Every source**: YouTube, TikTok and X videos, tweets as cards, Open Graph pages,
  TikTok, YouTube and Twitch live streams ([details](docs/directs-live.md)). The server
  converts with yt-dlp and ffmpeg, normalizes the volume and starts playback while the
  conversion is still running.
- **In sync**: the same media at the same moment for everyone, in the screen area each
  person chose, with black bars hidden; shared pause, and stop just for yourself or for
  the whole server.
- **The board**: one library per server (search, favorites, filters, multiple selection),
  queue and history, image editor, multitrack audio/video editing, global keyboard
  shortcuts.
- **Soundboard in the microphone**: a Windows audio effect (APO) mixes the sounds with
  your voice, so Discord and games hear them without a virtual cable. Categories, one
  shortcut per sound, volume up to 200% ([microphone](docs/rust/soundboard-mic.md),
  [engine](docs/rust/soundboard-engine.md)).
- **Replay**: once turned on, keeps the last seconds of the microphone, the soundboard and
  each application in memory, ready to open in the editor
  ([details](docs/rust/soundboard-recorder.md)).
- **Administration console** at `/admin/`: server health, members, devices, pairing codes,
  permissions by role, media cache, activity log.
- **Automatic updates** of the overlay, signed and announced in the board.

## Installation

| Component | Where to get it | Guide |
| --- | --- | --- |
| **Overlay** (Windows) | `LiveChat_<version>_x64-setup.exe` from the [latest release](https://github.com/quentingimenez/LiveChat/releases/latest), no admin rights needed | pair it from the board, with a `/pair-code` code from Discord |
| **Server** | Docker image `ghcr.io/quentingimenez/livechat-server` | [`packaging.md`](docs/rust/packaging.md), [`docker-compose.yml`](deploy/docker-compose.yml) |
| **Extension** | Chrome Web Store, addons.mozilla.org, or the zips in the [releases](https://github.com/quentingimenez/LiveChat/releases) | [`extension/README.md`](extension/README.md) |
| **Android** | APK of the `android-latest` release, QR code in the board | [`android-share.md`](docs/android-share.md) |
| **iPhone** | Signed Shortcut for the share menu | [`ios-share-shortcut.md`](docs/ios-share-shortcut.md) |

> [!NOTE]
> The soundboard's microphone component is installed separately, from **Paramètres → Micro
> (soundboard)** (Settings → Microphone): it asks for administrator approval and restarts
> the sound for a few seconds. Uninstalling the overlay removes it.

> [!IMPORTANT]
> The server container only listens on `127.0.0.1`: put it behind a TLS reverse proxy.
> Secrets go in `deploy/.env`, based on [`deploy/.env.example`](deploy/.env.example).

## Architecture

```mermaid
flowchart LR
  sources["Discord · extension<br/>iPhone · Android"] -->|commands, /ingest| server
  board[Overlay board] -->|REST API| server
  server["lc-server<br/>Discord bot + API (Rust)"] -->|WebSocket v2| overlay["lc-overlay<br/>Tauri 2, one per member"]
  overlay -->|soundboard| mic[Windows microphone]
```

<details>
<summary><b>What is in the repository</b></summary>

| Folder | Role |
| --- | --- |
| [`apps/lc-server`](apps/lc-server) | Discord bot, overlay and ingestion API, WebSocket v2, embedded administration console |
| [`apps/lc-overlay`](apps/lc-overlay) | Tauri 2 overlay (Windows): display, board, soundboard, replay |
| [`apps/lc-mic-setup`](apps/lc-mic-setup) | Administrator helper that installs, repairs or removes the microphone component |
| [`apps/lc-admin-web`](apps/lc-admin-web) | Administration console (Preact + TypeScript), served at `/admin/` |
| [`crates/`](crates) | Protocol, domain, SQLite, media pipeline, playback, Discord; on the overlay side, audio engine, replay, Windows audio, microphone effect (APO) |
| [`extension/`](extension) | MV3 extension (Chromium + Firefox) |
| [`android/`](android) · [`ios/`](ios) | Android app (Kotlin) and iOS Shortcuts for the share menu |
| [`deploy/`](deploy) | Production Dockerfile and Docker Compose |
| [`docs/`](docs) | Technical documentation (`docs/rust/`) and brand guidelines (`docs/brand/`) |
| [`scripts/`](scripts) · [`xtask/`](xtask) · [`fuzz/`](fuzz) | Releases, CI, `cargo xtask verify`, fuzzing targets |

</details>

## Development

You need stable Rust, Node 20+ and `tauri-cli` 2 for the overlay.

```bash
cargo test --workspace
cargo run -p lc-server
cargo xtask verify --offline
```

Running the overlay locally, tests by area, verification and releases:
[`docs/development.md`](docs/development.md).

The guides linked here are in English; the specifications in `docs/rust/` are in French.
