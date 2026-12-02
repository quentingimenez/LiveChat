import { fireEvent, render, screen, waitFor } from '@testing-library/preact';
import { afterEach, describe, expect, it, vi } from 'vitest';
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

function mockRightsApi(discordAdminIsAdmin: boolean) {
  const puts: PutBody[] = [];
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
          ...rightsFixture,
          discordAdminIsAdmin: body.discordAdminIsAdmin ?? discordAdminIsAdmin,
        });
      }
      if (url === '/admin/api/rights') {
        return response({ ...rightsFixture, discordAdminIsAdmin });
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
