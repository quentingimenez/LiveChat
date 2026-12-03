// End-to-end verification of the « Rôles et droits » matrix against the real
// lc-server binary: the table rendered by the console must expose every cell of
// the API contract (73 cells: 52 editable, 21 fixed), the fixed cells must not
// be checkable, and a save must carry only the cells the operator changed.
//
// The expectations are read from `GET /admin/api/rights` at the start of each
// test, not copied from the console code, so a drift between the server matrix
// and the screen fails here.

import { expect, test, type Locator, type Page } from '@playwright/test';
import { E2E_PORT, E2E_SECRET } from '../playwright.config';

// The server refuses mutations without a trusted `Origin` (AUD-COR-14). A real
// same-origin `fetch` from the console sends it; Playwright's APIRequestContext
// does not, so direct API calls below announce the page origin explicitly.
const ORIGIN = `http://127.0.0.1:${E2E_PORT}`;

const SURFACES = [
  { id: 'overlay', label: 'Overlay' },
  { id: 'extension', label: 'Extension' },
  { id: 'discord', label: 'Bot Discord' },
] as const;

interface Cell {
  allowed: boolean;
  fixed: boolean;
  default: boolean;
}

interface Action {
  id: string;
  cells: Record<string, Cell>;
}

interface Surface {
  id: string;
  columns: string[];
  actions: Action[];
}

interface Matrix {
  surfaces: Surface[];
  discordAdminIsAdmin: boolean;
}

async function login(page: Page) {
  await page.goto('/admin/');
  await page.getByLabel('Secret d’administration').fill(E2E_SECRET);
  await page.getByRole('button', { name: 'Se connecter avec le secret' }).click();
  await expect(page.getByRole('heading', { name: 'Tableau de bord' })).toBeVisible();
}

async function matrix(page: Page): Promise<Matrix> {
  const response = await page.request.get('/admin/api/rights');
  expect(response.status()).toBe(200);
  return (await response.json()) as Matrix;
}

function surfaceOf(body: Matrix, id: string): Surface {
  const surface = body.surfaces.find((entry) => entry.id === id);
  expect(surface, `surface ${id}`).toBeTruthy();
  return surface as Surface;
}

async function openTab(page: Page, label: string) {
  await page.getByRole('button', { name: label, exact: true }).click();
}

/** Row of the table of the current surface, located by action id. */
function rowOf(page: Page, body: Matrix, surfaceId: string, actionId: string): Locator {
  const surface = surfaceOf(body, surfaceId);
  const index = surface.actions.findIndex((action) => action.id === actionId);
  expect(index, `action ${surfaceId}.${actionId}`).toBeGreaterThanOrEqual(0);
  return page.locator('section.card table tbody tr').nth(index);
}

/** Checkbox of an editable cell inside its row. */
function checkboxOf(row: Locator, surface: Surface, action: Action, role: string) {
  const editable = surface.columns.filter((column) => !action.cells[column].fixed);
  const position = editable.indexOf(role);
  expect(position, `editable role ${role}`).toBeGreaterThanOrEqual(0);
  return row.locator('input[type=checkbox]').nth(position);
}

test.beforeEach(async ({ page }) => {
  await login(page);
});

