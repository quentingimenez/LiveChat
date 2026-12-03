import { fireEvent, render, screen, waitFor, within } from '@testing-library/preact';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { RightsResponse } from '../api/types';
import { App } from '../app';
import { rightsFixture } from '../test-fixtures';

const session = {
  method: 'secret' as const,
  user: { id: '1', name: 'Quentin', avatarUrl: null },
  expiresAt: '2026-11-22T12:00:00.000Z',
};

function response(body: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    text: async () => JSON.stringify(body),
  } as unknown as Response;
}

interface PutBody {
  cells: unknown[];
  discordAdminIsAdmin?: boolean;
}

function mockRightsApi(
  discordAdminIsAdmin: boolean,
  patch?: (fixture: RightsResponse) => void,
) {
  const puts: PutBody[] = [];
  const matrix = structuredClone(rightsFixture);
  patch?.(matrix);
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url === '/admin/auth/session') {
        return response(session);
      }
      if (url === '/admin/api/rights' && init?.method === 'PUT') {
        const body = JSON.parse(String(init.body)) as PutBody;
        puts.push(body);
        return response({
          ...matrix,
          discordAdminIsAdmin: body.discordAdminIsAdmin ?? discordAdminIsAdmin,
        });
      }
      if (url === '/admin/api/rights') {
        return response({ ...matrix, discordAdminIsAdmin });
      }
      return response({ error: 'not_found' }, 404);
    }),
  );
  return puts;
}

function openRolesPage() {
  window.scrollTo = vi.fn();
  window.location.hash = '#/roles';
  render(<App />);
}

function discordSwitch(): HTMLInputElement {
  return screen.getByRole('checkbox', {
    name: /Un administrateur du serveur Discord/i,
  }) as HTMLInputElement;
}

function saveButton(): HTMLButtonElement {
  return screen.getByRole('button', { name: 'Enregistrer' }) as HTMLButtonElement;
}

afterEach(() => {
  vi.unstubAllGlobals();
  window.location.hash = '';
});

describe('Rôles et droits — commutateur Discord', () => {
  it('restores the switch with « Valeurs par défaut » and saves it', async () => {
    const puts = mockRightsApi(false);
    openRolesPage();
    fireEvent.click(await screen.findByRole('button', { name: 'Bot Discord' }));

    // The switch is currently off (saved server_flags row). Before the fix,
    // « Valeurs par défaut » left it off and the Enregistrer button disabled.
    const before = discordSwitch();
    expect(before.checked).toBe(false);
    expect(saveButton().disabled).toBe(true);

    fireEvent.click(screen.getByRole('button', { name: 'Valeurs par défaut' }));
    expect(discordSwitch().checked).toBe(true);
    expect(saveButton().disabled).toBe(false);

    fireEvent.click(saveButton());
    await waitFor(() => expect(puts).toHaveLength(1));
    expect(puts[0]).toEqual({ cells: [], discordAdminIsAdmin: true });
  });

  it('explains that the switch does not replace a linked account', async () => {
    mockRightsApi(true);
    openRolesPage();
    fireEvent.click(await screen.findByRole('button', { name: 'Bot Discord' }));

    // The old label promised admin rights “même sans compte lié”, which
    // lc-discord::rights::check does not grant for /msg, /dire and /media-add.
    expect(screen.queryByText(/même\s+sans compte lié/)).toBeNull();
    expect(await screen.findByText(/ne remplace pas un compte lié/)).toBeTruthy();

    fireEvent.click(discordSwitch());
    expect(screen.queryByText(/ne remplace pas un compte lié/)).toBeNull();
  });
});

