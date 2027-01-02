# `apps/lc-overlay/dev/` — development harness of the bridge (outside the bundle)

> **AUD-A6-015**: this folder is **not** included in `frontendDist` (`web/`). The
> `bridge-test.html` harness and this README are for local development and are no longer embedded in
> the application or in the release installer.

This folder contains the development tools of the Tauri 2 bridge; the HTML pages, CSS and JS
inherited from the Electron 2.x renderer are in `apps/lc-overlay/web/`, where a **`bridge.js`** file
reinstalls the public `window.livechatOverlay` API those pages expect.

The Rust Tauri 2 app (`apps/lc-overlay/src/`) has been complete since Phase 8: the real pages, styles
and shims of the Electron renderer were ported to `apps/lc-overlay/web/` (see
`docs/rust/lc-overlay-shell.md` and `docs/rust/overlay-bridge.md`, in French). This `dev/` folder only
contains the manual test harness and its documentation.

The interface is in French; this guide quotes its labels as they appear, with a translation where it
helps.

## Current content

| File | Role |
| --- | --- |
| `bridge.js` | Standalone classic script (no dependency, no bundler) that installs `window.livechatOverlay` (13 legacy methods + `authorizedFetch`, 14 in total) on top of the Tauri 2 commands/events, with a **mock** mode if Tauri is absent. |
| `dev/bridge-test.html` / `bridge-test.js` | Standalone browser harness: loads `web/bridge.js`, exercises the 13 legacy methods, simulates the 3 events and displays the call log. The page's script is in `bridge-test.js`: the window's CSP rejects inline scripts. |
| `board-mock.html` / `board-mock.js` | Harness of the board application: simulates the Tauri shell (`__TAURI_INTERNALS__`), the guilds, the board, the queue, the pairings and the device settings. |
| `serve.mjs` | Static server of the harness: `Range` requests (`206`) and pages served under the CSP of the overlay's window (see "Security policy (CSP)"). |
| `README.md` | This document. |

Current content of `apps/lc-overlay/web/` (embedded in the binary):

```
web/
├── bridge.js                 <- window.livechatOverlay API (outside this dev folder)
├── overlay.html  overlay.css  overlay.js   <- rendering of the media on screen
├── board.html                <- board (guilds, media, queue, admin, pairing)
├── app/                      <- board application, ES modules without a build
│   ├── main.js  data.js  app.css
│   ├── core/                 <- ipc, api, state, DOM, notifications
│   ├── views/                <- one view per feature
│   └── styles/               <- one stylesheet per feature
├── renderer-errors.js        <- error telemetry of the renderer
├── favicon.ico
├── styles/overlay/*.css
└── dist/renderer/overlay/index.js   <- ported ESM shim
    └── legacy-loader.js + utils (including a neutralized twitter-widgets)
```

## Integration in a page

`bridge.js` must be loaded as a **classic script**, before the page's module, preferably in the `<head>`:

```html
<script src="./bridge.js"></script>
...
<script type="module" src="../dist/renderer/overlay/index.js"></script>
```

Rules to follow:

1. **Do not** add `type="module"` to `bridge.js`: it must run while the document is being parsed, before the deferred
   modules. This is what guarantees that `window.livechatOverlay` exists when the page's bootstrap starts.
2. Do not use `defer`/`async`: the loading order matters.
3. The bridge is **idempotent**: if `window.livechatOverlay` already exists, it reinstalls itself on top (useful in
   development with HMR reloads, and harmless in production). Only one `bridge.js` may be loaded per page.
4. No `require`, no import: the renderer needs neither Node nor a bundler, as with Electron before.

## Operating modes

The bridge picks its transport when it loads:

| Mode | Detection | Behavior |
| --- | --- | --- |
| `tauri` / transport `internals-invoke` | `window.__TAURI_INTERNALS__?.invoke` present (always the case in Tauri 2) | Each method calls `invoke(command, { payload })` or listens to a Tauri event. |
| `tauri` / transport `global-invoke` | `window.__TAURI_INTERNALS__` absent but `window.__TAURI__.core.invoke` present (`app.withGlobalTauri: true`) | Same thing through the global `__TAURI__` API. |
| `mock` | Neither | No network, no backend: neutral values, events that can be simulated, console log. |

The state is exposed **only in mock mode** (browser / this harness) or if the page sets
`window.__LIVECHAT_BRIDGE_DEBUG = true` **before** loading `bridge.js`. In Tauri release mode, these
globals do not exist (AUD-A6-010 / O-007):

