// Ce que ce fichier protège : un direct YouTube se regarde à plusieurs adresses
// qui affichent toutes la page de lecture — `/@chaîne/live`, `/live/<id>`,
// `/c/…/live`, `/user/…/live` — sans `v=` dans l'adresse. Le bouton LiveChat doit
// y être posé comme sur `watch?v=` et envoyer une adresse que le serveur
// reconnaît. (Relevé de décembre 2026 : YouTube ne redirige pas ces adresses.)
import { afterEach, describe, expect, it } from 'vitest';
import { clickAndWaitForSend, sentQuick } from './liveTestSupport';
import { loadSite, type SiteFixture } from './testSupport';

const fixtures: SiteFixture[] = [];

afterEach(() => {
  while (fixtures.length) {
    fixtures.pop()!.dispose();
  }
});

const BUTTON_SELECTOR = 'button[data-lce-youtube-button]';
const WATCH_PAGE =
  '<ytd-watch-metadata><div id="actions"><div id="top-level-buttons-computed"><button aria-label="Partager"></button></div></div></ytd-watch-metadata>';

const load = async (url: string): Promise<SiteFixture> => {
  const fixture = await loadSite('youtube', { url, html: WATCH_PAGE });
  fixtures.push(fixture);
  return fixture;
};

describe('bouton YouTube sur les pages de direct', () => {
  it.each([
    ['https://www.youtube.com/@LofiGirl/live', 'https://www.youtube.com/@LofiGirl/live'],
    ['https://www.youtube.com/live/4t4AQ15yj1M?si=abc', 'https://www.youtube.com/watch?v=4t4AQ15yj1M'],
    ['https://www.youtube.com/c/LofiGirl/live', 'https://www.youtube.com/c/LofiGirl/live'],
    ['https://www.youtube.com/watch?v=4t4AQ15yj1M', 'https://www.youtube.com/watch?v=4t4AQ15yj1M'],
  ])('pose le bouton sur %s et envoie ce direct', async (pageUrl, sentUrl) => {
    const fixture = await load(pageUrl);
    const button = fixture.doc.querySelector(BUTTON_SELECTOR);

    expect(button?.closest('#top-level-buttons-computed'), 'bouton hors de la barre d’actions').not.toBeNull();

    await clickAndWaitForSend(fixture, BUTTON_SELECTOR);

    expect(sentQuick(fixture)).toEqual([{ url: sentUrl, source: 'youtube' }]);
  });

  it('ne pose aucun bouton sur une page de chaîne qui n’est pas son direct', async () => {
    const fixture = await load('https://www.youtube.com/@LofiGirl/videos');

    expect(fixture.doc.querySelector(BUTTON_SELECTOR)).toBeNull();
  });
});
