// Ce que ce fichier protège : les pages de LIVE de TikTok n'ont pas la colonne
// J'aime / Commentaire / Partage du fil, où le bouton LiveChat se pose
// d'habitude. Sur la page d'un LIVE (`/@compte/live`) il se range à côté du
// bouton Partager de l'en-tête ; sur la découverte (`/live`) il se pose sur la
// carte du LIVE mis en avant, dont le lien `/@compte/live` recouvre le lecteur
// sans l'envelopper. Dans les deux cas il envoie ce LIVE, jamais le dernier
// TikTok gardé par le service worker. DOM relevé sur tiktok.com en décembre 2026.
import { afterEach, describe, expect, it } from 'vitest';
import { clickAndWaitForSend, countDomMoves, sentQuick, waitForRescan, watchChildChanges } from './liveTestSupport';
import { loadSite, type SiteFixture } from './testSupport';

const fixtures: SiteFixture[] = [];

afterEach(() => {
  while (fixtures.length) {
    fixtures.pop()!.dispose();
  }
});

const BUTTON_SELECTOR = '#lce-tiktok-inline-button';
const SLOT_SELECTOR = '#lce-tiktok-inline-slot';

const ROOM_PAGE = [
  '<div data-e2e="live-header-container">',
  '<div class="header-row">',
  '<div role="link"><a href="/@jokyjokettv"><div data-e2e="room-header-anchor-avatar"></div></a>',
  '<button data-e2e="room-header-follow-btn"></button></div>',
  '<div class="share-wrapper"><div data-e2e="room-header-share-btn"></div></div>',
  '</div>',
  '</div>',
  '<div data-e2e="live-room-content"><video src="blob:https://www.tiktok.com/room"></video></div>',
  '<a href="/@someoneelse/live">autre LIVE suggéré</a>',
].join('');

const discoverPage = (link: string): string =>
  [
    '<div data-e2e="discover-list-live-card">',
    '<div><video src="blob:https://www.tiktok.com/discover"></video></div>',
    link,
    '<div data-e2e="play-icon"></div>',
    '</div>',
    '<a href="/@suggested/live">autre LIVE suggéré</a>',
  ].join('');

const load = async (url: string, html: string): Promise<SiteFixture> => {
  const fixture = await loadSite('tiktok', { url, html });
  fixtures.push(fixture);
  fixture.runtimeSend.mockImplementation(async (message: { type: string }) => {
    if (message.type === 'lce/get-auth-state') {
      return { ok: true, hasSettings: true };
    }
    if (message.type === 'lce/tiktok-get-captured-url') {
      return { ok: true, url: 'https://www.tiktok.com/@previous/video/7700000000000000001' };
    }
    return { ok: true, message: 'ok' };
  });
  return fixture;
};

describe('bouton TikTok sur la page d’un LIVE', () => {
  it('se range juste après le bouton Partager de l’en-tête et envoie ce LIVE', async () => {
    const fixture = await load('https://www.tiktok.com/@JokyJokeTTV/live?enter_method=live_cell', ROOM_PAGE);
    const slot = fixture.doc.querySelector(SLOT_SELECTOR);

    expect(slot?.previousElementSibling?.className).toBe('share-wrapper');
    expect(slot?.classList.contains('is-live-header')).toBe(true);
    expect(slot?.classList.contains('is-vertical')).toBe(false);

    await clickAndWaitForSend(fixture, BUTTON_SELECTOR);

    expect(sentQuick(fixture)).toEqual([{ url: 'https://www.tiktok.com/@jokyjokettv/live', source: 'tiktok' }]);
  });

  it('ne pose pas de bouton d’en-tête hors de l’adresse d’un LIVE', async () => {
    const fixture = await load('https://www.tiktok.com/@jokyjokettv', ROOM_PAGE);

    expect(fixture.doc.querySelector(SLOT_SELECTOR)).toBeNull();
  });

  it('retire le bouton quand l’en-tête du LIVE disparaît', async () => {
    const fixture = await load('https://www.tiktok.com/@jokyjokettv/live', ROOM_PAGE);
    expect(fixture.doc.querySelector(SLOT_SELECTOR)).not.toBeNull();

    fixture.doc.querySelector('[data-e2e="live-header-container"]')!.remove();
    await waitForRescan(fixture);

    expect(fixture.doc.querySelector(SLOT_SELECTOR)).toBeNull();
  });

  it('retire le bouton quand l’adresse n’est plus celle d’un LIVE, même si l’en-tête reste', async () => {
    const fixture = await load('https://www.tiktok.com/@jokyjokettv/live', ROOM_PAGE);

    fixture.win.happyDOM.setURL('https://www.tiktok.com/@jokyjokettv');
    fixture.doc.body.appendChild(fixture.doc.createElement('div'));
    await waitForRescan(fixture);

    expect(fixture.doc.querySelector(SLOT_SELECTOR)).toBeNull();
  });

  it('garde un seul bouton, sans y retoucher, quand la page change ailleurs', async () => {
    const fixture = await load('https://www.tiktok.com/@jokyjokettv/live', ROOM_PAGE);
    const watch = watchChildChanges(fixture, fixture.doc.querySelector('[data-e2e="live-header-container"]')!);

    fixture.doc.body.appendChild(fixture.doc.createElement('div'));
    const moves = countDomMoves(fixture);
    await waitForRescan(fixture);

    expect(moves()).toBe(0);
    expect(watch.stop()).toEqual([]);
    expect(fixture.doc.querySelectorAll('.lce-tiktok-slot')).toHaveLength(1);
    expect(fixture.doc.querySelectorAll(BUTTON_SELECTOR)).toHaveLength(1);
  });
});

