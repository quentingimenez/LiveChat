// Ce qui rend une capture reproductible d'une machine à l'autre :
//
// - l'heure : Date.now() est figé (les dates relatives « il y a 2 h » et les
//   données du mock, calculées depuis maintenant, ne bougent plus) ;
// - les polices : les familles Windows des feuilles de style (Segoe UI,
//   Cascadia Mono, Consolas, Segoe UI Emoji) pointent vers des polices
//   installées par `playwright install --with-deps` (Liberation, Noto Color
//   Emoji), au lieu de la police « sans-serif » que fontconfig choisirait ;
// - le chargement : la capture attend que les squelettes et les zones
//   `aria-busy` aient disparu et que les polices soient prêtes.
//
// Les animations et le curseur sont coupés par la config (toHaveScreenshot).

import { expect, type Page } from '@playwright/test';

/** Midi à Paris, le jour des fixtures de la console (src/test-fixtures.ts). */
export const FROZEN_TIME = new Date('2026-11-15T12:00:00.000Z');

const SANS = ['Segoe UI Variable Text', 'Segoe UI Variable Display', 'Segoe UI', '-apple-system'];
const MONO = ['Cascadia Mono', 'Cascadia Code', 'Consolas', 'SFMono-Regular', 'Menlo'];
const EMOJI = ['Segoe UI Emoji', 'Apple Color Emoji'];

function aliases(families: string[], regular: string, bold: string): string {
  return families
    .map(
      (family) =>
        `@font-face{font-family:'${family}';src:local('${regular}');font-weight:100 549;}` +
        `@font-face{font-family:'${family}';src:local('${bold}');font-weight:550 900;}`,
    )
    .join('\n');
}

export const STABLE_FONTS_CSS = [
  aliases(SANS, 'Liberation Sans', 'Liberation Sans Bold'),
  aliases(MONO, 'Liberation Mono', 'Liberation Mono Bold'),
  aliases(EMOJI, 'Noto Color Emoji', 'Noto Color Emoji'),
].join('\n');

/** À appeler avant `page.goto` : heure figée et polices épinglées dès le premier rendu. */
export async function stabilize(page: Page): Promise<void> {
  await page.clock.setFixedTime(FROZEN_TIME);
  await page.addInitScript((css) => {
    const install = () => {
      const style = document.createElement('style');
      style.dataset.visualStable = '';
      style.textContent = css;
      document.head.append(style);
    };
    if (document.head) {
      install();
    } else {
      document.addEventListener('DOMContentLoaded', install, { once: true });
    }
  }, STABLE_FONTS_CSS);
}

/**
 * Attend une vue posée : plus de squelette ni de zone `aria-busy`, polices
 * chargées. Échoue tout de suite si une police épinglée manque sur la machine,
 * plutôt que de comparer un rendu de repli.
 */
export async function settle(page: Page): Promise<void> {
  await expect(page.locator('[aria-busy="true"], .is-skeleton')).toHaveCount(0);
  const missing = await page.evaluate(async () => {
    await document.fonts.ready;
    const wanted = ['16px "Segoe UI"', 'bold 16px "Segoe UI"', '16px "Cascadia Mono"'];
    const results = await Promise.all(
      wanted.map((font) => document.fonts.load(font).then((faces) => faces.length > 0, () => false)),
    );
    return wanted.filter((_, index) => !results[index]);
  });
  expect(missing, `polices Liberation absentes (playwright install --with-deps) : ${missing.join(', ')}`).toEqual([]);
}
