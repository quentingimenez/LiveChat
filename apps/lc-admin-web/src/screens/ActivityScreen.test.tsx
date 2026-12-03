import { fireEvent, render, screen, waitFor } from '@testing-library/preact';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { AuditEntry } from '../api/types';
import { AppContext, type AppContextValue } from '../context';
import { healthFixture, overviewFixture } from '../test-fixtures';
import { ActivityScreen, matchesAuditQuery } from './ActivityScreen';

const api = vi.hoisted(() => ({
  getAudit: vi.fn(),
}));

vi.mock('../api/client', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/client')>();
  return { ...actual, ...api };
});

const entry = (overrides: Partial<AuditEntry> = {}): AuditEntry => ({
  id: 1,
  at: '2026-11-15T11:58:00.000Z',
  actor: { method: 'secret', name: 'quentin' },
  action: 'Réglage modifié',
  method: 'PATCH',
  path: '/admin/api/runtime-settings',
  status: 200,
  guildId: '812345678901234567',
  clientIp: '127.0.0.1',
  ...overrides,
});

function renderJournal(liveAudit: AuditEntry[], routeQuery = '') {
  const value: AppContextValue = {
    session: {
      method: 'secret',
      user: { id: '1', name: 'Quentin', avatarUrl: null },
      expiresAt: '2026-11-22T12:00:00.000Z',
    },
    route: { name: 'activity', query: {} },
    overview: overviewFixture,
    overviewError: null,
    overviewLoading: false,
    refreshOverview: async () => {},
    health: healthFixture,
    healthUnavailable: false,
    liveAudit,
    liveIngestions: [],
    notify: vi.fn(),
    signOut: async () => {},
  };

  window.scrollTo = vi.fn();
  window.location.hash = `#/activity${routeQuery}`;
  render(
    <AppContext.Provider value={value}>
      <ActivityScreen />
    </AppContext.Provider>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  api.getAudit.mockResolvedValue({ items: [], nextBefore: null });
});

describe('matchesAuditQuery', () => {
  it('ne filtre rien sans requête', () => {
    expect(matchesAuditQuery(entry(), '')).toBe(true);
    expect(matchesAuditQuery(entry(), '   ')).toBe(true);
  });

  it('cherche dans l’action, la route, l’acteur et la méthode, sans casse', () => {
    expect(matchesAuditQuery(entry({ action: 'Overlay révoqué' }), 'RÉVOQUÉ')).toBe(true);
    expect(matchesAuditQuery(entry({ path: '/admin/api/overlay-clients/x/revoke' }), 'overlay-clients')).toBe(
      true,
    );
    expect(matchesAuditQuery(entry({ actor: { method: 'discord', name: 'Yanis' } }), 'yanis')).toBe(
      true,
    );
    expect(matchesAuditQuery(entry({ actor: { method: 'discord', name: null } }), 'DISCORD')).toBe(
      true,
    );
    expect(matchesAuditQuery(entry({ actor: { method: null, name: null } }), 'DISCORD')).toBe(false);
    expect(matchesAuditQuery(entry(), 'introuvable')).toBe(false);
  });

  it('compare l’identifiant de guilde tel quel, comme la requête serveur', () => {
    const item = entry({ guildId: '812345678901234567' });
    expect(matchesAuditQuery(item, '812345')).toBe(true);
    expect(matchesAuditQuery(item, 'ABCDEF')).toBe(false);
  });
});

describe('Journal — filtre des entrées live', () => {
  it('retire les entrées SSE qui ne correspondent pas à la recherche, même sans résultat API', async () => {
    renderJournal([
      entry({ id: 2, action: 'Overlay révoqué', path: '/admin/api/overlay-clients/x/revoke' }),
      entry({ id: 3, action: 'Réglage modifié', path: '/admin/api/runtime-settings' }),
    ]);

    expect(await screen.findByText('Overlay révoqué')).toBeTruthy();
    expect(screen.getByText('Réglage modifié')).toBeTruthy();

    fireEvent.input(screen.getByLabelText('Rechercher dans le journal'), {
      target: { value: 'révoqué' },
    });

    await waitFor(() => expect(screen.queryByText('Réglage modifié')).toBeNull(), {
      timeout: 2000,
    });
    expect(screen.getByText('Overlay révoqué')).toBeTruthy();
  });

  it('affiche l’état vide quand aucune entrée live ne correspond', async () => {
    renderJournal([entry({ id: 2, action: 'Overlay révoqué' })]);

    fireEvent.input(screen.getByLabelText('Rechercher dans le journal'), {
      target: { value: 'introuvable' },
    });

    expect(
      await screen.findByText('Aucune entrée ne correspond à cette recherche.', undefined, {
        timeout: 2000,
      }),
    ).toBeTruthy();
  });
});