```js
window.__livechatOverlayBridge.mode;          // 'tauri' | 'mock'
window.__livechatOverlayBridge.transport;     // 'internals-invoke' | 'global-invoke' | 'mock'
window.__livechatOverlayBridge.hasNativeEvents; // true if native listen/unlisten are available
window.__bridgeCalls;                          // call log (200 max)
window.__bridgeLastEvent;                      // last event received { event, payload, at }
window.__bridgeMockEmit(event, payload);       // emits an event to the local listeners
```

### Current Tauri configuration

- `app.withGlobalTauri: false` (P2-E): the bridge uses `window.__TAURI_INTERNALS__.invoke` + the
  `plugin:event|listen` / `transformCallback` fallback. No page content has access to
  `window.__TAURI__`.
- The `core:event:default` permission (listen/unlisten/emit) is enabled by default: no extra capability is needed for
  events. Application commands are not subject to the Tauri ACL.

## Testing in a browser (mock mode)

1. Run `node apps/lc-overlay/dev/serve.mjs`, then open `http://127.0.0.1:8765/dev/bridge-test.html`: the page runs under
   the window's CSP, as in the app. Opened directly (`file://`), it has no policy.
2. Check the badges: `mode: mock`, `transport: mock`, `API: 13/13 méthodes` (the 13 legacy methods; `authorizedFetch`
   is not exercised by the harness because it needs a backend).
3. Run the 10 commands, subscribe to the 3 events, click « Simuler `overlay://play|stop|settings` » (simulate), then
   **« Tout tester (13 méthodes) »** (test everything): the report must show
   `13/13 méthodes exercées — tout est OK`.
4. The log at the bottom shows each call (method, status, masked argument, result, timestamp); it refreshes by itself and
   can be cleared.

The harness is not an automated test runner: it is a manual smoke-test tool for the bridge, usable without a backend or
WebView2. `node --check apps/lc-overlay/web/bridge.js` validates the script's syntax.

### Using `__bridgeMockEmit` in the pages

In mock mode (or to test a listener without a backend), the accepted event names are `play`/`stop`/`settings`/`placement`/`repaint`,
`overlay:play`/… or `overlay://play`/…, interchangeably; the second argument is the payload, passed as is:

```js
const off = window.livechatOverlay.onPlay((payload) => console.log(payload));
window.__bridgeMockEmit('overlay://play', { jobId: 'demo', durationSec: 5 });
window.__bridgeMockEmit('play', { jobId: 'demo' }); // same effect
off();
```

`__bridgeMockEmit` returns the number of local listeners notified (0 if there is no subscription).

## Board harness (`board-mock.html`)

`board-mock.html` loads `board-mock.js`, then `web/app/main.js`: the full board application is
displayed in an ordinary browser, without a server or WebView2. The mock contacts no network and
persists nothing.

To play the real media of `dev/fixtures/`, serve the folder with
`node apps/lc-overlay/dev/serve.mjs`, then open
`http://127.0.0.1:8765/dev/board-mock.html?media`. This server answers `Range` requests (`206`);
`python -m http.server` does not support them, and the playback bar of the detail panel can then
neither move forward nor back in the media.

URL options:

