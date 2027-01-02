# LiveChat Extension (Chromium + Firefox)

MV3 extension that quickly sends media links to `POST /ingest` on the LiveChat server.
The source code is shared; `scripts/build.mjs` produces two packages, `dist/chromium/` and
`dist/firefox/`, from `manifests/base.json` and one overlay per target.

Project documentation: [`../README.md`](../README.md)

The extension's interface is in French; this guide quotes its labels as they appear, with a
translation.

## Related projects ([LiveChat](https://github.com/quentingimenez/LiveChat) monorepo)

- Browser extension (this folder): [`extension/`](.)
- Server (Discord + API): [`apps/lc-server/`](../apps/lc-server)
- Desktop overlay (Tauri 2): [`apps/lc-overlay/`](../apps/lc-overlay)

## V1 features

- In-page quick send button:
  - YouTube (`watch`, `shorts`, live streams: `watch`, `/live/<id>`, `/@channel/live`)
  - TikTok (page + feed, LIVE: feed card, `/@account/live` page, `/live` discovery)
  - Twitch (a channel's page, for its live stream)
  - X/Twitter (a button on each detected tweet)
- Browser context menu:
  - `Envoyer rapidement vers LiveChat` (quick send to LiveChat)
  - `Envoyer vers LiveChat avec texte` (send to LiveChat with text)
- Popup to send with text (`url`, `text`, `forceRefresh`)
- Options page:
  - pairing with a Discord code (`/pair-code`): the server address and the code are enough
  - `INGEST_API_TOKEN` and `guildId` can still be typed under "Configuration manuelle" (manual setup, collapsed)
  - no author field: the nickname and avatar come from the profile of the member linked to the client on the server
- Dynamic permissions for the API domain (`browser.permissions`).

## Prerequisites

- A running LiveChat server with `/ingest` enabled (non-empty `INGEST_API_TOKEN`).
- `API_URL` reachable over `https://` (the token is never sent in clear text).

## Development

From `extension/`:

```bash
npm install
npm run typecheck
npm run test
npm run build          # both targets
npm run build:firefox  # dist/firefox only
```

Each content script is bundled as a standalone IIFE (`scripts/build.mjs`): Chrome runs them as classic scripts, so an `import`/`export` at the top of a file gets them rejected ("Cannot use import statement outside a module") and no button is injected any more. `npm run verify:dist` — part of `ci:check` and `release:build` — checks both manifests and fails if a content script of the build becomes an ES module again.

The Firefox build is not minified: otherwise AMO requires a separate source archive. Chromium keeps Vite's default minification.

## Clean build and package

```bash
npm run release:build
```

This script:
- deletes `dist` and `release`,
- rebuilds the extension for Chromium and Firefox,
- creates `release/livechat-extension-chromium-v<version>.zip` and
  `release/livechat-extension-firefox-v<version>.zip`.

Note: the zips are generated with `python3` (`scripts/package.py`).

Useful commands:
- `npm run clean`
- `npm run build:clean`
- `npm run build:chromium` / `npm run build:firefox`
- `npm run dev` (continuous rebuild of both targets)
- `npm run verify:dist`
- `npm run lint:amo` (web-ext lint on `dist/firefox`)
- `npm run package`
- `npm run ci:check`

## Loading in Chrome/Chromium

1. Run `npm run build:chromium`.
2. Open `chrome://extensions`.
3. Turn on `Developer mode`.
4. Click `Load unpacked`.
5. Select the `dist/chromium` folder.

## Loading in Firefox

1. Run `npm run build:firefox`.
2. Open `about:debugging#/runtime/this-firefox`.
3. Click `Load Temporary Add-on`.
4. Select `dist/firefox/manifest.json`.

Firefox requires an add-on signed by Mozilla for a permanent installation: temporary loading
is for development, and the published version goes through AMO (see
[`docs/store/amo.md`](../docs/store/amo.md)).

## Setup

1. Open the extension's options page.
2. Type the **server address** (root URL), for example `https://livechat.example.com` — without `/overlay` or `/ingest`.
3. Generate a code with `/pair-code` (or Overlay → Mon profil → Appairer l’extension navigateur, "pair the browser extension"), type it, then click `Connecter` (connect): the extension gets the token and the guild from the server.
4. Accept the domain permission requested for the server address.
5. If no code is available, open `Configuration manuelle` and type `INGEST_API_TOKEN` and `guildId`, then click `Enregistrer` (save); `Tester` (test) checks the connection.

## `/ingest` contract used

- `POST ${API_URL}/ingest`
- Header: `Authorization: Bearer <INGEST_API_TOKEN>`
- Payload: `{ guildId, url, text?, forceRefresh?, saveToBoard?, durationSec? }`
- Device name: when pairing, the extension sends `Extension - <browser> - <installation id>` (a random id kept in `storage.local`). Pairing this browser again replaces its own pairing; another browser of the same member keeps its own.
- No author field: for each item sent, the server resolves the nickname and avatar from the profile of the member who owns the ingestion client (falling back to the server-side snapshot taken at pairing).

## Known limitations

- The injected button depends on the platforms' DOM structure (which may change).
- Supported browsers: Chromium ≥ 148 (`browser` namespace with promises) and Firefox ≥ 140.
- Invalid or self-signed TLS certificates are not supported by the extension.

### Ingestion token and local storage — decision C-03

`INGEST_API_TOKEN` is saved in clear text in `browser.storage.local` with the configuration.
When the service worker starts, the extension calls
`setAccessLevel({ accessLevel: 'TRUSTED_CONTEXTS' })` on this area (Chrome ≥ 102) to make it
unreadable from the content scripts injected into third-party pages. The API does not exist on
Firefox or on Chrome < 102: the call is then a documented no-op, without an error. Content
scripts no longer access the storage: their theme preference is provided through runtime
messages.

**An acknowledged technical limit, not a convenience:** this is not encryption.
`storage.local` stays in clear text in the browser profile (profile backup, sync, another
local process). Encrypting the token with a key kept in the same extension would protect
nothing: in MV3, without an OS keystore or native messaging in this extension, any key stored
next to the ciphertext can be read by the same adversary. The backlog explicitly allows
"encrypt **or** document the acceptance"; the reduced surface above is the actual fix, and the
storage limitation is documented with its evidence: the
[Chrome documentation of `StorageArea.setAccessLevel`](https://developer.chrome.com/docs/extensions/reference/api/storage/StorageArea#method-setAccessLevel)
states that `local` allows trusted *and* untrusted contexts by default, and that
`TRUSTED_CONTEXTS` restricts access to the extension's own contexts.

The token is never logged: on the error path of `ingestClient`, network error messages are
filtered (`lib/redact.ts`) before being exposed, and the configuration test of the options page
applies the same masking.

**Follow-up:** the protection depends on the access level the browser provides; if an engine
exposes secure storage (OS keystore or native messaging), encryption becomes an option again
and this note will have to be revised.

### Lifetime of the ingestion token

As for the iOS shortcut, the server rejects the extension's ingestion token after **180 days
without activity**: the request then fails with `ingest_token_expired`. As long as the
extension regularly sends content, each item resets the counter (no expiry date is stored). A
token that has already expired cannot be reactivated: generate a new pairing code
(`/pair-code`) from the board, then fetch the configuration in the extension's options to get a
new token. The token is still stored in clear text in the profile as described above; this
inactivity limit applies on the server and does not change how the token is stored.

### Twitch: content script without a host permission

The Twitch button is injected by a content script declared on the two exact hosts
`https://twitch.tv/*` and `https://www.twitch.tv/*` (no wildcard: other subdomains stay out of
reach). Twitch is **not** added to the `host_permissions`: the button only reads the page
address, and the service worker needs neither `webRequest` nor messages to the tab for this
site. The list of injected hosts is pinned by `src/manifests.test.ts`, like the host
permissions.

### Optional host permissions — decision C-05

`manifests/base.json` declares `optional_host_permissions: ["https://*/*"]`. This pattern looks
broad, but it is the **minimal declarative pattern** for this extension, and it does not say
what is actually granted at run time.

**Why `https://*/*` and nothing narrower.** The LiveChat server is self-hosted: the
administrator picks an arbitrary HTTPS origin for `API_URL`, unknown when the extension is
built. In MV3, `permissions.request({ origins: [...] })` can only grant patterns that are
**already declared** in the manifest (static `host_permissions` are granted at installation,
which would give access to the API without a user gesture, and the media hosts listed above are
not the API). The `https://*/*` pattern is therefore the smallest adequate declaration: it
covers every HTTPS origin, and **never** `http:`. Another declarative pattern (`<all_urls>`,
`*://*/*`) would widen it instead; the invariant tests forbid it (`src/manifests.test.ts`).

**What is really requested.** The request is always narrowed to the configured origin, at the
moment of the user gesture: `requestApiHostPermission` and `ensureApiPermissionTransition`
(`src/lib/settings.ts`) call
`browser.permissions.request({ origins: [toApiOriginPattern(apiUrl)] })`.
`toApiOriginPattern` (`src/lib/url.ts`) only uses the origin of the URL through
`normalizeApiUrl`, so the path, query and trailing slash are ignored: for example,
`https://board.example.com/ingest` only requests `https://board.example.com/*`. When the API
changes, `ensureApiPermissionTransition` requests the **new** origin first (Firefox requires the
user gesture), then removes the old one only if the request was granted.

**`http:` is refused.** `normalizeApiUrl` throws `URL API invalide. Utilise https://.` (invalid
API URL, use https://) for any `http:` URL; the configuration validation and
`toApiOriginPattern` inherit this refusal. No `http:` permission is therefore ever requested,
not even for `localhost`.

**What the user sees.** When they save the configuration, the browser shows a permission prompt
that targets only the origin of `API_URL` (not "all sites"). The user can refuse: the
configuration is then not saved and the extension gets no extra access. The options page shows
the real state through `hasApiHostPermission` (`Accordée` / `Manquante`, granted / missing, for
this origin). No permission is requested when the extension loads or while browsing media sites:
the permissions for those are static and declared in `host_permissions`.

**Safeguards.** `src/manifests.test.ts` pins the exact lists of permissions, hosts and optional
pattern, and rejects any broad pattern in the three manifests; `src/lib/settings.test.ts` checks
that the request only contains the configured origin. Widening the host permissions requires a
security review and an update of these tests.

## CI / GitHub releases

Workflow: [`extension.yml`](../.github/workflows/extension.yml) (monorepo root)

- On `pull_request` and `push` to `main` touching `extension/`: checks + build of both targets + zip artifact.
- On `push` to `main`: update of the `extension-latest` prerelease with the zips.
- On an `extension-v*` tag (e.g. `extension-v0.1.0`): automatic creation of a GitHub Release with the zips, then upload of the Chromium package to the Chrome Web Store (`publish-webstore`) and of the Firefox package to AMO (`publish-amo`).
- Manually (`workflow_dispatch`): run the build again, and tick `publish_to_webstore` and/or `publish_to_amo` to send the repository's version without adding a new tag.

Extension releases are never marked *Latest* (reserved for the overlay, whose auto-update reads the monorepo's *Latest* release).

Publishing example:

```bash
git tag extension-v0.1.0
git push origin extension-v0.1.0
```

## Auto-update

- **Chromium**: the Chrome Web Store updates the installed extension after approval; CI uploads
  the package and submits the version (API v2, `media:upload` then
  `publishers.items:publish`).
- **Firefox**: AMO updates listed installations after approval; there is no `update_url` in the
  manifest, AMO forbids it for an add-on hosted by Mozilla. The `publish-amo` job signs and
  submits on each tag.

### Required GitHub secrets (Chromium)

Set these secrets in `Settings > Secrets and variables > Actions`:

- `CWS_PUBLISHER_ID`: publisher ID (first segment of the console URL, `devconsole/<publisherId>/...`).
- `CWS_EXTENSION_ID`: ID of the Chrome Web Store item (32 characters, in the item's URL).
- `CWS_CLIENT_ID`: Google Cloud OAuth Client ID.
- `CWS_CLIENT_SECRET`: Google Cloud OAuth Client Secret.
- `CWS_REFRESH_TOKEN`: OAuth refresh token with the Chrome Web Store scope.

### Required GitHub secrets (Firefox / AMO)

- `AMO_JWT_ISSUER`: JWT issuer of the AMO API key.
- `AMO_JWT_SECRET`: JWT secret of the AMO API key.

Generate them at <https://addons.mozilla.org/developers/addon/api/key/>. The full procedure
(first submission, metadata, license, review) is in
[`docs/store/amo.md`](../docs/store/amo.md).

### Google Cloud / Web Store preparation

1. Create a Google Cloud project.
2. Enable the Chrome Web Store API.
3. Create OAuth 2.0 credentials (Desktop or Web type).
4. Generate an OAuth refresh token with the `https://www.googleapis.com/auth/chromewebstore` scope (simplest: OAuth Playground with your own credentials, or `gcloud auth application-default` then the `grant_type=refresh_token` exchange).
5. Fill in the 5 secrets in GitHub.

### Updating the item (store listing)

The API only touches the package: the logo, screenshots, description, category and privacy
fields are edited by hand in the
[developer console](https://chrome.google.com/webstore/devconsole). The texts and images ready
to copy are in [`docs/store/`](../docs/store/).
