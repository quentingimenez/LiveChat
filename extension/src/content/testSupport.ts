// Aide de test (non expédiée) : monte un content script de site dans un Window
// happy-dom isolé. Aucun comportement de production n'est défini ici.
import { Window } from 'happy-dom';
import { vi } from 'vitest';

export type Site = 'twitter' | 'youtube' | 'tiktok' | 'twitch';

export interface SiteFixture {
  win: Window;
  doc: Document;
  buttons: HTMLButtonElement[];
  onMessage: ReturnType<typeof vi.fn>;
  runtimeSend: ReturnType<typeof vi.fn>;
  dispose: () => void;
}

const SITE_SETUP: Record<Site, { url: string; html: string; marker: string }> = {
  twitter: {
    url: 'https://twitter.com/x/status/123',
    html: '<article data-testid="tweet"><div role="group"></div></article>',
    marker: '[data-lce-twitter-button]',
  },
  youtube: {
    url: 'https://www.youtube.com/shorts/abc',
    // Rail 2026 : chaque action native est un enfant direct de la rail, le son
    // fermant la marche. Le bouton LiveChat doit s'insérer avant lui.
    html: [
      '<reel-action-bar-view-model>',
      '<like-button-view-model><button aria-label="J’aime"></button></like-button-view-model>',
      '<button-view-model><button aria-label="Commenter"></button></button-view-model>',
      '<button-view-model><button aria-label="Partager"></button></button-view-model>',
      '<button-view-model><button aria-label="Remixer"></button></button-view-model>',
      '<pivot-button-view-model><button aria-label="Son"></button></pivot-button-view-model>',
      '</reel-action-bar-view-model>',
    ].join(''),
    marker: '[data-lce-youtube-button]',
  },
  tiktok: {
    url: 'https://www.tiktok.com/@u/video/123',
    html: '<div class="action-col" data-item-id="123456"><div data-e2e="browse-share-icon"></div><div data-e2e="browse-comment-icon"></div><div data-e2e="browse-like-icon"></div></div>',
    marker: '#lce-tiktok-inline-button',
  },
  twitch: {
    url: 'https://www.twitch.tv/somechannel',
    // Rangée d'icônes sous le lecteur (relevé de décembre 2026) : Partager puis
    // « Plus d'options ».
    html: '<div class="channel-actions"><button data-a-target="share-button"></button><button data-a-target="report-button-more-button"></button></div>',
    marker: 'button[data-lce-twitch-button]',
  },
};

/** Vue assouplie sur le Window happy-dom (types DOM incompatibles avec TS lib.dom). */
interface LooseWindow {
  setInterval: (fn: () => void, ms?: number) => number;
  setTimeout: (fn: () => void, ms?: number) => number;
  clearTimeout: (id: number) => void;
  requestAnimationFrame: (cb: () => void) => number;
  cancelAnimationFrame: (id: number) => void;
  MutationObserver: unknown;
  Element: { prototype: { getBoundingClientRect: () => DOMRect } };
  [key: string]: unknown;
}

interface LooseDocument {
  createElement: (tag: string, ...rest: unknown[]) => HTMLElement;
  querySelector: <T>(selector: string) => T | null;
}

/**
 * Importe un script de site, capture le bouton injecté et les écouteurs runtime.
 * `page` remplace l'adresse ou le HTML de départ du site, ou simule une
 * extension pas encore configurée (`hasSettings: false`) ou une réponse
 * d'autorisation quelconque du service worker (`authState`).
 * Les timers du Window délèguent aux timers globaux (donc à ceux de vi.useFakeTimers).
 */
