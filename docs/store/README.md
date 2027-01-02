# Chrome Web Store listing

Everything that is copied by hand into the
[developer console](https://chrome.google.com/webstore/devconsole): CI only updates the package
(`.github/workflows/extension.yml`, `publish-webstore` job), never the listing.

The Firefox listing (addons.mozilla.org) is described in [`amo.md`](amo.md); both stores share
the same images.

The logo, screenshots and texts below match the extension from version 0.2.2 onwards (buttons on
X, TikTok, YouTube and Shorts).

## What to fix in the console

The item already exists and publishes a 0.1.x version, with an old listing:

| Console tab | To do |
| --- | --- |
| Store listing | `icon-128.png` logo, the 5 screenshots in order, short and long descriptions below, category and language. |
| Store listing → screenshots | Add the 1280×800 images, remove the old ones if they show an interface that no longer exists. |
| Privacy practices | Single purpose, permission justifications (below), "no remote code" declaration. |
| Distribution | Visibility and countries; nothing to change if it was already public. |

The package is not concerned: it arrives through CI. Once the review is approved, Chrome updates
the installed extensions without any action from the user.

> Beware of the name: "LiveChat" is a registered trademark of another company. The item's current
> name has already passed a first review, so keep it; avoid adding one that would come closer to
> the trademark.

## Texts

The listing is in French, like the extension's interface: copy the blocks below as they are.

**Name**: `LiveChat Extension`

**Short description** (132 characters maximum):

```
Envoie le média d'un post X, TikTok ou YouTube en un clic vers le board et l'overlay de ton serveur Discord.
```

**Detailed description**:

```
LiveChat Extension ajoute un bouton sur les posts de X, les vidéos TikTok et les vidéos YouTube : un clic suffit pour envoyer le média au board et à l'overlay de ton serveur Discord.

CE QU'ELLE FAIT
• Un bouton au logo LiveChat sur chaque post X, chaque vidéo TikTok et chaque vidéo YouTube, y compris les Shorts.
• Un clic envoie le lien au serveur : l'image ou la vidéo apparaît sur l'overlay et dans le board média.
• Un appui long (ou un double-clic) ouvre une fenêtre pour ajouter un texte, régler la durée d'affichage des images, ignorer le cache ou garder le média dans le board.
• Menu contextuel « Envoyer vers LiveChat » sur un lien, et popup pour envoyer l'onglet courant.
• Page d'options : URL du serveur, code d'appairage Discord, nom et avatar affichés sur l'overlay.

PRÉREQUIS
• Un serveur LiveChat (bot Discord et application overlay) et un code d'appairage, généré depuis l'overlay ou avec /pair-code.

CONFIDENTIALITÉ
• Aucune analytique, aucun serveur tiers : l'extension ne contacte que le serveur que tu configures.
• Ce qui est envoyé se limite à l'URL du média, au texte saisi et au nom/avatar configurés.
```

**Category**: Social & Communication · **Language**: French

## Screenshots (1280×800, PNG without transparency)

| File | What it shows |
| --- | --- |
| `screenshot-1-x.png` | An X post: the "LC" button in the row of actions. |
| `screenshot-2-compose.png` | The send window (text, display duration, options). |
| `screenshot-3-tiktok.png` | A TikTok video: the "LC" button at the bottom of the column of actions. |
| `screenshot-4-shorts.png` | A Short: the "LC" button above the "Like" button. |
| `screenshot-5-youtube-watch.png` | A YouTube video: the "LC" button in the action bar. |

The five screenshots date from version 0.2.2 and still show the "LC" badge: take them again from
the same pages (x.com, TikTok, Shorts, YouTube) before the listing is next published, otherwise the
image no longer matches the text above.

`icon-128.png` is the extension's logo (the same as `extension/public/icons/icon-128.png`). If the
listing has to sit on a light background, `docs/brand/png/app-icon-light-128.png` (light tile) and
`docs/brand/png/app-icon-transparent-128.png` (no background) are the variants ready to use;
`icon-128.png` remains the one shipped in the extension.

## Privacy practices

**Single purpose**: send the media of a page (X, TikTok, YouTube or any link) to the board and
overlay of the user's LiveChat Discord server.

**Permission justifications**:

- `storage` — saves the local configuration (server URL, pairing token, displayed name and avatar).
- `contextMenus` — adds "Envoyer vers LiveChat" (send to LiveChat) to the right-click menu.
- `tabs` — reads the URL of the active tab, to send from the popup and the context menu.
- `webRequest` — follows the redirects of TikTok media to find the direct URL of the file, which the
  page does not publish in its DOM.
- Hosts `x.com`, `twitter.com`, `tiktok.com`, `youtube.com`, `youtu.be` — inject the send button into
  the page.
- Optional hosts `https://*/*`, `http://*/*` — allow sending from other sites; requested from the
  user, never granted by default.

**Remote code**: none (all the code is in the package).

**Data**: the extension only sends data to the LiveChat server configured by the user; nothing is
sold, resold or passed on to a third party.

**Privacy policy**: `docs/store/privacy.md` (published at
<https://github.com/quentingimenez/LiveChat/blob/main/docs/store/privacy.md>, with a
[French version](privacy.fr.md)). This is the URL to paste in the listing's *Privacy practices* and
in the *Branding* of the Google Cloud project; the `github.com` domain is registered there as an
authorized domain. A URL on the server's domain (`https://livechat.singesupreme.fr/privacy`) would be
accepted too.

## GitHub secrets (only once)

`Settings > Secrets and variables > Actions`:

| Secret | Where to find it |
| --- | --- |
| `CWS_PUBLISHER_ID` | First segment of the console URL: `devconsole/<publisherId>/...`. |
| `CWS_EXTENSION_ID` | Identifier of the item (32 characters, in the item's URL). |
| `CWS_CLIENT_ID` | Identifier of the "Desktop app" OAuth client created in Google Cloud. |
| `CWS_CLIENT_SECRET` | Secret of the same OAuth client. |
| `CWS_REFRESH_TOKEN` | Output of `scripts/webstore-refresh-token.ps1` (see below). |

### Creating the OAuth client and the refresh token

1. Google Cloud Console → new project (or an existing one) → *APIs & Services* → enable the
   **Chrome Web Store API**.
2. *Google Auth Platform* → *Audience* → *External* type, add your account to *Test users*.
3. *Branding*: application name, support email, home page, privacy policy
   (`docs/store/privacy.md`) and authorized domain (`github.com`). These fields are required to
   publish the application.
4. *Audience* → **Publish app** (*In production* status). As long as the status is *Testing*, the
   refresh token expires after 7 days.
5. *Credentials* → *Create credentials* → *OAuth client ID* → **Desktop app** type → note
   `CWS_CLIENT_ID` and `CWS_CLIENT_SECRET`.
6. From the repository root:

   ```powershell
   pwsh -NoProfile -File scripts/webstore-refresh-token.ps1 `
     -ClientId "<client id>" -ClientSecret "<client secret>"
   ```

   The browser opens on the consent screen; accept the `chromewebstore` scope: the script displays
   the refresh token to copy into GitHub.

## Filling in the listing in the console

- **Official URL**: leave the field empty. A GitHub repository is rejected there ("the official
  website is not valid"), and the console expects a domain attached to the account; keep the
  repository in *Homepage URL* and *Support URL*.
- **Screenshots**: never any personal data (no page signed in to your own account, no personal name
  or avatar). Take the screenshots in a fresh, signed-out profile, framed tightly around the player
  and the buttons; 640×400 or 1280×800 format, 24 bits, no transparency, 5 maximum.
- After **Submit for review**, the item becomes *Pending review* and the listing becomes read-only.
  To fix it, cancel the submission (`POST .../items/<item>:cancelSubmission`); the published version
  stays online in the meantime.

## Sending a version

- An `extension-v*` tag (created by the release CI) uploads the zip and submits it for review.
- Without a new tag: *Actions* → **Extension Build and Release** → *Run workflow* → tick the option
  that publishes to the Chrome Web Store (`publish_to_webstore`).

The version in `extension/package.json` (injected into both manifests) must be strictly higher than
the published one (0.2.2 is under review), otherwise the upload is rejected. The review usually takes
a few hours to a few days; the job displays `submission: PENDING_REVIEW` when everything is accepted.

The refresh token no longer expires: the `LiveChat Extension` OAuth application is published in
*Production*. The `chromewebstore` scope is still classified as sensitive, so as long as Google has
not verified the application, the consent screen shows "Google hasn't verified this app"; the
publisher can still authorize it. If a new refresh token is needed (revocation, change of client), run
`scripts/webstore-refresh-token.ps1` again and update `CWS_REFRESH_TOKEN`.
