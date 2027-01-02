# Developing LiveChat

This guide completes the [README](../README.md): prerequisites, commands by area, running
the overlay locally, verification and releases.

## Prerequisites

- Stable Rust (see [`rust-toolchain.toml`](../rust-toolchain.toml)).
- `tauri-cli` 2 for the overlay: `cargo install tauri-cli --version ^2`.
- Node 20+ for the extension, the administration console and the overlay's JS tests.
- JDK 21 and the Android SDK for the Android app.

## Commands

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p lc-server
node --test apps/lc-overlay/dev/tests/*.mjs       # overlay JS tests
npm --prefix extension run ci:check               # extension: typecheck, lint, tests, build
(cd android && ./gradlew verify)                  # Android app: ktlint, Lint, tests, build
```

On Windows, `LISTEN_ADDRESS=127.0.0.1` avoids the firewall prompt when the server starts:
it then listens on this machine only (default: `0.0.0.0`, the whole network).

## Administration console

`cargo build`/`cargo test` on `lc-server` builds the administration console automatically
(`npm ci` then `npm run build`, from `apps/lc-server/build.rs`) when `apps/lc-admin-web`
has changed; without Node, the step is skipped with a warning and the server serves the
"console not built" page. `LC_ADMIN_WEB_BUILD=0` turns this build off (the Docker image
provides `dist/`). The console also has its own unit tests (`npm test` in
`apps/lc-admin-web`) and Playwright E2E tests against the real server (`npm run e2e`).

## Running the overlay locally

On Windows, without an update signing key. `build-mic.ps1` builds the soundboard's
microphone component, and the second `--config` embeds it in the installer, as in CI:

```powershell
powershell -ExecutionPolicy Bypass -File apps/lc-overlay/scripts/build-mic.ps1
cd apps/lc-overlay
cargo tauri build --config tauri.unsigned.conf.json --config tauri.mic.conf.json
```

The Windows audio code (`lc-win-audio`, `lc-mic-apo`, `lc-mic-setup`) is behind
`cfg(windows)`: CI checks it on a Windows runner. The soundboard engine (`lc-audio`) and
the recorder (`lc-recorder`) have no OS-specific code and can also be tested on Linux.

The board can also run in a browser, without Tauri or a server, with the
`apps/lc-overlay/dev/board-mock.html` harness (see
[`apps/lc-overlay/dev/README.md`](../apps/lc-overlay/dev/README.md)). The README
screenshots come from it (`board-mock.html?media`).

## Verification

The verification pipeline (properties, contracts, fuzzing, mutation, load, chaos, canary)
is described in [`docs/rust/verification.md`](rust/verification.md) (in French): the local
battery is `cargo xtask verify --offline` (plus `--mutants` for mutation, kill-or-justify),
the nightly [`verification-nightly.yml`](../.github/workflows/verification-nightly.yml)
compares the scores with
[`scripts/mutants-baseline.json`](../scripts/mutants-baseline.json), and the
[`/verify`](../.claude/skills/verify/SKILL.md) skill covers every change written by an
agent up to the canary, before any deployment.

The Rust CI ([`rust.yml`](../.github/workflows/rust.yml)) checks formatting, clippy
(`-D warnings`), the MSRV, the tests (Linux and Windows, doctests included), the
administration console (typecheck, tests, build, E2E), the Docker image build with a smoke
test, `cargo deny` and `cargo audit`.

## Releases

A release is prepared with [`scripts/release.ps1`](../scripts/release.ps1) (`plan`,
`bump`, `check`, `deploy-server`), following the
[`/release`](../.claude/skills/release/SKILL.md) skill: a `release/*` PR changes the
versions, then on merge [`release.yml`](../.github/workflows/release.yml) puts the tags
below on the merge commit and starts the builds. The server is then deployed, and the
overlay release is published as *Latest*.
[`release-check.yml`](../.github/workflows/release-check.yml) rejects a PR where a
component does not have the same version in all its files.

| Component | Tag | Result |
| --- | --- | --- |
| Server | `server-v*` | Matching versioned image and `:latest` on GHCR, published after a smoke test of the container ([`server-image.yml`](../.github/workflows/server-image.yml)) |
| Overlay | `overlay-v*` (= `version` in [`apps/lc-overlay/tauri.conf.json`](../apps/lc-overlay/tauri.conf.json)) | Draft release with the signed installer and `latest.json` ([`overlay-tauri.yml`](../.github/workflows/overlay-tauri.yml)) |
| Extension | `extension-v*` (= `version` in `extension/package.json`) | GitHub release with both zips, published to the Chrome Web Store and addons.mozilla.org ([`extension.yml`](../.github/workflows/extension.yml)) |
| Android app | `android-v*` (= `version` in `android/version.json`) | GitHub release with the signed APK, and the rolling `android-latest` release (APK behind the installation QR code, `version.json` read by installed apps) ([`android.yml`](../.github/workflows/android.yml)) |

The `extension-latest` release is rebuilt continuously from `main`.

The overlay updates itself from the release marked **Latest**: it checks each time the
board opens, downloads the new version in the background and installs it when the user
clicks. Publishing the draft of an overlay release and marking it *Latest* therefore
triggers the update of every installed overlay; only stable overlay releases may be
*Latest* (extension and Android app releases never are). Details:
[`docs/rust/overlay-release.md`](rust/overlay-release.md) (in French).

## History

Before the Rust rewrite, the repository contained a Node/Prisma server and an Electron
overlay; those sources were removed from the repository and archived under the git tag
`legacy-ts-2.0.2` (`git checkout legacy-ts-2.0.2 -- server overlay`). The `server/…` and
`overlay/…` paths quoted in comments in the Rust code refer to that tag.
