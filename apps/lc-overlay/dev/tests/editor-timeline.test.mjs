// Éditeur de média — champs de découpe et timeline.
//
// Ce que ce fichier protège :
//  - les champs début/fin de « Découper » étaient des inputs de 96 px posés
//    dans une `.row` : ils ne prenaient pas la largeur de la section,
//    contrairement aux boutons « Début ici » / « Fin ici » ;
//  - les couleurs de la timeline de montage sont des tokens `--tl-*` que les
//    deux thèmes déclarent (sans quoi la piste resterait sombre en thème
//    clair), lisibles sur le fond, et aucun n'est déclaré sans être lu (la
//    frise canvas supprimée en laissait six) ;
//  - le pied de l'éditeur audio/vidéo est construit une seule fois, avec la
//    timeline de montage : l'ancienne frise canvas était construite puis
//    remplacée aussitôt, donc jamais affichée.
//
// Les valeurs ne sont pas recopiées : le test lit les feuilles de style et la
// source de l'éditeur, et vérifie les invariants (grille pleine largeur,
// tokens déclarés et lus, contraste des traits, un seul pied).

import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import test from 'node:test';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');
const readAll = (dir, extension) =>
  readdirSync(new URL(`../../web/app/${dir}/`, import.meta.url))
    .filter((name) => name.endsWith(extension))
    .map((name) => read(`${dir}/${name}`))
    .join('\n');

const av = read('views/editor/av.js');
const editor = read('styles/editor.css');
const montage = read('styles/montage.css');
const base = read('styles/base.css');
const themeLight = read('styles/theme-light.css');
// Every stylesheet and every editor view: where a token can be read.
const allStyles = readAll('styles', '.css');
const editorViews = readAll('views/editor', '.js');

// Declarations of the rule whose selector is exactly `selector`.
function ruleOf(css, selector) {
  const rule = /([^{}]+)\{([^{}]*)\}/g;
  let match;
  while ((match = rule.exec(css)) !== null) {
    if (match[1].replace(/\/\*[\s\S]*?\*\//g, '').trim() === selector) {
      return match[2];
    }
  }
  return null;
}

function tokensOf(css, selector) {
  const rule = ruleOf(css, selector);
  assert.ok(rule, `règle ${selector} introuvable`);
  const tokens = new Map();
  for (const match of rule.matchAll(/(--[a-z0-9-]+)\s*:\s*([^;]+);/g)) {
    tokens.set(match[1], match[2].trim());
  }
  return tokens;
}

function channel(value) {
  const c = value / 255;
  return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
}

function luminance(hex) {
  const value = String(hex).trim().replace('#', '');
  assert.match(value, /^[0-9a-f]{6}$/i, `couleur attendue en #rrggbb : ${hex}`);
  const channels = [0, 2, 4].map((offset) => channel(parseInt(value.slice(offset, offset + 2), 16)));
  return 0.2126 * channels[0] + 0.7152 * channels[1] + 0.0722 * channels[2];
}

function contrast(foreground, background) {
  const one = luminance(foreground);
  const two = luminance(background);
  return (Math.max(one, two) + 0.05) / (Math.min(one, two) + 0.05);
}

const darkTokens = tokensOf(base, ':root');
const lightOverrides = tokensOf(themeLight, ":root[data-theme='light']");
const lightTokens = new Map([...darkTokens, ...lightOverrides]);

const isTimelineToken = (token) => token.startsWith('--tl-');
// The timeline tokens the stylesheets read through `var(...)`.
const usedTokens = new Set([...allStyles.matchAll(/var\((--tl-[a-z0-9-]+)\)/g)].map((match) => match[1]));

test('les champs de découpe occupent la largeur de la section', () => {
  const times = ruleOf(editor, '.editor-times');
  assert.ok(times, 'editor.css doit définir .editor-times');
  assert.match(times, /display:\s*grid/);
  assert.match(
    times,
    /grid-template-columns:\s*minmax\(0,\s*1fr\)\s+auto\s+minmax\(0,\s*1fr\)/,
    'les deux champs doivent occuper les deux colonnes, la flèche au milieu',
  );

  const field = ruleOf(editor, '.field.tl-time');
  assert.ok(field, 'editor.css doit définir .field.tl-time');
  assert.match(field, /width:\s*100%/, 'le champ doit remplir sa colonne');
  assert.match(field, /text-align:\s*center/, 'le temps doit rester centré dans le champ');

  assert.match(av, /class: 'editor-times'/);
  assert.match(av, /class: 'editor-times-arrow', 'aria-hidden': 'true'/);
  assert.match(av, /class: 'field tl-time'/);
  assert.doesNotMatch(
    av,
    /class: 'row' \}, startField/,
    'les champs ne doivent plus être posés dans une .row de largeur libre',
  );
});

test('le thème clair redéfinit toutes les couleurs lues de la timeline', () => {
  assert.match(ruleOf(montage, '.montage-tl-body'), /background:\s*var\(--tl-bg\)/);
  assert.ok(usedTokens.size > 0, 'les feuilles de style doivent lire des tokens --tl-*');
  for (const token of usedTokens) {
    assert.ok(darkTokens.has(token), `base.css doit déclarer ${token}`);
    assert.ok(lightOverrides.has(token), `theme-light.css doit surcharger ${token}`);
    assert.notEqual(lightOverrides.get(token), darkTokens.get(token), `${token} doit changer avec le thème`);
  }
});

test('aucun token de timeline n’est déclaré sans être lu', () => {
  const declared = [...darkTokens.keys(), ...lightOverrides.keys()].filter(isTimelineToken);
  assert.ok(declared.length > 0, 'base.css doit déclarer les tokens --tl-*');
  for (const token of new Set(declared)) {
    const readByStyles = usedTokens.has(token);
    const readByViews = editorViews.includes(`'${token}'`);
    assert.ok(readByStyles || readByViews, `${token} est déclaré mais rien ne le lit`);
    assert.ok(darkTokens.has(token), `${token} est surchargé en thème clair sans valeur de base`);
  }
});

// Traits dessinés sur le fond des pistes : 3:1 (WCAG 1.4.11).
const TL_PAIRS = [['--tl-edge', '--tl-bg', 'contour des clips sur la piste']];

for (const [name, tokens] of [
  ['sombre', darkTokens],
  ['clair', lightTokens],
]) {
  test(`timeline : les traits restent lisibles sur le fond (${name})`, () => {
    for (const [foreground, background, purpose] of TL_PAIRS) {
      assert.ok(usedTokens.has(foreground), `${foreground} doit être lu par une feuille de style`);
      const ratio = contrast(tokens.get(foreground), tokens.get(background));
      assert.ok(
        ratio >= 3,
        `${name} : ${purpose} = ${ratio.toFixed(2)}:1, sous 3:1`,
      );
    }
  });
}

test('le pied de l’éditeur audio/vidéo n’est construit qu’une fois, avec la timeline de montage', () => {
  // A second footer built before the montage timeline replaces it would be
  // code nobody sees: the legacy canvas track was exactly that.
  assert.equal((av.match(/frame\.timeline\.replaceChildren\(/g) || []).length, 1);
  assert.match(av, /frame\.timeline\.replaceChildren\(montageTimeline\.element\)/);
});
