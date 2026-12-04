// Ce que ce fichier protège : une fenêtre affichée par-dessus toute la page (la
// modale de composition LiveChat, la fenêtre de connexion TikTok) recouvre les
// icônes d'action sans que la vidéo ait changé. Au scan suivant, le bouton
// LiveChat doit rester dans sa colonne : s'il était retiré, il ne reviendrait
// qu'à la prochaine mutation de la page, et l'état affiché après un envoi
// serait écrit sur un bouton détaché.
import { afterEach, describe, expect, it } from 'vitest';
import { loadSite, type SiteFixture } from './testSupport';

const fixtures: SiteFixture[] = [];

afterEach(() => {
  while (fixtures.length) {
    fixtures.pop()!.dispose();
  }
});

const BUTTON_SELECTOR = '#lce-tiktok-inline-button';
const COLUMN_SELECTOR = '.action-col';

const frames = async (fixture: SiteFixture, count: number): Promise<void> => {
  for (let index = 0; index < count; index += 1) {
    await new Promise<void>((resolve) => fixture.win.requestAnimationFrame(() => resolve()));
    for (let microtask = 0; microtask < 12; microtask += 1) {
      await Promise.resolve();
    }
  }
};

const wait = async (ms: number): Promise<void> => {
  await new Promise<void>((resolve) => {
    setTimeout(resolve, ms);
  });
};

describe('bouton TikTok sous une fenêtre plein écran', () => {
  it('reste dans la colonne d’actions quand tout est recouvert au scan suivant', async () => {
    const fixture = await loadSite('tiktok');
    fixtures.push(fixture);
    const button = fixture.doc.querySelector<HTMLButtonElement>(BUTTON_SELECTOR);
    const column = fixture.doc.querySelector<HTMLElement>(COLUMN_SELECTOR);

    expect(button).not.toBeNull();
    expect(column?.contains(button)).toBe(true);

    const overlay = fixture.doc.createElement('div');
    let hitTests = 0;
    (fixture.doc as unknown as { elementFromPoint: (x: number, y: number) => Element }).elementFromPoint = () => {
      hitTests += 1;
      return overlay;
    };
    // L'ajout de l'overlay est la mutation qui déclenche le scan ; son budget
    // laisse au plus 150 ms avant la frame de scan.
    fixture.doc.body.appendChild(overlay);
    await wait(300);
    await frames(fixture, 4);

    expect(hitTests, 'le scan n’a pas interrogé elementFromPoint').toBeGreaterThan(0);
    expect(fixture.doc.querySelector(BUTTON_SELECTOR)).toBe(button);
    expect(column?.contains(button)).toBe(true);
  });

  it('ne déplace pas le bouton vers une autre colonne recouverte de même score', async () => {
    const fixture = await loadSite('tiktok');
    fixtures.push(fixture);
    const button = fixture.doc.querySelector<HTMLButtonElement>(BUTTON_SELECTOR);
    const column = fixture.doc.querySelector<HTMLElement>(COLUMN_SELECTOR);

    expect(column?.contains(button)).toBe(true);

    // Autre colonne, aux mêmes icônes, placée avant dans le DOM : à score égal
    // (la fixture donne le même rectangle à tout), elle est visitée la première
    // et l'emporterait sans le conteneur courant.
    const other = fixture.doc.createElement('div');
    for (const e2e of ['browse-share-icon', 'browse-comment-icon', 'browse-like-icon']) {
      other.appendChild(fixture.doc.createElement('div')).setAttribute('data-e2e', e2e);
    }
    const overlay = fixture.doc.createElement('div');
    (fixture.doc as unknown as { elementFromPoint: (x: number, y: number) => Element }).elementFromPoint = () => overlay;
    column!.before(other);
    fixture.doc.body.appendChild(overlay);
    await wait(300);
    await frames(fixture, 4);

    expect(fixture.doc.querySelector(BUTTON_SELECTOR)).toBe(button);
    expect(other.contains(button), 'le bouton a changé de colonne').toBe(false);
    expect(column?.contains(button)).toBe(true);
  });
});
