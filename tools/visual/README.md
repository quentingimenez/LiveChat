# `tools/visual/` — visual regression

Playwright screenshots (`toHaveScreenshot`) of the main views, compared pixel by pixel with the
versioned references in `tests/__screenshots__/`:

| Spec | Views | Data |
| --- | --- | --- |
| `tests/board.spec.ts` | overlay board: media list (dark and light themes), soundboard, queue | simulated Tauri shell, `apps/lc-overlay/dev/board-mock.html` (admin role, generated SVG thumbnails) |
| `tests/admin.spec.ts` | admin console: login, dashboard, guilds, overview of a guild, roles and permissions | built dist (`apps/lc-admin-web/dist`), API simulated by `page.route` with `apps/lc-admin-web/src/test-fixtures.ts` |

`serve.mjs` serves both on a single port (39419): the console under `/admin/`, like lc-server, and
`apps/lc-overlay` at the root. Behavior against the real server is still covered by
`apps/lc-admin-web/e2e`, and random exploration by `tools/bombadil`.

## What keeps the screenshots stable

- **System**: the references are Linux screenshots (Ubuntu 24.04, Chromium from `@playwright/test`
  1.65.1). CI (`visual.yml`, `ubuntu-24.04`) and the Coder workspace reproduce them; Windows does
  not, and the config refuses to run there.
- **Fonts**: the Windows families of the stylesheets (Segoe UI, Cascadia Mono, Consolas, Segoe UI
  Emoji) are redirected to Liberation Sans/Mono and Noto Color Emoji, installed by
  `playwright install --with-deps`; a test fails right away if they are missing
  (`tests/stable.ts`).
- **Time**: `Date.now()` is frozen at 2026-11-15 12:00 UTC (relative dates, mock data computed from
  now).
- **Motion**: animations and transitions off, caret hidden, `prefers-reduced-motion`, screenshot taken
  once skeletons and `aria-busy` areas are gone.
- **Tolerance**: 0.1% of the pixels (antialiasing), no retries: an unstable screenshot is a defect to
  fix.

## Running

Always in Coder (or in CI), from the repository root:

```sh
projet run 'cd apps/lc-admin-web && npm ci && npm run build && cd ../../tools/visual && npm ci && npx playwright install chromium && npm test'
```

For an intended interface change: look at the diff, then regenerate the references and bring them
back into the commit:

```sh
projet run '… && npm run update'
scp -r livechat.coder:<copy>/tools/visual/tests/__screenshots__ tools/visual/tests/
```

(`<copy>` is the path on the last line of `projet run`.) In CI, a failure publishes the
`visual-report` artifact: for each view, the reference, the screenshot and the diff.

Other commands: `npm run typecheck` (`tsc --noEmit`), `npm run unit` (`node:test` tests of the static
server, `serve.test.mjs`).
