// Ce que ce fichier protège : le service worker est le dernier filtre avant
// l'API. Un envoi rapide venu d'un bouton injecté doit y passer pour toute cible
// que son site a le droit d'envoyer — vidéos comme directs — et être refusé
// sinon. Le service worker refusait les LIVE TikTok (« ouvre une URL /video ou
// /photo ») alors que le bouton les lui envoyait.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { MESSAGE_TYPES } from '../lib/messages';

const sendToIngest = vi.fn();

vi.mock('../lib/ingestClient', async (importOriginal) => ({
  ...((await importOriginal()) as object),
  sendToIngest,
}));

type Handler = (message: unknown, sender: unknown, sendResponse: (response: unknown) => void) => void;
let runtimeMessageHandler: Handler | null = null;

const installBrowserStub = (): void => {
  const listener = () => undefined;
  runtimeMessageHandler = null;
  vi.stubGlobal('browser', {
    runtime: {
      onInstalled: { addListener: listener },
      onStartup: { addListener: listener },
      onMessage: {
        addListener: (handler: Handler) => {
          runtimeMessageHandler = handler;
        },
      },
    },
    webRequest: { onCompleted: { addListener: listener }, onBeforeRedirect: { addListener: listener } },
    tabs: { onRemoved: { addListener: listener }, query: vi.fn().mockResolvedValue([]), sendMessage: vi.fn() },
    contextMenus: { onClicked: { addListener: listener }, create: vi.fn() },
    action: { openPopup: vi.fn() },
    storage: {
      onChanged: { addListener: listener },
      local: { get: vi.fn().mockResolvedValue({}), setAccessLevel: vi.fn().mockResolvedValue(undefined) },
      session: {
        get: vi.fn().mockResolvedValue({}),
        set: vi.fn().mockResolvedValue(undefined),
        remove: vi.fn().mockResolvedValue(undefined),
      },
    },
  });
};

const send = async (message: Record<string, unknown>): Promise<{ ok: boolean; message: string }> => {
  await import('./index');
  return new Promise((resolve) => {
    runtimeMessageHandler!(message, {}, resolve as (response: unknown) => void);
  });
};

describe.each([
  [MESSAGE_TYPES.SEND_QUICK, 'quick'],
  [MESSAGE_TYPES.SEND_COMPOSE, 'compose'],
] as const)('envoi %s depuis un bouton injecté', (type, mode) => {
  beforeEach(() => {
    vi.resetModules();
    sendToIngest.mockReset().mockResolvedValue({ ok: true, jobId: 'job-1', message: 'Envoyé' });
    installBrowserStub();
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it.each([
    ['tiktok', 'https://www.tiktok.com/@DeadUnstable/live', 'https://www.tiktok.com/@deadunstable/live'],
    [
      'tiktok',
      'https://www.tiktok.com/@u/video/7591173294007651598?lang=fr',
      'https://www.tiktok.com/@u/video/7591173294007651598',
    ],
    ['youtube', 'https://www.youtube.com/@LofiGirl/live', 'https://www.youtube.com/@LofiGirl/live'],
    ['youtube', 'https://www.youtube.com/live/4t4AQ15yj1M', 'https://www.youtube.com/watch?v=4t4AQ15yj1M'],
    ['twitch', 'https://www.twitch.tv/Idreau_', 'https://www.twitch.tv/idreau_'],
  ])('transmet à l’API la cible %s %s', async (source, url, sentUrl) => {
    const response = await send({ type, url, source });

    expect(response).toMatchObject({ ok: true, message: 'Envoyé' });
    expect(sendToIngest).toHaveBeenCalledTimes(1);
    expect(sendToIngest.mock.calls[0][0]).toMatchObject({ mode, url: sentUrl });
  });

  it.each([
    ['tiktok', 'https://www.tiktok.com/@deadunstable'],
    ['tiktok', 'https://www.twitch.tv/idreau_'],
    ['youtube', 'https://www.youtube.com/@LofiGirl/videos'],
    ['twitch', 'https://www.twitch.tv/directory'],
    ['twitch', 'https://www.twitch.tv/idreau_/videos'],
  ])('refuse sans appeler l’API la cible %s %s', async (source, url) => {
    const response = await send({ type, url, source });

    expect(response.ok).toBe(false);
    expect(sendToIngest).not.toHaveBeenCalled();
  });
});