describe('bouton TikTok sur la découverte des LIVE', () => {
  it('se pose sur la carte du LIVE mis en avant et envoie ce LIVE', async () => {
    const fixture = await load(
      'https://www.tiktok.com/live',
      discoverPage('<a class="cover-link" href="/@JokyJokeTTV/live"></a>'),
    );
    const slot = fixture.doc.querySelector(SLOT_SELECTOR);

    expect(slot?.parentElement?.getAttribute('data-e2e')).toBe('discover-list-live-card');
    expect(slot?.classList.contains('is-live-card')).toBe(true);

    await clickAndWaitForSend(fixture, BUTTON_SELECTOR);

    expect(sentQuick(fixture)).toEqual([{ url: 'https://www.tiktok.com/@jokyjokettv/live', source: 'tiktok' }]);
  });

  it('ne pose pas de bouton sur une carte sans lien de LIVE, même si la page en suggère d’autres', async () => {
    const fixture = await load('https://www.tiktok.com/live', discoverPage('<a href="/@jokyjokettv"></a>'));

    expect(fixture.doc.querySelector(SLOT_SELECTOR)).toBeNull();
  });
});

describe('bouton TikTok sur la découverte des LIVE — cas limites', () => {
  it('ignore le lien du profil et suit le lien du LIVE qui vient après', async () => {
    const fixture = await load(
      'https://www.tiktok.com/live',
      discoverPage('<a href="/@jokyjokettv"></a><a href="/@JokyJokeTTV/live"></a>'),
    );

    await clickAndWaitForSend(fixture, BUTTON_SELECTOR);

    expect(sentQuick(fixture)).toEqual([{ url: 'https://www.tiktok.com/@jokyjokettv/live', source: 'tiktok' }]);
  });

  it('retire le bouton quand la carte n’a plus de lecteur', async () => {
    const fixture = await load('https://www.tiktok.com/live', discoverPage('<a href="/@jokyjokettv/live"></a>'));
    expect(fixture.doc.querySelector(SLOT_SELECTOR)).not.toBeNull();

    fixture.doc.querySelector('video')!.remove();
    await waitForRescan(fixture);

    expect(fixture.doc.querySelector(SLOT_SELECTOR)).toBeNull();
  });

  it('garde un seul bouton, sans y retoucher, quand la page change ailleurs', async () => {
    const fixture = await load('https://www.tiktok.com/live', discoverPage('<a href="/@jokyjokettv/live"></a>'));
    const watch = watchChildChanges(fixture, fixture.doc.querySelector('[data-e2e="discover-list-live-card"]')!);

    fixture.doc.body.appendChild(fixture.doc.createElement('div'));
    const moves = countDomMoves(fixture);
    await waitForRescan(fixture);

    expect(moves()).toBe(0);
    expect(watch.stop()).toEqual([]);
    expect(fixture.doc.querySelectorAll('.lce-tiktok-slot')).toHaveLength(1);
  });
});

// Le slot ne porte qu'une disposition à la fois : celle de l'endroit où il est posé.
describe('disposition du bouton TikTok dans la colonne d’actions', () => {
  const ACTIONS = [
    '<div data-e2e="browse-share-icon"></div>',
    '<div data-e2e="browse-comment-icon"></div>',
    '<div data-e2e="browse-like-icon"></div>',
  ].join('');
  const layoutClasses = (fixture: SiteFixture): string[] =>
    Array.from(fixture.doc.querySelector(SLOT_SELECTOR)!.classList).filter((name) => name.startsWith('is-'));

  it('est verticale dans une colonne', async () => {
    const fixture = await load(
      'https://www.tiktok.com/@u/video/123',
      `<div class="action-col" data-item-id="123456" style="display:flex;flex-direction:column">${ACTIONS}</div>`,
    );

    expect(layoutClasses(fixture)).toEqual(['is-vertical']);
  });

  it('est horizontale dans une rangée', async () => {
    const fixture = await load(
      'https://www.tiktok.com/@u/video/123',
      `<div class="action-col" data-item-id="123456" style="display:flex;flex-direction:row">${ACTIONS}</div>`,
    );

    expect(layoutClasses(fixture)).toEqual(['is-horizontal']);
  });
});