describe('Rôles et droits — matrice', () => {
  function cellCheckbox(name: RegExp): HTMLInputElement {
    return screen.getByRole('checkbox', { name }) as HTMLInputElement;
  }

  it('renders fixed cells without a checkbox', async () => {
    mockRightsApi(true);
    openRolesPage();
    await screen.findByRole('heading', { name: 'Overlay' });

    const fixedRow = screen.getByText('Recevoir les médias').closest('tr') as HTMLElement;
    expect(within(fixedRow).queryAllByRole('checkbox')).toHaveLength(0);
    expect(within(fixedRow).getAllByText(/toujours accordé/)).toHaveLength(3);

    const editableRow = screen.getByText('Ajouter des médias').closest('tr') as HTMLElement;
    // Guest and member are editable; the admin column is fixed on this row.
    expect(within(editableRow).getAllByRole('checkbox')).toHaveLength(2);
  });

  it('shows the Discord switch only on the discord surface', async () => {
    mockRightsApi(true);
    openRolesPage();
    await screen.findByRole('heading', { name: 'Overlay' });
    expect(screen.queryByRole('checkbox', { name: /Un administrateur du serveur Discord/i })).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: 'Extension' }));
    expect(screen.queryByRole('checkbox', { name: /Un administrateur du serveur Discord/i })).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: 'Bot Discord' }));
    expect(discordSwitch()).toBeTruthy();
  });

  it('sends only the changed cell and enables Enregistrer', async () => {
    const puts = mockRightsApi(true);
    openRolesPage();
    await screen.findByRole('heading', { name: 'Overlay' });

    expect(saveButton().disabled).toBe(true);
    fireEvent.click(cellCheckbox(/Ajouter des médias — Invité/));
    expect(saveButton().disabled).toBe(false);

    fireEvent.click(saveButton());
    await waitFor(() => expect(puts).toHaveLength(1));
    // Only the edited cell, and no flag: the switch was not touched.
    expect(puts[0]).toEqual({
      cells: [{ surface: 'overlay', action: 'addMedia', role: 'guest', allowed: true }],
    });
    await waitFor(() => expect(saveButton().disabled).toBe(true));
  });

  it('restores the draft with Annuler', async () => {
    const puts = mockRightsApi(true);
    openRolesPage();
    await screen.findByRole('heading', { name: 'Overlay' });

    fireEvent.click(cellCheckbox(/Ajouter des médias — Membre/));
    expect(cellCheckbox(/Ajouter des médias — Membre/).checked).toBe(false);
    expect(saveButton().disabled).toBe(false);

    fireEvent.click(screen.getByRole('button', { name: 'Annuler' }));
    expect(cellCheckbox(/Ajouter des médias — Membre/).checked).toBe(true);
    expect(saveButton().disabled).toBe(true);
    expect(puts).toHaveLength(0);
  });

  it('resets an overridden cell to its built-in default and saves that default', async () => {
    const puts = mockRightsApi(true, (fixture) => {
      const addMedia = fixture.surfaces[0].actions.find((action) => action.id === 'addMedia');
      addMedia!.cells.guest.allowed = true; // override of a `false` default
    });
    openRolesPage();
    await screen.findByRole('heading', { name: 'Overlay' });

    expect(cellCheckbox(/Ajouter des médias — Invité/).checked).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Valeurs par défaut' }));
    expect(cellCheckbox(/Ajouter des médias — Invité/).checked).toBe(false);
    expect(saveButton().disabled).toBe(false);

    fireEvent.click(saveButton());
    await waitFor(() => expect(puts).toHaveLength(1));
    // The default value is sent explicitly; the server now deletes the row
    // instead of storing an override equal to the default.
    expect(puts[0]).toEqual({
      cells: [{ surface: 'overlay', action: 'addMedia', role: 'guest', allowed: false }],
    });
  });

  it('keeps edits from every surface in a single payload', async () => {
    const puts = mockRightsApi(true);
    openRolesPage();
    await screen.findByRole('heading', { name: 'Overlay' });
    fireEvent.click(cellCheckbox(/Ajouter des médias — Invité/));

    fireEvent.click(screen.getByRole('button', { name: 'Extension' }));
    fireEvent.click(await screen.findByRole('checkbox', { name: /Appairer une extension — Invité/ }));

    fireEvent.click(saveButton());
    await waitFor(() => expect(puts).toHaveLength(1));
    expect(puts[0].cells).toEqual([
      { surface: 'overlay', action: 'addMedia', role: 'guest', allowed: true },
      { surface: 'extension', action: 'pair', role: 'guest', allowed: true },
    ]);
  });

  it('shows the empty state when the server exposes no surface', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        if (String(input) === '/admin/auth/session') {
          return response(session);
        }
        if (String(input) === '/admin/api/rights') {
          return response({ surfaces: [], discordAdminIsAdmin: true });
        }
        return response({ error: 'not_found' }, 404);
      }),
    );
    openRolesPage();
    expect(await screen.findByText(/Aucune surface de droits/)).toBeTruthy();
  });

  it('shows the error state and retries the load', async () => {
    let loads = 0;
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        if (String(input) === '/admin/auth/session') {
          return response(session);
        }
        if (String(input) === '/admin/api/rights') {
          loads += 1;
          if (loads === 1) {
            return response({ error: 'internal' }, 500);
          }
          return response(structuredClone(rightsFixture));
        }
        return response({ error: 'not_found' }, 404);
      }),
    );
    openRolesPage();

    expect(await screen.findByText('Chargement impossible')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Réessayer' }));
    expect(await screen.findByRole('table')).toBeTruthy();
    expect(loads).toBe(2);
  });
});
