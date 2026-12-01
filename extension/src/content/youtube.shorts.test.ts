// Ce que ce fichier protège : sur les pages Shorts, le bouton LiveChat doit être
// un frère des actions natives de la rail (REEL-ACTION-BAR-VIEW-MODEL), inséré
// avant la pastille du son. C'est la page qui le positionne et le fait défiler
// avec la vidéo ; l'ancien bouton flottant, posé sur le body avec des
// coordonnées calculées, ne suivait pas le scroll et se décalait
// horizontalement. La rail étant reconstruite à chaque short, le bouton doit y
// être replacé au scan suivant, sans doublon.
import { afterEach, describe, expect, it } from 'vitest';
import { loadSite, type SiteFixture } from './testSupport';

const fixtures: SiteFixture[] = [];

afterEach(() => {
  while (fixtures.length) {
    fixtures.pop()!.dispose();
  }
});

const RAIL_SELECTOR = 'reel-action-bar-view-model';
const SLOT_SELECTOR = '.lce-youtube-shorts-slot';
const BUTTON_SELECTOR = 'button[data-lce-youtube-button]';
const PIVOT_LOCAL_NAME = 'pivot-button-view-model';

const load = async (): Promise<SiteFixture> => {
  const fixture = await loadSite('youtube');
  fixtures.push(fixture);
  return fixture;
};

const railOf = (fixture: SiteFixture): HTMLElement => {
  const element = fixture.doc.querySelector<HTMLElement>(RAIL_SELECTOR);
  expect(element).not.toBeNull();
  return element as HTMLElement;
};

const slotOf = (fixture: SiteFixture): HTMLElement => {
  const element = fixture.doc.querySelector<HTMLElement>(SLOT_SELECTOR);
  expect(element).not.toBeNull();
  return element as HTMLElement;
};

// Rail reconstruite par YouTube en passant au short suivant : mêmes enfants,
// sans le bouton LiveChat.
const replacementRailMarkup = (): string =>
  [
    '<like-button-view-model><button aria-label="J’aime"></button></like-button-view-model>',
    '<button-view-model><button aria-label="Commenter"></button></button-view-model>',
    '<button-view-model><button aria-label="Partager"></button></button-view-model>',
    '<button-view-model><button aria-label="Remixer"></button></button-view-model>',
    '<pivot-button-view-model><button aria-label="Son"></button></pivot-button-view-model>',
  ].join('');

const frames = async (fixture: SiteFixture, count: number): Promise<void> => {
  for (let index = 0; index < count; index += 1) {
    await new Promise<void>((resolve) => fixture.win.requestAnimationFrame(() => resolve()));
    for (let microtask = 0; microtask < 8; microtask += 1) {
      await Promise.resolve();
    }
  }
};

const wait = async (ms: number): Promise<void> => {
  await new Promise<void>((resolve) => {
    setTimeout(resolve, ms);
  });
};

describe('injection du bouton sur YouTube Shorts', () => {
  it('insère le bouton dans la rail, avant la pastille du son', async () => {
    const fixture = await load();
    const railElement = railOf(fixture);
    const button = fixture.doc.querySelector<HTMLButtonElement>(BUTTON_SELECTOR);

    expect(button).not.toBeNull();
    expect(button!.parentElement?.classList.contains('lce-youtube-shorts-slot')).toBe(true);
    expect(button!.classList.contains('lce-button-youtube-shorts-floating')).toBe(false);

    const slotElement = slotOf(fixture);
    expect(slotElement.parentElement).toBe(railElement);
    expect(slotElement.nextElementSibling?.localName).toBe(PIVOT_LOCAL_NAME);
    expect(fixture.doc.getElementById('lce-youtube-shorts-floating-button')).toBeNull();
  });

  it('laisse les actions natives avant le bouton et ne crée qu’un seul slot', async () => {
    const fixture = await load();
    const railElement = railOf(fixture);
    const children = Array.from(railElement.children);
    const slotIndex = children.indexOf(slotOf(fixture));
    const pivotIndex = children.findIndex((child) => child.localName === PIVOT_LOCAL_NAME);

    expect(slotIndex).toBeGreaterThan(0);
    expect(children.slice(0, slotIndex).every((child) => !child.classList.contains('lce-youtube-shorts-slot'))).toBe(
      true,
    );
    expect(pivotIndex).toBe(slotIndex + 1);
    expect(railElement.querySelectorAll(SLOT_SELECTOR)).toHaveLength(1);
    expect(fixture.doc.querySelectorAll(BUTTON_SELECTOR)).toHaveLength(1);
  });

  it('replace le même bouton quand YouTube reconstruit la rail', async () => {
    const fixture = await load();
    const previousButton = fixture.doc.querySelector<HTMLButtonElement>(BUTTON_SELECTOR);
    const previousRail = railOf(fixture);
    const replacement = fixture.doc.createElement(RAIL_SELECTOR);
    replacement.innerHTML = replacementRailMarkup();

    previousRail.replaceWith(replacement);
    // Le rescan part comme sur un changement de mise en page ; son budget
    // laisse au plus 150 ms avant la frame de scan.
    fixture.win.dispatchEvent(new fixture.win.Event('resize'));
    await wait(300);
    await frames(fixture, 4);

    const slots = fixture.doc.querySelectorAll(SLOT_SELECTOR);
    expect(slots).toHaveLength(1);
    expect(slots[0].parentElement).toBe(replacement);
    expect(slots[0].nextElementSibling?.localName).toBe(PIVOT_LOCAL_NAME);
    expect(fixture.doc.querySelector(BUTTON_SELECTOR)).toBe(previousButton);
    expect(fixture.doc.getElementById('lce-youtube-shorts-floating-button')).toBeNull();
  });
});