test('every surface and every row of the API matrix is rendered, fixed cells are not checkable', async ({
  page,
}) => {
  const body = await matrix(page);
  await page.goto('/admin/#/roles');
  await expect(page.getByRole('heading', { name: 'Rôles et droits' })).toBeVisible();

  let total = 0;
  let fixed = 0;
  for (const { id, label } of SURFACES) {
    await openTab(page, label);
    const surface = surfaceOf(body, id);
    await expect(page.getByRole('heading', { name: label, exact: true })).toBeVisible();
    await expect(page.locator('section.card table tbody tr')).toHaveCount(surface.actions.length);

    for (const [index, action] of surface.actions.entries()) {
      const row = page.locator('section.card table tbody tr').nth(index);
      for (const [columnIndex, column] of surface.columns.entries()) {
        const cell = action.cells[column];
        const tableCell = row.locator('td').nth(columnIndex + 1);
        if (cell.fixed) {
          fixed += 1;
          await expect(tableCell.locator('.cell-fixed')).toBeVisible();
          await expect(tableCell.locator('input[type=checkbox]')).toHaveCount(0);
        } else {
          total += 1;
          const box = tableCell.locator('input[type=checkbox]');
          await expect(box).toHaveCount(1);
          await expect(box).toBeChecked({ checked: cell.allowed });
        }
      }
      // Rightmost column: the enforcement badge.
      await expect(row.locator('td').last()).toContainText(/Vérifié/);
    }

    const switchBox = page.getByRole('checkbox', {
      name: /Un administrateur du serveur Discord/i,
    });
    if (id === 'discord') {
      await expect(switchBox).toBeVisible();
    } else {
      await expect(switchBox).toHaveCount(0);
    }
  }

  // The contract counts: 39 overlay + 6 extension + 28 discord = 73 cells,
  // of which 52 editable and 21 fixed.
  expect(total + fixed).toBe(73);
  expect(total).toBe(52);
  expect(fixed).toBe(21);
});

test('only the changed cell is sent, cancel restores, reset saves the default and the audit records the PUT', async ({
  page,
}) => {
  const body = await matrix(page);
  const overlay = surfaceOf(body, 'overlay');
  const addMedia = overlay.actions.find((action) => action.id === 'addMedia');
  expect(addMedia).toBeTruthy();
  const guestCell = (addMedia as Action).cells.guest;
  expect(guestCell.fixed).toBe(false);
  expect(guestCell.default).toBe(false);

  const puts: unknown[] = [];
  page.on('request', (request) => {
    if (request.method() === 'PUT' && new URL(request.url()).pathname === '/admin/api/rights') {
      puts.push(request.postDataJSON());
    }
  });

  await page.goto('/admin/#/roles');
  await openTab(page, 'Overlay');
  const row = rowOf(page, body, 'overlay', 'addMedia');
  const guest = checkboxOf(row, overlay, addMedia as Action, 'guest');
  const save = page.getByRole('button', { name: 'Enregistrer' });

  await expect(save).toBeDisabled();
  await guest.check();
  await expect(save).toBeEnabled();

  await save.click();
  await expect(save).toBeDisabled();
  expect(puts).toHaveLength(1);
  // Only the changed cell, and no flag because the switch was not touched.
  expect(puts[0]).toEqual({
    cells: [{ surface: 'overlay', action: 'addMedia', role: 'guest', allowed: true }],
  });

  // The server answered with the saved matrix.
  await expect
    .poll(async () => {
      const current = await matrix(page);
      return surfaceOf(current, 'overlay')
        .actions.find((action) => action.id === 'addMedia')?.cells.guest.allowed;
    })
    .toBe(true);

  // Audit: one `rights.update` row for the PUT, with its status.
  const audit = await page.request.get('/admin/api/audit?limit=5&query=rights.update');
  expect(audit.status()).toBe(200);
  const items = ((await audit.json()) as { items: Array<Record<string, unknown>> }).items;
  expect(items.length).toBeGreaterThanOrEqual(1);
  expect(items[0].action).toBe('rights.update');
  expect(items[0].method).toBe('PUT');
  expect(items[0].path).toBe('/admin/api/rights');
  expect(items[0].status).toBe(200);

  // Cancel: the member cell is editable and defaults to true; clicking it
  // makes the form dirty, Annuler restores the saved value and sends nothing.
  const member = checkboxOf(row, overlay, addMedia as Action, 'member');
  await member.uncheck();
  await expect(save).toBeEnabled();
  await page.getByRole('button', { name: 'Annuler' }).click();
  await expect(member).toBeChecked();
  await expect(save).toBeDisabled();
  expect(puts).toHaveLength(1);

  // « Valeurs par défaut » puts the overridden guest cell back to `false`
  // (its built-in default) and saves that value.
  const reset = page.getByRole('button', { name: 'Valeurs par défaut' });
  await reset.click();
  await expect(guest).not.toBeChecked();
  await expect(save).toBeEnabled();
  await save.click();
  await expect(save).toBeDisabled();
  expect(puts).toHaveLength(2);
  expect(puts[1]).toEqual({
    cells: [{ surface: 'overlay', action: 'addMedia', role: 'guest', allowed: false }],
  });

  await expect
    .poll(async () => {
      const current = await matrix(page);
      return surfaceOf(current, 'overlay')
        .actions.find((action) => action.id === 'addMedia')?.cells.guest.allowed;
    })
    .toBe(false);
});

