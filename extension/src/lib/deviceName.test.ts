// Protège le nom d'appareil envoyé à l'appairage : le serveur remplace un
// appairage de même nom, donc ce nom doit rester stable pour une installation
// et différer d'une installation à l'autre.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  browserNameFromUserAgent,
  buildDeviceName,
  getDeviceName,
  getInstallId,
} from './deviceName';

const CHROME =
  'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36';
const EDGE = `${CHROME} Edg/158.0.0.0`;
const OPERA = `${CHROME} OPR/120.0.0.0`;
const FIREFOX = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:150.0) Gecko/20100101 Firefox/150.0';

const stubStorage = (initial: Record<string, unknown> = {}) => {
  const store: Record<string, unknown> = { ...initial };
  const local = {
    get: vi.fn((key: string) => Promise.resolve(key in store ? { [key]: store[key] } : {})),
    set: vi.fn((values: Record<string, unknown>) => {
      Object.assign(store, values);
      return Promise.resolve();
    }),
  };
  vi.stubGlobal('browser', { storage: { local } });
  return { store, local };
};

describe('nom du navigateur', () => {
  it('reconnaît chaque famille, Edge et Opera avant Chrome', () => {
    expect(browserNameFromUserAgent(CHROME)).toBe('Chrome');
    expect(browserNameFromUserAgent(EDGE)).toBe('Edge');
    expect(browserNameFromUserAgent(OPERA)).toBe('Opera');
    expect(browserNameFromUserAgent(FIREFOX)).toBe('Firefox');
  });

  it('retombe sur un nom neutre pour un agent inconnu ou vide', () => {
    expect(browserNameFromUserAgent('')).toBe('Navigateur');
    expect(browserNameFromUserAgent('curl/8.0')).toBe('Navigateur');
  });
});

describe('nom d’appareil', () => {
  beforeEach(() => {
    vi.unstubAllGlobals();
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('assemble préfixe, navigateur et identifiant d’installation', () => {
    expect(buildDeviceName(FIREFOX, 'a1b2c3')).toBe('Extension - Firefox - a1b2c3');
  });

  it('crée l’identifiant au premier appel puis le relit inchangé', async () => {
    const { store, local } = stubStorage();

    const first = await getInstallId();
    const second = await getInstallId();

    expect(first).toMatch(/^[0-9a-f]{6}$/);
    expect(second).toBe(first);
    expect(local.set).toHaveBeenCalledTimes(1);
    expect(Object.values(store)).toEqual([first]);
  });

  it('garde un identifiant déjà stocké', async () => {
    const { local } = stubStorage({ 'lce.install-id.v1': '0f9e8d' });

    expect(await getInstallId()).toBe('0f9e8d');
    expect(local.set).not.toHaveBeenCalled();
    expect(await getDeviceName(CHROME)).toBe('Extension - Chrome - 0f9e8d');
  });

  it('remplace une valeur stockée qui n’a pas la bonne forme', async () => {
    for (const broken of ['', 'A1B2C3', 'a1b2c', 'a1b2c3d', 'a1b2cz', 42, null]) {
      const { store } = stubStorage({ 'lce.install-id.v1': broken });

      const installId = await getInstallId();

      expect(installId).toMatch(/^[0-9a-f]{6}$/);
      expect(store['lce.install-id.v1']).toBe(installId);
    }
  });

  it('donne deux identifiants différents à deux installations', async () => {
    stubStorage();
    const first = await getInstallId();
    stubStorage();
    let second = await getInstallId();
    // 1 chance sur 16 millions d'égalité : un second tirage la rend négligeable.
    if (second === first) {
      stubStorage();
      second = await getInstallId();
    }
    expect(second).not.toBe(first);
  });
});