| Option | Effect |
| --- | --- |
| `?role=admin` (default), `?role=member`, `?role=guest` | Role and permissions of the active guild. |
| `?empty` | Starts without any guild: the Paramètres (settings) page and the rail stay usable. |
| `?settings` | `board_take_pending_view` returns `settings` once at startup: the Paramètres page opens, as after the "Paramètres…" tray entry. |
| `?removed` | Queues a guild removal at startup. |
| `?media` | Each card serves a distinct real media file from `dev/fixtures/` (video, JPEG images, sound with cover art) and the guilds of the rail show their icons: thumbnails, media editor (filmstrip, trimming, cropping) and the README screenshots render like the real board. |
| `?covers` | Gives videos a cover image, like the server once it has made one (platform thumbnail or a frame of the video): their cards show a still image instead of a `<video>` frozen on a frame, and the detail panel shows this image as its `poster`. |
| `?nozone` | No known display: the image editor has no display area and its "Taille à l'affichage" (size on screen) preview falls back to the 1920 × 1080 estimate. |
| `?latency=1500` | Adds 1.5 s to each `guild_api` call (the shell commands stay immediate): the rail changes right away, the board and the queue show their skeleton. |
| `?update=ready` | The updater starts on `ready` (version 3.2.0 available): Paramètres → Mise à jour (settings → update) shows the status and the install button. Without `?autoupdate=off`, the board shows no banner (installation is automatic). |
| `?update=downloading` | The updater starts on `downloading` (version 3.2.0): Paramètres → Mise à jour shows "Téléchargement de la version 3.2.0…". |
| `?multitrack` | Opens the editor on three WAV tracks synthesized from the same recording ("Micro", "Discord", "Jeu") with `openMontageFromFiles`: named tracks at 0 s, uploads, mixed preview, volume and solo per track, waveforms. `__mock.openMultitrack()` does the same from the console. |
| `?autoupdate=off` | Turns automatic installation off (`autoUpdate: false`): with `?update=downloading` or `?update=ready`, the board shows the update banner. In the browser, the installation fails (no installer) and the error stays in the banner. |
| `?readonly` | Read-only session (invitation) of a member: the Soundboard tab can be read and plays its sounds, its writes answer `403 read_only_session`. With `?role=guest`, the tab explains that it is reserved for members (`403 member_required`). |
| `?soundboard=empty` | No media on the "Les Sardines" board has sound: the soundboard is empty (welcome state of the tab). |
| `?importing`, `?importing=40` | The first card ("Chat qui tombe") is a media item still being imported, like the server's progressive ingestion: `processing: true`, media route in 404. It becomes ready after 15 s (or the given number of seconds), with the server's `updated` `board-changed`; the editor opened during the wait then loads by itself. |
| `?longmedia=<url>`, `?longsound=<url>`, `?longduration=<s>` | The first video card ("Chat qui tombe") and the first sound card ("Vine boom") play a long media file served on the side (for example a 65-min recording made with ffmpeg, never committed), lasting `<s>` seconds: editor opened in streaming, media longer than an hour. The server on the side must answer `Range` requests and send the CORS headers. |
| `?longexpiry=<s>` | With `?longmedia`/`?longsound`: their address carries an `exp` at `<s>` seconds, signed again each time the item is read, like the server's addresses. A server on the side that rejects a past `exp` shows how the editor reads the media again from a fresh address. |

From the console:

| Call | Effect |
| --- | --- |
| `__mock.openSettings()` | Emits `overlay://navigate` `{ view: 'settings' }`, the equivalent of the tray entry. |
| `__mock.settings` | Simulated `SettingsView` object (display, volumes, shortcuts, layout, profile). |
| `__mock.emit(event, payload)` | Emits an event to the board's listeners (for example `overlay://device-settings` with a copy). |
| `__mock.finishPlaying()` | Ends the media on air and moves on to the next one. |
| `__mock.finishImport()`, `__mock.failImport()` | With `?importing`: ends the import right away, or makes it fail (the card leaves the board, `deleted` `board-changed`). `__mock.failImport({ keep: true })`: failure of the new media of a replaced card, the card stays with `failed: true` (`updated` `board-changed`). |
| `__mock.finishPlacement(zone)` | Does what the overlay does at the end of a placement: saves `zone` (`{ x, y, width, height }`) or cancels (`null`), then emits `overlay://device-settings`. |
| `__mock.reconnect(guildId)`, `__mock.restartServer()`, `__mock.removeGuild(guildId, reason)` | Simulate connection incidents and guild removals. |
| `__mock.soundboard.cache(itemId, state)` | Sets a soundboard sound to `ready`, `pending` or `failed` and emits `overlay://soundboard-cache`. |
| `__mock.soundboard.refuse(shortcut)` | Windows refuses this shortcut: `overlay://shortcut-conflicts` reports it (`os_refused`). |
| `__mock.soundboard.mode('overlap')` | Soundboard sounds overlap instead of cutting each other off. |
| `__mock.soundboard.changed()` | Simulates a change from another device of the member (`overlay://soundboard-changed`). |
| `?mic=…`, `__mock.mic` | State of the soundboard's microphones: `missing` (build without the helper), `installed` (component on the MV7), `unplugged` (on an unplugged microphone), `off` (on a microphone disabled in Windows), `repair` (removed by Windows), `disabled` (component disabled), `orphan` (installation leftovers). Changing `__mock.mic`, then `__mock.emit('overlay://mic-devices-changed')`, simulates a change reported by Windows: the displayed Soundboard tab reads the state again. |

Shell commands simulated for the settings:

- `settings_get` returns a deep copy of the `SettingsView`; `settings_set` also validates the
  `autoUpdate` boolean (automatic installation of updates), validates the fields of the contract
  (`selectedDisplayKey`, `volume`, `guildVolumes`, `generalMute`, `showText`, `autoStart`,
  `shortcuts`, `layout`, `profile`) and answers `{ ok: false, field, message, settings }` on an
  invalid value: a shortcut containing "Bad" is rejected. Volumes are brought back into their range,
  the display area is normalized and `null` resets an object, as in the shell.
