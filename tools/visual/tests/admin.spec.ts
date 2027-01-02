// Régression visuelle de la console d'admin : le dist construit
// (apps/lc-admin-web, `npm run build`), servi sous /admin/ comme par lc-server,
// avec l'API simulée par page.route à partir des fixtures typées de la console
// (src/test-fixtures.ts). Les données ne dépendent donc ni d'une base neuve ni
// de l'heure : les mêmes pixels à chaque run. Le comportement contre le vrai
// serveur reste couvert par apps/lc-admin-web/e2e.

import { expect, test, type Page, type Route } from '@playwright/test';
import type {
  AuditResponse,
  IngestionsResponse,
  Session,
} from '../../../apps/lc-admin-web/src/api/types';
import {
  auditFixture,
  guildDetailFixture,
  guildFixture,
  healthFixture,
  overviewFixture,
  rightsFixture,
} from '../../../apps/lc-admin-web/src/test-fixtures';
import { FROZEN_TIME, settle, stabilize } from './stable';

// Fenêtre assez haute pour les vues principales : la barre latérale fait
// 100vh, une capture pleine page la montrerait coupée sous le pli.
test.use({ viewport: { width: 1280, height: 900 } });

const session: Session = {
  method: 'secret',
  user: null,
  expiresAt: new Date(FROZEN_TIME.getTime() + 12 * 3600 * 1000).toISOString(),
};
const audit: AuditResponse = { items: auditFixture, nextBefore: null };
const ingestions: IngestionsResponse = { items: [] };

/** Réponses de l'API par chemin (GET) ; tout autre appel répond 404, que la console sait afficher. */
const api: Record<string, unknown> = {
  '/admin/api/overview': overviewFixture,
  '/admin/api/health': healthFixture,
  '/admin/api/audit': audit,
  '/admin/api/ingestions': ingestions,
  '/admin/api/rights': rightsFixture,
  [`/admin/api/guilds/${guildFixture.id}`]: guildDetailFixture,
};

/** Simule l'API ; `loggedIn: false` fait répondre 401 à la session, avec les deux méthodes de connexion. */
async function mockApi(page: Page, { loggedIn }: { loggedIn: boolean }) {
  const unexpected: string[] = [];
  const handle = (route: Route) => {
    const url = new URL(route.request().url());
    if (url.pathname === '/admin/auth/session') {
      return loggedIn
        ? route.fulfill({ json: session })
        : route.fulfill({
            status: 401,
            json: { error: 'unauthorized', methods: { discord: true, discordUrl: null, secret: true } },
          });
    }
    // Pas de flux d'événements : la console passe à son repli documenté (polling).
    if (url.pathname === '/admin/api/events') {
      return route.fulfill({ status: 204 });
    }
    if (route.request().method() === 'GET' && url.pathname in api) {
      return route.fulfill({ json: api[url.pathname] });
    }
    unexpected.push(`${route.request().method()} ${url.pathname}`);
    return route.fulfill({ status: 404, json: { error: 'not_found' } });
  };
  await page.route('**/admin/auth/**', handle);
  await page.route('**/admin/api/**', handle);
  return unexpected;
}

async function open(page: Page, hash: string, heading: string | RegExp, loggedIn = true) {
  await stabilize(page);
  const unexpected = await mockApi(page, { loggedIn });
  await page.goto(`/admin/${hash}`);
  await expect(page.getByRole('heading', { name: heading }).first()).toBeVisible();
  await settle(page);
  // Un appel non simulé changerait la vue en « indisponible » : le dire plutôt
  // que de figer cet état dans la référence.
  expect(unexpected, `appels d'API non simulés : ${unexpected.join(', ')}`).toEqual([]);
}

test('console : connexion', async ({ page }) => {
  await open(page, '', /Connexion|LiveChat/, false);
  await expect(page.getByLabel('Secret d’administration')).toBeVisible();
  await expect(page).toHaveScreenshot('admin-login.png');
});

test('console : tableau de bord', async ({ page }) => {
  await open(page, '#/dashboard', 'Tableau de bord');
  await expect(page).toHaveScreenshot('admin-dashboard.png');
});

test('console : guildes', async ({ page }) => {
  await open(page, '#/guilds', 'Guildes');
  await expect(page.getByRole('link', { name: guildFixture.name, exact: true })).toBeVisible();
  await expect(page).toHaveScreenshot('admin-guilds.png');
});

test('console : guilde, vue d’ensemble', async ({ page }) => {
  await open(page, `#/guilds/${guildFixture.id}/overview`, guildFixture.name);
  await expect(page).toHaveScreenshot('admin-guild-overview.png');
});

test('console : rôles et droits', async ({ page }) => {
  await open(page, '#/roles', /Rôles/);
  await expect(page).toHaveScreenshot('admin-roles.png');
});
