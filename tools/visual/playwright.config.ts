// Régression visuelle du board de l'overlay (shell Tauri simulé,
// apps/lc-overlay/dev/board-mock.html) et de la console d'admin (dist construit,
// API simulée par page.route avec src/test-fixtures.ts) : chaque vue est
// comparée pixel à pixel à sa référence versionnée dans tests/__screenshots__.
//
// Les références sont des captures Linux (Ubuntu 24.04, Chromium de Playwright,
// polices Liberation et Noto Color Emoji installées par
// `playwright install --with-deps`) : la CI et l'espace Coder produisent les
// mêmes pixels, Windows non. La config refuse donc un autre système, sauf
// LC_VISUAL_ANY_OS=1 (pour regarder, jamais pour mettre à jour les références).
//
// Construire la console d'abord : `npm ci && npm run build` dans apps/lc-admin-web.

import { defineConfig, devices } from '@playwright/test';

if (process.platform !== 'linux' && process.env.LC_VISUAL_ANY_OS !== '1') {
  throw new Error(
    'Les références visuelles sont des captures Linux : lancer `npm test` dans Coder ' +
      '(`projet run "cd tools/visual && npm test"`) ou en CI, pas sous ' +
      process.platform +
      '.',
  );
}

// Port fixe : la console affiche l'adresse de l'instance (127.0.0.1:39419),
// qui fait donc partie des captures.
const port = 39_419;

export default defineConfig({
  testDir: './tests',
  testMatch: '**/*.spec.ts',
  // Un nom par capture, sans suffixe de système : il n'y a qu'une référence.
  snapshotPathTemplate: '{testDir}/__screenshots__/{testFilePath}/{arg}{ext}',
  fullyParallel: false,
  workers: 1,
  // Une capture instable est un défaut à corriger, pas à rejouer.
  retries: 0,
  forbidOnly: !!process.env.CI,
  reporter: process.env.CI ? [['list'], ['html', { open: 'never' }]] : [['list']],
  timeout: 30_000,
  expect: {
    toHaveScreenshot: {
      animations: 'disabled',
      caret: 'hide',
      scale: 'css',
      // Le rendu est déterministe (même Chromium, mêmes polices, heure figée) :
      // la tolérance n'absorbe que l'anticrénelage, pas un changement de mise en page.
      maxDiffPixelRatio: 0.001,
    },
  },
  use: {
    ...devices['Desktop Chrome'],
    baseURL: `http://127.0.0.1:${port}`,
    viewport: { width: 1280, height: 800 },
    deviceScaleFactor: 1,
    locale: 'fr-FR',
    timezoneId: 'Europe/Paris',
    colorScheme: 'dark',
    reducedMotion: 'reduce',
    trace: 'retain-on-failure',
  },
  projects: [{ name: 'chromium' }],
  webServer: {
    command: 'node serve.mjs',
    url: `http://127.0.0.1:${port}/dev/board-mock.html`,
    reuseExistingServer: !process.env.CI,
    timeout: 30_000,
    env: { LC_VISUAL_PORT: String(port) },
  },
});