- Each successful change emits `overlay://device-settings` with a deep copy.
- `settings_identify_displays` returns `{ count: 2 }`; `settings_test_media` returns
  `{ ok: false, reason: "overlay_busy" }` while media is playing, `{ ok: true }` otherwise;
  `settings_preview_layout` keeps each layout draft in `__mock.previewLayouts`;
  `settings_placement_start` sets `placing` to `true` and `settings_placement_cancel` cancels it;
  `overlay_check_updates` simulates a version 3.2.0 found, then downloaded (`settings.update` becomes
  `ready`), and `overlay_install_update` fails (no installer in a browser).
- The board's items carry `mediaUrl` (SVG data URI) and `mediaUrlExpiresAt` (one hour after loading),
  like the signed server.
- `pairing_consume` answers `display_name_required` for the `NOPSEUDO` code without a nickname, and
  `pairing_code_invalid_or_expired` otherwise.
- `PATCH /overlay/profile` stores the guild's nickname and avatar (`null` avatar to remove it, missing
  key to keep the value).

Soundboard (Soundboard tab):

- `/overlay/soundboard/*` follows §7.7 of `docs/rust/server-overlay.md`: reading,
  `PUT entries/{itemId}` (all the settings, missing = default), categories, `PUT order`, in memory per
  guild. The soundboard is implicit: every media item with sound on the board is in it (an image, a
  silent video — "Sans titre" — and live streams are excluded), new ones are added at the end, without
  a category; nothing is added or removed by hand. The server's refusals are simulated:
  `member_required` for a guest, `read_only_session` with `?readonly`, `not_audible` for an image, a
  silent video or a live stream, `accelerator_taken`, `category_name_taken`, `order_mismatch`. Each
  write then emits `overlay://soundboard-changed`, `overlay://shortcut-conflicts` and
  `overlay://soundboard-cache`, like the shell after its sync.
- Engine: `soundboard_play` (`not_cached` and `unknown_item` errors), `soundboard_stop`,
  `soundboard_pause_toggle`, `soundboard_replay`, `soundboard_next`, `soundboard_previous`,
  `soundboard_random` (like the shell: `unknown_item` with no sound to pick from, `not_cached` when none
  is ready: being prepared on the server, or unavailable); playback emits
  `overlay://soundboard-playback` ten times per second. "Sad violin" is being prepared on the server,
  "Ah shit, here we go again" has failed.
- Level meter and preview: `soundboard_meter_start` / `_stop` and `soundboard_levels_get` (2 s lease
  renewed each time the levels are read, like the shell); `soundboard_preview` (same errors as
  `soundboard_play`) does not appear in the board's playback but counts in the level of the sounds;
  `soundboard_stop` stops it.
- Shortcuts: `soundboard_check_accelerator` compares with the device's shortcuts, the board's media
  shortcuts and the soundboard; `shortcut_conflicts_get` reports the shortcut of "Fanfare…", taken by
  the board shortcut of "Chat qui tombe".

### Security policy (CSP)

`serve.mjs` sends each HTML page with the `Content-Security-Policy` header of the real window: the
`app.security.csp` string of `apps/lc-overlay/tauri.conf.json`, read each time a page loads (never a
copy). What the app's window blocks is therefore blocked in the harness too, with the same violation in
the browser's console.

- A CSP violation in the harness console is a bug of the app: fix the feature, or the policy in
  `tauri.conf.json` **and** `tauri.beta.conf.json`, never the harness. Example: in 3.36.1, the editor's
  mixed preview reads local files and the tracks of a replay through `fetch(blob:…)`, which a
  `connect-src` without `blob:` rejects; `?multitrack` and a replay (`?recorder`,
  `__mock.pressSaveReplay()`) now show it.
- A changed policy applies the next time the page is reloaded, without restarting the server.
- Scripts, stylesheets and media are served without a header: a document's policy is that of its page.
- If `tauri.conf.json` has no readable `app.security.csp` (missing file, invalid JSON, empty string or
  object), the page answers `500` with the cause rather than being served without a policy.
- No page of the harness is exempt: they contain neither an inline `<script>` nor an `on…=` attribute
  (rejected by `script-src 'self'`), and every script they load exists.
  `dev/tests/dev-server.test.mjs` checks this for each `dev/*.html`.
