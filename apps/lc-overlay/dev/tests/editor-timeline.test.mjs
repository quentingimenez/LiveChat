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
//  - la règle et les formes d'onde, peintes en canvas, lisent aussi leurs
//    couleurs dans ces tokens : en thème clair, les ondes claires étaient
//    invisibles sur la piste et les libellés de la règle pâles sur son fond.
//    Une couleur translucide est jugée une fois posée sur son fond ;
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

// `#rrggbb` or `rgba(r, g, b, a)`, as [red, green, blue, alpha].
function parseColor(color) {
  const value = String(color).trim();
  const hex = /^#([0-9a-f]{6})$/i.exec(value);
  if (hex) {
    return [0, 2, 4].map((offset) => parseInt(hex[1].slice(offset, offset + 2), 16)).concat(1);
  }
  const rgba = /^rgba\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*([\d.]+)\s*\)$/.exec(value);
  assert.ok(rgba, `couleur attendue en #rrggbb ou rgba(r, g, b, a) : ${color}`);
  return rgba.slice(1).map(Number);
}

function luminance([red, green, blue]) {
  return 0.2126 * channel(red) + 0.7152 * channel(green) + 0.0722 * channel(blue);
}

// A translucent foreground is judged as painted: blended over its background.
function contrast(foreground, background) {
  const back = parseColor(background);
  assert.equal(back[3], 1, `le fond doit être opaque : ${background}`);
  const front = parseColor(foreground);
  const alpha = front[3];
  const painted = [0, 1, 2].map((index) => front[index] * alpha + back[index] * (1 - alpha));
  const one = luminance(painted);
  const two = luminance(back);
  return (Math.max(one, two) + 0.05) / (Math.min(one, two) + 0.05);
}

const darkTokens = tokensOf(base, ':root');
const lightOverrides = tokensOf(themeLight, ":root[data-theme='light']");
const lightTokens = new Map([...darkTokens, ...lightOverrides]);

const isTimelineToken = (token) => token.startsWith('--tl-');
// The timeline tokens the stylesheets read through `var(...)`.
const usedTokens = new Set([...allStyles.matchAll(/var\((--tl-[a-z0-9-]+)\)/g)].map((match) => match[1]));
// The timeline tokens an editor view reads by name (the canvas of the ruler
// and of the waveforms).
const viewTokens = new Set([...editorViews.matchAll(/'(--tl-[a-z0-9-]+)'/g)].map((match) => match[1]));
const readTokens = new Set([...usedTokens, ...viewTokens]);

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
  assert.ok(viewTokens.size > 0, 'la règle et les formes d’onde doivent lire des tokens --tl-*');
  for (const token of readTokens) {
    assert.ok(darkTokens.has(token), `base.css doit déclarer ${token}`);
    assert.ok(lightOverrides.has(token), `theme-light.css doit surcharger ${token}`);
    assert.notEqual(lightOverrides.get(token), darkTokens.get(token), `${token} doit changer avec le thème`);
  }
});

test('aucun token de timeline n’est déclaré sans être lu', () => {
  const declared = [...darkTokens.keys(), ...lightOverrides.keys()].filter(isTimelineToken);
  assert.ok(declared.length > 0, 'base.css doit déclarer les tokens --tl-*');
  for (const token of new Set(declared)) {
    assert.ok(readTokens.has(token), `${token} est déclaré mais rien ne le lit`);
    assert.ok(darkTokens.has(token), `${token} est surchargé en thème clair sans valeur de base`);
  }
});

// Traits et repères dessinés sur leur fond : 3:1 (WCAG 1.4.11).
const TL_PAIRS = [
  ['--tl-edge', '--tl-bg', 'contour des clips sur la piste'],
  ['--tl-wave-video', '--tl-bg', 'forme d’onde vidéo sur la piste'],
  ['--tl-wave-audio', '--tl-bg', 'forme d’onde son sur la piste'],
  ['--tl-ruler-text', '--tl-ruler-bg', 'libellés et graduations de la règle sur son fond'],
];

for (const [name, tokens] of [
  ['sombre', darkTokens],
  ['clair', lightTokens],
]) {
  test(`timeline : les traits restent lisibles sur le fond (${name})`, () => {
    for (const [foreground, background, purpose] of TL_PAIRS) {
      assert.ok(readTokens.has(foreground), `${foreground} doit être lu par une feuille de style ou par la timeline`);
      assert.ok(readTokens.has(background), `${background} doit être lu par une feuille de style ou par la timeline`);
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
