# `tools/bombadil/` — property-based exploration of the interface

[Bombadil](https://github.com/antithesishq/bombadil) (Antithesis, MIT) drives a Chromium: it
clicks, types, scrolls and navigates at random, and checks properties written in TypeScript at each
state. It completes the Playwright scenarios of `apps/lc-admin-web/e2e`: it finds the errors that
only appear after a sequence of actions no scenario planned for.

| Spec | Target | Runner |
| --- | --- | --- |
| `specs/admin-console.ts` | admin console, against the real `lc-server` binary (fresh database, two guilds created, session opened with the secret) | `npm run admin` |
| `specs/board.ts` | overlay board in a browser, through the mock of the Tauri shell (`apps/lc-overlay/dev/board-mock.html?media`) | `npm run board` |

Properties checked:

- by default (Bombadil): no uncaught exception, no unhandled promise rejection, no console error, no
  HTTP response ≥ 400;
- `noLeakedValues`: never `undefined`, `NaN` or `[object Object]` on screen;
- `noLastingBlankPage`: an empty page becomes non-empty again within 5 s.

On the console, the explorer never clicks "Se déconnecter" (log out: the login screen receives an
expected 401). On the board, it also triggers events of the mock: end of the media, WebSocket loss,
server restart, "Paramètres…" (settings) tray entry.

## Running

Bombadil only runs on Linux and macOS (no Windows binary); it drives the Chrome or Chromium found on
the `PATH`. In CI:

- on each change: `test (ubuntu-latest)` job of `rust.yml`, 3 min per target, not blocking yet, traces
  in the `bombadil-traces` artifact;
- every night (and on request, *Run workflow* with the duration in minutes): `bombadil-nightly.yml`,
  20 min per target, the board in five modes of the mock (`admin`, `member`, `guest`, `empty`,
  `removed`), with the `*-soak.ts` specs. Traces are only uploaded on failure. In addition, at
  10 min: the mock states that no action of the spec reaches (`settings`, `update=ready`,
  `update=downloading`, `nozone`, `member-empty`, `guest-removed`) and two other window sizes
  (1920 × 1080 and 1024 × 768).

The `*-soak.ts` specs add `noDomNodeLeak` and `noListenerLeak` (`specs/leaks.ts`): over 2 minutes, the
number of DOM nodes or listeners must not explode. Bombadil measures without forcing the garbage
collector, and normal growth already reaches thousands of listeners in a few seconds; the thresholds,
at about three times the observed maximum, therefore only catch a leak that runs away.

```sh
npm ci
npm run typecheck
npm test
# Console: build the console first, then the server, which embeds it.
(cd ../../apps/lc-admin-web && npm ci && npm run build)
cargo build -p lc-server
LC_SERVER_BIN=../../target/debug/lc-server npm run admin
npm run board
```

`npm test` runs the `node:test` tests (without Bombadil or a browser): `static-server.test.mjs`
protects the static server of `run-board.mjs`, which answers 404 when a file disappears between the
`stat` and the open (an uncaught stream error killed node in the middle of a target, leaving an orphan
Chrome that blocked the runner); `lib.test.mjs` protects the options passed to Bombadil, including the
window size. `release-check` runs them on each PR.

Variables: `BOMBADIL_TIME_LIMIT` (`3m`), `BOMBADIL_WIDTH` (`1280`) and `BOMBADIL_HEIGHT` (`800`, the
size of the explored window: change it to see the board at other sizes), `BOMBADIL_NO_SANDBOX=1`
(Chromium without a sandbox, useful in a container or in CI), `BOMBADIL_CMD` (Bombadil command as a
JSON array, for example `["wsl.exe","-d","Ubuntu","--","bombadil"]`), `LC_BOMBADIL_ADMIN_PORT`
(39417), `LC_BOMBADIL_BOARD_PORT` (39418), `LC_BOMBADIL_BOARD_QUERY` (options of the mock, `media`; for
example `role=guest&media`), `BOMBADIL_SPEC` and `BOMBADIL_OUTPUT` (spec and output folder, by default
those of the target).

The console's server runs with `NODE_ENV=development`: this is what exempts loopback clients from the
rate limits, which the explorer, much faster than a person, reaches in under a minute.

## Reading a failure

The exit code is 2 when a property is violated. The output gives the property, the moment and the
replay command; `out/<admin|board>/` contains `trace.jsonl` and the screenshots:

```sh
npx bombadil browser inspect out/board
```

The replay (`--reproduce`) is approximate: it fails if the application diverges.