test('keeps the draft across surface tabs and Annuler reverts every surface', async ({ page }) => {
  const body = await matrix(page);
  await page.goto('/admin/#/roles');

  const overlay = surfaceOf(body, 'overlay');
  const addMedia = overlay.actions.find((action) => action.id === 'addMedia') as Action;
  const overlayGuest = checkboxOf(rowOf(page, body, 'overlay', 'addMedia'), overlay, addMedia, 'guest');

  const extension = surfaceOf(body, 'extension');
  const pair = extension.actions.find((action) => action.id === 'pair') as Action;
  const extensionGuest = checkboxOf(rowOf(page, body, 'extension', 'pair'), extension, pair, 'guest');

  await openTab(page, 'Overlay');
  // Flip both cells away from their saved value; each surface keeps its half of
  // the draft when the operator switches tabs.
  await overlayGuest.setChecked(!addMedia.cells.guest.allowed);
  await openTab(page, 'Extension');
  await extensionGuest.setChecked(!pair.cells.guest.allowed);
  await expect(extensionGuest).toBeChecked({ checked: !pair.cells.guest.allowed });
  await openTab(page, 'Overlay');
  await expect(overlayGuest).toBeChecked({ checked: !addMedia.cells.guest.allowed });

  // A single Annuler drops the edits of every surface, without a PUT.
  await page.getByRole('button', { name: 'Annuler' }).click();
  await expect(overlayGuest).toBeChecked({ checked: addMedia.cells.guest.allowed });
  await openTab(page, 'Extension');
  await expect(extensionGuest).toBeChecked({ checked: pair.cells.guest.allowed });

  // The server matrix is unchanged.
  const current = await matrix(page);
  expect(
    surfaceOf(current, 'overlay').actions.find((action) => action.id === 'addMedia')?.cells.guest
      .allowed,
  ).toBe(addMedia.cells.guest.allowed);
  expect(
    surfaceOf(current, 'extension').actions.find((action) => action.id === 'pair')?.cells.guest
      .allowed,
  ).toBe(pair.cells.guest.allowed);
});

test('fixed cells, foreign origins and anonymous calls are refused without writing', async ({
  page,
  browser,
}) => {
  // Valid cell first, then a fixed one: the whole PUT must be rejected before
  // any row is written.
  const refused = await page.request.put('/admin/api/rights', {
    headers: { Origin: ORIGIN },
    data: {
      cells: [
        { surface: 'overlay', action: 'addMedia', role: 'guest', allowed: true },
        { surface: 'overlay', action: 'addMedia', role: 'admin', allowed: false },
      ],
    },
  });
  expect(refused.status()).toBe(400);
  expect(((await refused.json()) as { error: string }).error).toBe('fixed_right');

  const current = await matrix(page);
  expect(surfaceOf(current, 'overlay').actions.find((action) => action.id === 'addMedia')?.cells.guest.allowed).toBe(false);

  // A mutation from another origin is refused as well.
  const foreign = await page.request.put('/admin/api/rights', {
    data: { cells: [{ surface: 'overlay', action: 'addMedia', role: 'guest', allowed: true }] },
    headers: { Origin: 'https://evil.example' },
  });  expect(foreign.status()).toBe(403);
  expect(((await foreign.json()) as { error: string }).error).toBe('invalid_origin');

  const afterForeign = await matrix(page);
  expect(
    surfaceOf(afterForeign, 'overlay').actions.find((action) => action.id === 'addMedia')?.cells.guest
      .allowed,
  ).toBe(false);

  // No session cookie: a fresh browser context has none, the API answers 401.
  const anonymous = await browser.newContext();
  const unauthorized = await anonymous.request.get(`${ORIGIN}/admin/api/rights`);
  expect(unauthorized.status()).toBe(401);
  await anonymous.close();
});