export const loadSite = async (
  site: Site,
  page: { url?: string; html?: string; hasSettings?: boolean; authState?: unknown } = {},
): Promise<SiteFixture> => {
  vi.resetModules();
  const setup = { ...SITE_SETUP[site], ...page };
  const win = new Window({ url: setup.url });
  const w = win as unknown as LooseWindow;
  const doc = win.document as unknown as LooseDocument;
  win.document.body.innerHTML = setup.html;

  const rect = {
    x: 100, y: 100, left: 100, right: 130, top: 100, bottom: 300,
    width: 30, height: 200, toJSON: () => ({}),
  } as DOMRect;
  w.Element.prototype.getBoundingClientRect = () => rect;

  const buttons: HTMLButtonElement[] = [];
  const origCreate = win.document.createElement.bind(win.document) as LooseDocument['createElement'];
  doc.createElement = (tag: string, ...rest: unknown[]) => {
    const element = origCreate(tag, ...rest);
    if (tag.toLowerCase() === 'button') {
      buttons.push(element as HTMLButtonElement);
    }
    return element;
  };

  // Le scanner de fond est désactivé : le scan initial, synchrone, suffit.
  // Les callbacks enregistrés sont conservés pour les libérer en fin de test.
  const intervals: Array<() => void> = [];
  // Les rescans différés du scanner (budget de 150 ms) doivent être annulés au
  // démontage : sinon un timer d'une fixture peut scanner le DOM de la suivante.
  const timeouts = new Set<number>();
  const frames = new Set<number>();
  const rawRaf = (w.requestAnimationFrame as unknown as (cb: FrameRequestCallback) => number).bind(win);
  const rawCancelRaf = w.cancelAnimationFrame.bind(win);
  w.setInterval = (fn: () => void) => {
    intervals.push(fn);
    return intervals.length;
  };
  w.setTimeout = (fn: () => void, ms?: number) => {
    // Un navigateur rend un nombre, Node un objet : le code de production teste
    // `typeof id === 'number'` avant d'annuler une minuterie, donc le harnais
    // rend l'identifiant numérique, que `clearTimeout` de Node accepte aussi.
    const id = Number((globalThis.setTimeout as (f: () => void, t: number) => unknown)(fn, ms ?? 0));
    timeouts.add(id);
    return id;
  };
  w.clearTimeout = (id: number) => {
    timeouts.delete(id);
    (globalThis.clearTimeout as (t: number) => void)(id);
  };
  w.requestAnimationFrame = (callback: () => void) => {
    const id = rawRaf(callback as FrameRequestCallback) as unknown as number;
    frames.add(id);
    return id;
  };
  w.cancelAnimationFrame = (id: number) => {
    frames.delete(id);
    rawCancelRaf(id);
  };

  const onMessage = vi.fn();
  const runtimeSend = vi.fn(async (message: { type: string }) => {
    if (message.type === 'lce/get-auth-state') {
      return 'authState' in page ? page.authState : { ok: true, hasSettings: page.hasSettings ?? true };
    }
    if (message.type === 'lce/theme:get') {
      return { ok: true, preference: 'dark' };
    }
    return { ok: true, message: 'ok' };
  });

  vi.stubGlobal('window', win);
  vi.stubGlobal('document', win.document);
  vi.stubGlobal('Event', win.Event);
  vi.stubGlobal('MouseEvent', win.MouseEvent);
  vi.stubGlobal('KeyboardEvent', win.KeyboardEvent);
  vi.stubGlobal('MutationObserver', w.MutationObserver);
  for (const key of [
    'HTMLElement', 'HTMLDivElement', 'HTMLAnchorElement', 'HTMLVideoElement', 'Element',
  ] as const) {
    vi.stubGlobal(key, w[key]);
  }
  vi.stubGlobal('browser', {
    runtime: { sendMessage: runtimeSend, onMessage: { addListener: onMessage } },
  });

  const loaders: Record<Site, () => Promise<unknown>> = {
    twitter: () => import('./twitter'),
    youtube: () => import('./youtube'),
    tiktok: () => import('./tiktok'),
    twitch: () => import('./twitch'),
  };
  await loaders[site]();
  // Le scan initial passe par requestAnimationFrame puis par la vérification
  // asynchrone de l'autorisation : on attend quelques frames.
  for (let i = 0; i < 6; i += 1) {
    await new Promise<void>((resolve) => w.requestAnimationFrame(() => resolve()));
    for (let j = 0; j < 12; j += 1) {
      await Promise.resolve();
    }
  }
  const button = doc.querySelector<HTMLButtonElement>(setup.marker);
  if (button) {
    buttons.push(button);
  }

  return {
    win,
    doc: win.document as unknown as Document,
    buttons,
    onMessage,
    runtimeSend,
    dispose: () => {
      intervals.forEach((fn) => {
        try {
          fn();
        } catch {
          // Le DOM a déjà été démonté : le callback n'a plus rien à nettoyer.
        }
      });
      for (const id of timeouts) {
        (globalThis.clearTimeout as (t: number) => void)(id);
      }
      timeouts.clear();
      for (const id of frames) {
        rawCancelRaf(id);
      }
      frames.clear();
      vi.useRealTimers();
      vi.unstubAllGlobals();
      win.happyDOM.cancelAsync();
    },
  };
};

/** Événement marqué isTrusted : la page ne peut pas en fabriquer. */
export const trusted = (event: unknown): Event => {
  Object.defineProperty(event, 'isTrusted', { value: true, configurable: true });
  return event as Event;
};

/** PointerEvent synthétique (absent de happy-dom). */
export const pointer = (
  win: Window,
  type: string,
  coords: { x: number; y: number; pointerId?: number; pointerType?: string; button?: number },
): Event => {
  const event = new win.MouseEvent(type, {
    bubbles: true,
    cancelable: true,
    clientX: coords.x,
    clientY: coords.y,
    button: coords.button ?? 0,
  });
  Object.defineProperty(event, 'pointerId', { value: coords.pointerId ?? 1 });
  Object.defineProperty(event, 'pointerType', { value: coords.pointerType ?? 'mouse' });
  return trusted(event);
};

export const sites: Site[] = ['twitter', 'youtube', 'tiktok', 'twitch'];

export interface Box {
  left: number;
  top: number;
  width: number;
  height: number;
}

const toRect = ({ left, top, width, height }: Box): DOMRect =>
  ({
    x: left, y: top, left, top, width, height,
    right: left + width, bottom: top + height, toJSON: () => ({}),
  }) as DOMRect;

/**
 * Bouchon de géométrie par élément : happy-dom ne fait pas de mise en page, donc
 * chaque élément rend le rectangle qu'on lui a donné, et un rectangle vide sinon.
 */
export const installElementRects = (win: Window): ((element: Element, box: Box) => void) => {
  const rects = new WeakMap<object, DOMRect>();
  const empty = toRect({ left: 0, top: 0, width: 0, height: 0 });
  (win as unknown as LooseWindow).Element.prototype.getBoundingClientRect = function (this: object): DOMRect {
    return rects.get(this) ?? empty;
  };

  return (element, box) => {
    rects.set(element, toRect(box));
  };
};
