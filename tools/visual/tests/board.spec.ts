// Régression visuelle du board de l'overlay, dans un navigateur ordinaire avec
// le shell Tauri simulé (apps/lc-overlay/dev/board-mock.js, rôle admin,
// vignettes générées en SVG : aucune vidéo à décoder). Chaque vue est capturée
// une fois posée et comparée à sa référence dans __screenshots__.

import { expect, test, type Page } from '@playwright/test';
import { settle, stabilize } from './stable';

const BOARD = '/dev/board-mock.html';

async function openBoard(page: Page, theme?: 'dark' | 'light') {
  await stabilize(page);
  if (theme) {
    // Préférence de thème du board (core/theme.js), posée avant le premier rendu.
    await page.addInitScript((value) => localStorage.setItem('livechat.theme', value), theme);
  }
  await page.goto(BOARD);
  await expect(page.getByRole('tab', { name: 'Board', exact: true })).toHaveAttribute('aria-selected', 'true');
  await expect(page.locator('#view .card').first()).toBeVisible();
  await settle(page);
}

async function openTab(page: Page, name: string | RegExp) {
  const tab = page.getByRole('tab', { name });
  await tab.click();
  await expect(tab).toHaveAttribute('aria-selected', 'true');
  await settle(page);
}

test('board : liste des médias, thème sombre', async ({ page }) => {
  await openBoard(page);
  await expect(page.locator('html')).not.toHaveAttribute('data-theme', 'light');
  await expect(page).toHaveScreenshot('board-media-dark.png');
});

test('board : liste des médias, thème clair', async ({ page }) => {
  await openBoard(page, 'light');
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
  await expect(page).toHaveScreenshot('board-media-light.png');
});

test('board : soundboard', async ({ page }) => {
  await openBoard(page);
  await openTab(page, /^Soundboard/);
  await expect(page.locator('#view .sb-transport')).toBeVisible();
  await expect(page).toHaveScreenshot('board-soundboard.png');
});

test('board : file d’attente', async ({ page }) => {
  await openBoard(page);
  await openTab(page, /^File d’attente/);
  await expect(page).toHaveScreenshot('board-queue.png');
});
