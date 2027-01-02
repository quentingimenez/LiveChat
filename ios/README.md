# LiveChat iOS Shortcuts

Three **signed** shortcuts, ready to import, are supplied here:

- [LiveChat-Photo.shortcut](https://raw.githubusercontent.com/quentingimenez/LiveChat/4999c5d1de2397dbc6719fc607a5a60f661d8823/ios/LiveChat-Photo.shortcut): shares an image from Photos.
- [LiveChat-Video.shortcut](https://raw.githubusercontent.com/quentingimenez/LiveChat/4999c5d1de2397dbc6719fc607a5a60f661d8823/ios/LiveChat-Video.shortcut): shares a video from Photos.
- [LiveChat-Lien.shortcut](https://raw.githubusercontent.com/quentingimenez/LiveChat/4999c5d1de2397dbc6719fc607a5a60f661d8823/ios/LiveChat-Lien.shortcut): shares a link ("lien") from YouTube, TikTok, X, Instagram, etc.

Each shortcut receives a single type of media. In the share sheet, iOS therefore only shows
the one that matches what you are sharing: an image shows **LiveChat Photo**, a video shows
**LiveChat Video**, and a link shows **LiveChat Lien**. There is no menu to choose from: the
type of media makes the selection.

The first two send the shared file to `POST /ingest/file`. The third sends
`{"url": "<shared link>"}` to `POST /ingest`: the server downloads the media with yt-dlp, as
for the browser extension. All of them use the ingestion token as
`Authorization: Bearer ...`.

## Pinning the shortcuts

The import links are pinned to the commit SHA `4999c5d1de2397dbc6719fc607a5a60f661d8823` (the
one that touched the three files on 2026-11-20), not to `main`: the content behind a URL that
follows a branch can change without anyone noticing. This repository has no plain version tag
(`v*`), so the commit SHA is the only immutable reference available.

**Update rule.** When a `.shortcut` changes, update **together**, in the **same commit**: the
SHA of the three links (aligned with the new last commit of the files) **and** the three
fingerprints in the table below. A pinned link whose documented fingerprint differs from the
local file is a bug: the `scripts/release/tests/IosShortcuts.Tests.ps1` test rejects it.

**SHA-256** fingerprints of the distributed files (`Get-FileHash -Algorithm SHA256`):

| File | SHA-256 fingerprint |
| --- | --- |
| `LiveChat-Photo.shortcut` | `7C65ACDB4ECC51965F74872AF4E2BAA64C5D41ACEAB8732F2CC814C521A1B153` |
| `LiveChat-Video.shortcut` | `98C4DA45EF2BE8FFDFCAD54A138892BB3B4390A5DBF9F0A5ACFCB06DE582898B` |
| `LiveChat-Lien.shortcut` | `32D43E3B95B536BC78CC9E754729877F43C877262D3E5B627DA0FA9DF7C60603` |

## Importing on the iPhone

1. Open the shortcut's link in Safari. The file is downloaded to the **Files** app.
2. Tap the downloaded file: iOS offers **Add Shortcut**.
3. iOS asks for **Adresse du serveur** (server address), then **Jeton d'ingestion iOS** (iOS
   ingestion token): paste the values the board displays (see below). These two import
   questions avoid having to edit the shortcut's actions.

If iOS refuses the import, turn on **Settings → Apps → Shortcuts → Allow Untrusted
Shortcuts**, then try again. The files in this folder are already signed; this option should
not be needed.

## Setting up after the import

In the board: **Mon profil → Appareils → Raccourci iOS → Configurer** (My profile → Devices →
iOS Shortcut → Set up). The board creates a dedicated token and displays, only once:

- the server's public address (for example `https://livechat.example.com`);
- the ingestion token.

Paste these two values into the questions iOS asks on import. The client is called
`Raccourci iOS - <nickname> - <suffix>`. Each click on **Configurer** creates one more token
and leaves the others alone: revoke the old one from **Mon profil → Mes appareils** (My
devices) if it must no longer be used.

The shortcut then appears in the iOS share menu:

- **LiveChat Photo** for an image;
- **LiveChat Video** for a video;
- **LiveChat Lien** for a URL. From YouTube or TikTok, use **Share → LiveChat Lien** (or
  **Copy Link**, then share the link). The media is downloaded, then played immediately on the
  server's overlays.

To add a file to the board instead of playing it, add `&saveToBoard=true&title=My%20title` to
the URL of `LiveChat Photo` or `LiveChat Video`. For a link, add `saveToBoard` = `true` to the
JSON body of the shortcut (`LiveChat Lien`), or read the detailed documentation.

## Security and signature

The token is **not** in the files: it is typed once on import, in the shortcut's questions. The
signing service only receives the template without a token. Use a dedicated token, revocable
from the administration console → **Clients d'ingestion** (Ingestion clients).

### Lifetime of the ingestion token

The token stays valid as long as the shortcut is used. The server rejects it after **180 days
without activity** (nothing sent during that time): the ingestion request then fails with
`ingest_token_expired`. Simply using the shortcut resets the counter, but a token that has
already expired cannot be revived: set the shortcut up again from the board (**Mon profil →
Appareils → Raccourci iOS → Configurer**) to get a new token, and paste it into the shortcut.
The board displays the token only once and does not transfer it automatically: it cannot be
recovered from the old device or from the signed files. If you lose the device, set the
shortcut up again from the board.

The three files distributed here are signed by RoutineHub's
[HubSign](https://hubsign.routinehub.services/sign) service, which uses Apple's official
signature. iOS checks the signature on import.

The detailed documentation is in [`docs/ios-share-shortcut.md`](../docs/ios-share-shortcut.md).