- Remaining differences: the origin is `http://127.0.0.1:8765`, not `http://tauri.localhost` (`'self'`
  and `blob:` URLs follow the origin); Tauri completes the policy for its own injected scripts (nonces),
  absent from the harness; a page opened through `file://` has no policy.

## Mock mode in detail

| Method | Simulated value |
| --- | --- |
| `getConfig()` | `{ serverUrl: null, clientToken: null, guildId: null, clientId: null, guestMode: false, showText: true, volume: 1, mediaBindings: {} }` |
| `rendererReady()` | No-op; schedules the emission of `overlay://settings` (as the main process does after the handshake). |
| `reportError` / `reportPlaybackState` / `reportPlaybackStop` | No-op, recorded in the call log. |
| `consumePairing()` | `{ ok: true }` — **no network request** is made. |
| `getMediaBindings()` | `{ bindings: {} }` |
| `setMediaBindings(payload)` | `{ ok: true, bindings: <normalized payload>, failedAccelerators: [] }` |
| `triggerMedia()` / `stopMediaPlayback()` | `{ ok: true }` |

Nothing is persisted: the mock neither reads nor writes a configuration, does not contact the server and creates no window.

## Exposed API (unchanged contract)

The 13 legacy methods, signatures and payloads are identical to `overlay/src/preload/index.ts`; only the transport changes.
Since P1-11, a 14<sup>th</sup>, additive method, `authorizedFetch(url, options)`, is exposed for the board's Bearer
authentication (see `docs/rust/overlay-bridge.md` §12.4). Placing the display area adds `onPlacement(cb)` and
`finishPlacement(p)` (§14.6), and freeing the board's memory adds `onRepaint(cb)`. Full table, channels, handlers and
semantics: **`docs/rust/overlay-bridge.md`** (in French).

| Method | Shape |
| --- | --- |
| `getConfig()` | `Promise<OverlayConfig>` |
| `rendererReady()` | fire-and-forget |
| `onPlay(cb)` / `onStop(cb)` / `onSettings(cb)` | returns an unsubscribe function |
| `reportError(p)` / `reportPlaybackState(p)` / `reportPlaybackStop(p)` | fire-and-forget |
| `consumePairing(p)` | `Promise<{ ok: boolean }>` |
| `getMediaBindings()` / `setMediaBindings(p)` | `Promise<…>` |
| `triggerMedia(p)` / `stopMediaPlayback()` | `Promise<{ ok, reason? }>` |
| `onPlacement(cb)` | returns an unsubscribe function; payload `{ active, layout? }` |
| `finishPlacement({ zone })` | `Promise<null>`; in mock mode, emits `overlay://placement` `{ active: false }` |
| `onRepaint(cb)` | returns an unsubscribe function; without a payload, the overlay draws a few frames (board destroyed) |

Fire-and-forget methods return a `Promise` that is **always resolved** (failures are logged with `console.warn`), so that
they never produce an unhandled rejection in the legacy renderer, which ignores their return value. Methods of the `invoke`
type propagate the error, normalized as an `Error` (whose `.message` is used by the pages, e.g. pairing).

## Security and hygiene

- The call log (`window.__bridgeCalls`) recursively masks sensitive keys (`token`, `code`, `sig`, `secret`, `password`,
  case-insensitive) and truncates strings longer than 300 characters.
- Mock mode must never be considered an integration validation: it does not test the Rust commands.
- No secret is included in this folder or in the harness; the example payloads are fictional.

## Known limitations

- The harness is a manual smoke-test tool: it does not exercise the Rust backend (commands, WebSocket, pairing) and does not
  replace the `cargo test -p lc-overlay` tests.
- `authorizedFetch` and the board's network calls cannot be tested in mock mode (no backend): use the real app with a local
  server for those paths.
- The bridge diagnostics (`__bridgeCalls`, `__bridgeMockEmit`, etc.) are only exposed in mock mode or through
  `window.__LIVECHAT_BRIDGE_DEBUG = true` set before `bridge.js`: a release installer exposes nothing (P2-E / O-007).
- `bridge-test.html` is not run in CI: the Rust tests cover the IPC matrix and the bridge is checked with `node --check`. CI
  only checks that the harness pages can live under the window's CSP (`dev/tests/dev-server.test.mjs`,
  `tests JS de l'overlay` job).

## Checks

```powershell
node --check apps/lc-overlay/web/bridge.js
```

```powershell
node --test apps/lc-overlay/dev/tests/dev-server.test.mjs
```

The harness is checked by eye in a browser, or with the « Tout tester (13 méthodes) » button (legacy methods).
