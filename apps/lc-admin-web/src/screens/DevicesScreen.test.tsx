import { act, fireEvent, render, screen, waitFor } from '@testing-library/preact';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { GuildDetail } from '../api/types';
import { guildDetailFixture, guildFixture, rightsFixture } from '../test-fixtures';
import { DeviceDialog } from './DevicesScreen';

const api = vi.hoisted(() => ({
  getGuild: vi.fn(),
  getRights: vi.fn(),
  updateOverlayClient: vi.fn(),
  updateOverlayGuildSettings: vi.fn(),
}));

vi.mock('../api/client', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/client')>();
  return { ...actual, ...api };
});

const client = guildFixture.overlays.clients[0];

/** Guild detail as the server returns it: volume is a 0..1 fraction. */
function detailWith({ label = client.label, volume = 1 }: { label?: string; volume?: number } = {}) {
  return {
    ...guildDetailFixture,
    overlays: {
      ...guildDetailFixture.overlays,
      clients: guildDetailFixture.overlays.clients.map((item) =>
        item.id === client.id
          ? {
              ...item,
              label,
              guildSettings: { volume, mediaMuted: false, paused: false },
            }
          : item,
      ),
    },
  } satisfies GuildDetail;
}

function renderDialog() {
  render(
    <DeviceDialog
      guild={guildFixture}
      client={client}
      onClose={vi.fn()}
      onSaved={vi.fn()}
      onRevoke={vi.fn()}
      notify={vi.fn()}
    />,
  );
}

function slider(): HTMLInputElement {
  return screen.getByLabelText('Volume de la guilde') as HTMLInputElement;
}

beforeEach(() => {
  vi.clearAllMocks();
  api.getRights.mockResolvedValue(rightsFixture);
  api.updateOverlayClient.mockResolvedValue({});
  api.updateOverlayGuildSettings.mockResolvedValue({ delivered: true });
});

describe('DeviceDialog — volume de la guilde', () => {
  it('affiche la fraction 0,4 du serveur comme 40 %', async () => {
    api.getGuild.mockResolvedValue(detailWith({ volume: 0.4 }));
    renderDialog();

    await waitFor(() => expect(slider().value).toBe('40'));
    expect(screen.getByText('40 %')).toBeTruthy();
  });

  it('envoie 0,4 quand l’utilisateur règle le volume sur 40 %', async () => {
    api.getGuild.mockResolvedValue(detailWith({ volume: 0.4 }));
    renderDialog();
    await waitFor(() => expect(slider().value).toBe('40'));

    fireEvent.input(slider(), { target: { value: '40' } });
    fireEvent.click(screen.getByRole('button', { name: 'Enregistrer' }));

    await waitFor(() => expect(api.updateOverlayGuildSettings).toHaveBeenCalledTimes(1));
    expect(api.updateOverlayGuildSettings).toHaveBeenCalledWith(client.id, {
      volume: 0.4,
      mediaMuted: false,
      paused: false,
    });
  });

  it.each([
    { percent: 0, fraction: 0 },
    { percent: 100, fraction: 1 },
  ])('envoie $fraction quand l’utilisateur règle le volume sur $percent %', async ({
    percent,
    fraction,
  }) => {
    api.getGuild.mockResolvedValue(detailWith({ volume: 0.5 }));
    renderDialog();
    await waitFor(() => expect(slider().value).toBe('50'));

    fireEvent.input(slider(), { target: { value: String(percent) } });
    fireEvent.click(screen.getByRole('button', { name: 'Enregistrer' }));

    await waitFor(() => expect(api.updateOverlayGuildSettings).toHaveBeenCalledTimes(1));
    expect(api.updateOverlayGuildSettings).toHaveBeenCalledWith(client.id, {
      volume: fraction,
      mediaMuted: false,
      paused: false,
    });
  });
});

describe('DeviceDialog — hydratation du détail de la guilde', () => {
  it('ne remplace pas un libellé déjà saisi quand le détail arrive ensuite', async () => {
    let resolveDetail!: (value: GuildDetail) => void;
    api.getGuild.mockReturnValue(
      new Promise<GuildDetail>((resolve) => {
        resolveDetail = resolve;
      }),
    );
    renderDialog();

    const input = screen.getByLabelText('Nom de l’appareil') as HTMLInputElement;
    fireEvent.input(input, { target: { value: 'Nom saisi' } });

    await act(async () => {
      resolveDetail(detailWith({ label: 'Nom du serveur', volume: 0.4 }));
    });

    // The rest of the detail still arrives and hydrates the form.
    expect(await screen.findByText(/Les réglages « Guilde »/)).toBeTruthy();
    expect(input.value).toBe('Nom saisi');
  });

  it('hydrate le libellé et le volume quand l’utilisateur n’a rien saisi', async () => {
    api.getGuild.mockResolvedValue(detailWith({ label: 'Nom du serveur', volume: 0.4 }));
    renderDialog();

    const input = screen.getByLabelText('Nom de l’appareil') as HTMLInputElement;
    await waitFor(() => expect(input.value).toBe('Nom du serveur'));
    await waitFor(() => expect(slider().value).toBe('40'));
    expect(screen.getByText('40 %')).toBeTruthy();
  });
});
