# Firefox — publishing on addons.mozilla.org (AMO)

The extension is published as a **listed** add-on on
[addons.mozilla.org](https://addons.mozilla.org/firefox/): the listing is public, users install it
from AMO, and Firefox updates it automatically with each approved version. There is **no**
`update_url`: AMO forbids it for an add-on hosted by Mozilla, and the Firefox manifest must not
contain one.

## Prerequisites

- An AMO account with two-factor authentication turned on.
- The `livechat-extension@livechat` identifier is reserved once and for all: the first submission
  creates the add-on, the following ones add a version to the same add-on thanks to
  `browser_specific_settings.gecko.id`.
- The GitHub secrets `AMO_JWT_ISSUER` and `AMO_JWT_SECRET`, generated at
  <https://addons.mozilla.org/developers/addon/api/key/> (JWT key, not the account password).

## What the Firefox manifest contains

`extension/manifests/firefox.json` adds to the shared manifest:

```json
"background": { "scripts": ["assets/background.js"], "type": "module" },
"browser_specific_settings": {
  "gecko": {
    "id": "livechat-extension@livechat",
    "strict_min_version": "140.0",
    "data_collection_permissions": {
      "required": ["browsingActivity", "authenticationInfo"]
    }
  }
}
```

- Firefox does not run extension service workers: `background.scripts` is used instead of
  `background.service_worker` (Chromium keeps the service worker). The build therefore produces two
  manifests, one per target.
- `strict_min_version: 140.0` is the first Firefox that understands `data_collection_permissions`,
  required for any new AMO submission.
- `data_collection_permissions.required` declares the data processed:
  - `browsingActivity`: the URL of the page the user sends;
  - `authenticationInfo`: the LiveChat pairing token, stored locally and sent as
    `Authorization: Bearer` to the configured server.
- The host permission for the API is **not** in `host_permissions`: it is requested at run time from
  the options page (`optional_host_permissions`), after the server URL has been typed. Firefox
  requires a user gesture at the moment of `browser.permissions.request()`; the options handlers
  therefore request the permission before any `await`.

## Listing metadata

`extension/amo-metadata.json` is passed to `web-ext sign`:

- `summary`: bilingual summary (`en-US`, `fr`), required for a first listed version;
- `categories`: `["social-communication"]`;
- `version.license`: `all-rights-reserved` by default (there is no `LICENSE` file in the
  repository). Replace it with `MIT`, `MPL-2.0`, etc. before the first submission if the project is
  to be open source;
- `version.approval_notes`: notes for the Mozilla reviewers (no publisher server, no telemetry,
  non-minified Firefox build, permissions explained).

The public listing (name, description, screenshots, privacy policy) is completed in the Developer
Hub. The images are in `docs/store/`, and the privacy policy in [`privacy.md`](privacy.md): publish
its URL (GitHub, Pages or the project's site) in the "Privacy Policy" field.

## First submission and updates

From `extension/`:

```bash
npm run build:firefox
npm --prefix ../tools/amo-sign ci --ignore-scripts
WEB_EXT_API_KEY="$AMO_JWT_ISSUER" \
WEB_EXT_API_SECRET="$AMO_JWT_SECRET" \
../tools/amo-sign/node_modules/.bin/web-ext sign \
  --source-dir dist/firefox \
  --channel listed \
  --amo-metadata amo-metadata.json \
  --approval-timeout 0
```

`--approval-timeout 0` returns right after the submission without waiting for the review. The first
listed version creates the add-on with the metadata; the following ones add a version to the same
add-on.

Before the first publication, increase `version` in `extension/package.json`: the job checks that the
`extension-v*` tag matches, and the existing `extension-v0.3.0` tag does not contain Firefox support
yet.

In CI, the `publish-amo` job of [`extension.yml`](../../.github/workflows/extension.yml) does exactly
this, but it is **paused** until the AMO secrets exist: it only starts if the repository variable
`AMO_PUBLISH` is `true` (when it is missing, the job is skipped), and only on an `extension-v*` tag or
manually with `publish_to_amo`.

To enable it, add `AMO_JWT_ISSUER` and `AMO_JWT_SECRET` to the repository secrets, then:

```bash
gh variable set AMO_PUBLISH --body true
```

The job installs `tools/amo-sign` from its lockfile (`npm ci --ignore-scripts`) and gives the secrets
only to the signing step (`WEB_EXT_API_KEY`/`WEB_EXT_API_SECRET`). It does not touch the listing (text,
screenshots), which is still edited by hand in the Developer Hub.

## Updating installations

AMO is the update channel: after approval, Firefox updates the listed installations, without an
`update_url` or an `updates.json` file. Publishing a higher version is enough (the number comes from
`extension/package.json`). AMO may ask for a manual review: the update then arrives only after
approval, unlike a self-hosted distribution.

## Checks before submission

```bash
npm run ci:check
../tools/amo-sign/node_modules/.bin/web-ext lint --source-dir dist/firefox
```

The AMO linter must report **0 errors**. The remaining `UNSAFE_VAR_ASSIGNMENT` warnings come from
`innerHTML` with static markup in the modals and the logo; they are accepted. So is
`KEY_FIREFOX_ANDROID_UNSUPPORTED_BY_MIN_VERSION`: Firefox for Android only understands
`data_collection_permissions` from version 142, desktop Firefox from 140.

To test the Firefox package without installing it permanently:

1. `npm run build:firefox`;
2. `about:debugging#/runtime/this-firefox`;
3. "Load Temporary Add-on" → `dist/firefox/manifest.json`.

A temporary installation disappears when Firefox closes; it is only meant for local tests.

## Common AMO errors

- `update_url` rejected: remove it from the Firefox manifest, AMO handles the updates of listed
  add-ons.
- `data_collection_permissions` missing: the key is required for new submissions; `required` cannot
  mix `"none"` with a category.
- License missing: `version.license` must be a slug from the AMO list (`all-rights-reserved`,
  `MPL-2.0`, `MIT`, …).
- Minified code: AMO then requires a source archive. The Firefox build is deliberately not minified
  (`scripts/build.mjs`), so the package sent is readable; do not turn minification back on for Firefox
  without adding `--upload-source-code`.
