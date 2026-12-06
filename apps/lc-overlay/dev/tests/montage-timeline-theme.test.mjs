// Montage — la timeline suit le thème de la board (montage-timeline.js).
//
// Ce que ce fichier protège :
//  - la règle et les formes d'onde sont peintes en canvas : chaque couleur
//    qu'elles emploient est un token --tl-* du thème actif, jamais un littéral
//    (les ondes claires écrites en dur étaient invisibles sur la piste claire,
//    les libellés de la règle pâles sur son fond blanc) ; les graduations
//    sont la couleur des libellés, estompée (les petites plus que les
//    grandes), les libellés restent pleins ;
//  - passer d'un thème à l'autre, éditeur ouvert, repeint la règle et les
//    ondes déjà dessinées, dans un sens puis dans l'autre (la règle restait
//    sombre après le passage au thème clair) ;
//  - un clip dont la source n'est pas encore décodée ne gagne pas d'onde au
//    changement de thème ;
//  - une timeline détruite ne se repeint plus.
//
// Les couleurs ne sont pas recopiées : le faux getComputedStyle sert les
// tokens lus dans base.css et theme-light.css, selon le data-theme que la
// vraie fonction applyTheme (core/theme.js) pose sur <html>.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { after, afterEach, test } from 'node:test';

import { applyTheme } from '../../web/app/core/theme.js';
import { addClip, addSource, createMontage } from '../../web/app/views/editor/montage-model.js';
import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
const { createMontageTimeline } = await import('../../web/app/views/editor/montage-timeline.js');

// --- Theme tokens, read from the real stylesheets ---------------------------

const read = (name) => readFileSync(new URL(`../../web/app/styles/${name}`, import.meta.url), 'utf8');

// Custom properties of the rule whose selector is exactly `selector`.
function tokensOf(css, selector) {
  for (const match of css.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    if (match[1].replace(/\/\*[\s\S]*?\*\//g, '').trim() === selector) {
      return new Map([...match[2].matchAll(/(--[a-z0-9-]+)\s*:\s*([^;]+);/g)].map((token) => [token[1], token[2].trim()]));
    }
  }
  assert.fail(`règle ${selector} introuvable`);
}

const darkTokens = tokensOf(read('base.css'), ':root');
const lightTokens = new Map([...darkTokens, ...tokensOf(read('theme-light.css'), ":root[data-theme='light']")]);
const tokensFor = (theme) => (theme === 'light' ? lightTokens : darkTokens);
const CANVAS_TOKENS = ['--tl-ruler-bg', '--tl-ruler-text', '--tl-wave-video', '--tl-wave-audio'];

// Custom properties as a browser serves them: inherited from :root, chosen by
// the theme on <html>, with the declared text (leading space included).
globalThis.getComputedStyle = () => ({
  paddingLeft: '0',
  paddingRight: '0',
  getPropertyValue(name) {
    const theme = document.documentElement.getAttribute('data-theme') === 'light' ? 'light' : 'dark';
    const value = tokensFor(theme).get(name);
    return value === undefined ? '' : ` ${value}`;
  },
});

// --- Canvas recording ---------------------------------------------------------

// Every canvas context keeps what it painted, with the colours in force.
const baseGetContext = Element.prototype.getContext;
Element.prototype.getContext = function getContext(type) {
  const context = baseGetContext.call(this, type);
  if (context && !context.painted) {
    context.painted = [];
    context.globalAlpha = 1;
    for (const op of ['fillRect', 'fillText', 'stroke']) {
      context[op] = () =>
        context.painted.push({ op, fill: context.fillStyle, stroke: context.strokeStyle, alpha: context.globalAlpha });
    }
  }
  return context;
};

// Timelines a test opened: a test that fails before its own destroy() must not
// leave a subscriber that repaints during the next test.
const opened = new Set();
function openTimeline(montage) {
  const timeline = createMontageTimeline({ montage });
  opened.add(timeline);
  return timeline;
}

after(() => {
  Element.prototype.getContext = baseGetContext;
  dom.restore();
});
afterEach(() => {
  for (const timeline of opened) {
    timeline.destroy();
  }
  opened.clear();
  applyTheme('dark');
});

const painted = (canvas) => canvas.getContext('2d').painted;
const canvasCount = () => dom.created.filter((node) => node.tagName === 'CANVAS').length;
const rulerOf = (timeline) => timeline.element.querySelector('.montage-ruler');
const waveOf = (timeline, clip) =>
  timeline.element.querySelector(`[data-clip-id="${clip.id}"]`).querySelector('.montage-clip-wave');

// How much each canvas had painted: a canvas painted again after this mark
// shows only its new operations; a new canvas shows all of them.
function mark(...canvases) {
  return new Map(canvases.filter(Boolean).map((canvas) => [canvas, painted(canvas).length]));
}

function since(canvas, marks = new Map()) {
  return painted(canvas).slice(marks.get(canvas) || 0);
}

function assertRuler(canvas, theme, marks) {
  const tokens = tokensFor(theme);
  const ops = since(canvas, marks);
  const of = (kind) => ops.filter((op) => op.op === kind);
  assert.ok(of('fillRect').length > 0, `${theme} : la règle repeint son fond`);
  assert.ok(of('fillText').length > 0, `${theme} : la règle repeint ses libellés`);
  assert.ok(of('stroke').length > 0, `${theme} : la règle repeint ses graduations`);
  for (const op of of('fillRect')) {
    assert.equal(op.fill, tokens.get('--tl-ruler-bg'), `${theme} : fond de la règle`);
  }
  for (const op of of('fillText')) {
    assert.equal(op.fill, tokens.get('--tl-ruler-text'), `${theme} : libellés de la règle`);
  }
  for (const op of of('stroke')) {
    assert.equal(op.stroke, tokens.get('--tl-ruler-text'), `${theme} : graduations de la règle`);
  }
  // The ticks are the label colour, faded: the labels stay solid, the small
  // ticks are fainter than the large ones.
  for (const op of [...of('fillRect'), ...of('fillText')]) {
    assert.equal(op.alpha, 1, `${theme} : le fond et les libellés de la règle sont pleins`);
  }
  const ticks = new Map();
  for (const op of of('stroke')) {
    ticks.set(op.alpha, (ticks.get(op.alpha) || 0) + 1);
  }
  assert.equal(ticks.size, 2, `${theme} : grandes et petites graduations, chacune son estompage`);
  // Five small ticks per large one: the more numerous are the small ones.
  const [[small], [large]] = [...ticks].sort((one, two) => two[1] - one[1]);
  assert.ok(small > 0 && small < large && large < 1, `${theme} : estompage petites ${small}, grandes ${large}`);
}

function assertWave(canvas, kind, theme, marks) {
  assert.ok(canvas, `${theme} : le clip ${kind} montre sa forme d’onde`);
  const bars = since(canvas, marks).filter((op) => op.op === 'fillRect');
  assert.ok(bars.length > 0, `${theme} : la forme d’onde ${kind} est peinte`);
  for (const bar of bars) {
    assert.equal(bar.fill, tokensFor(theme).get(`--tl-wave-${kind}`), `${theme} : teinte de l’onde ${kind}`);
  }
}

function twoKindMontage() {
  const montage = createMontage();
  const sound = addSource(montage, { itemId: 'item-son', title: 'Son', kind: 'audio', durationSec: 4, mediaUrl: 'https://overlay.test/son.flac' });
  const picture = addSource(montage, { itemId: 'item-vid', title: 'Vidéo', kind: 'video', durationSec: 4, mediaUrl: 'https://overlay.test/vid.mp4' });
  const soundClip = addClip(montage, { sourceId: sound.id, track: 'audio', start: 0, outSec: 2 });
  const pictureClip = addClip(montage, { sourceId: picture.id, track: 'video', start: 0, outSec: 2 });
  return { montage, sound, picture, soundClip, pictureClip };
}

const peaks = () => Float32Array.from({ length: 400 }, (_, index) => (index % 40) / 40);

test('chaque couleur de la règle et des ondes a une valeur propre à chaque thème', () => {
  for (const token of CANVAS_TOKENS) {
    assert.ok(darkTokens.has(token), `base.css doit déclarer ${token}`);
    assert.notEqual(lightTokens.get(token), darkTokens.get(token), `${token} doit changer avec le thème`);
  }
});

test('la règle et les ondes peignent avec les tokens du thème sombre', () => {
  applyTheme('dark');
  const { montage, sound, picture, soundClip, pictureClip } = twoKindMontage();
  const timeline = openTimeline(montage);
  timeline.setSourcePeaks(sound.id, peaks());
  timeline.setSourcePeaks(picture.id, peaks());
  assertRuler(rulerOf(timeline), 'dark');
  assertWave(waveOf(timeline, soundClip), 'audio', 'dark');
  assertWave(waveOf(timeline, pictureClip), 'video', 'dark');
});

test('changer de thème, éditeur ouvert, repeint la règle et les ondes, dans les deux sens', () => {
  applyTheme('dark');
  const { montage, sound, picture, soundClip, pictureClip } = twoKindMontage();
  const timeline = openTimeline(montage);
  timeline.setSourcePeaks(sound.id, peaks());
  timeline.setSourcePeaks(picture.id, peaks());

  for (const theme of ['light', 'dark']) {
    const marks = mark(rulerOf(timeline), waveOf(timeline, soundClip), waveOf(timeline, pictureClip));
    applyTheme(theme);
    assertRuler(rulerOf(timeline), theme, marks);
    assertWave(waveOf(timeline, soundClip), 'audio', theme, marks);
    assertWave(waveOf(timeline, pictureClip), 'video', theme, marks);
    for (const clip of [soundClip, pictureClip]) {
      const node = timeline.element.querySelector(`[data-clip-id="${clip.id}"]`);
      assert.equal(node.querySelectorAll('.montage-clip-wave').length, 1, `${theme} : l’onde du clip n’est pas doublée`);
    }
  }
});

test('un clip encore sans forme d’onde n’en gagne pas au changement de thème', () => {
  applyTheme('dark');
  const { montage, sound, soundClip, pictureClip } = twoKindMontage();
  const timeline = openTimeline(montage);
  timeline.setSourcePeaks(sound.id, peaks());
  const marks = mark(waveOf(timeline, soundClip));
  applyTheme('light');
  assertWave(waveOf(timeline, soundClip), 'audio', 'light', marks);
  assert.equal(waveOf(timeline, pictureClip), null, 'la vidéo pas encore décodée reste sans onde');
});

test('une timeline détruite ne se repeint plus au changement de thème', () => {
  applyTheme('dark');
  const { montage, sound } = twoKindMontage();
  const timeline = openTimeline(montage);
  timeline.setSourcePeaks(sound.id, peaks());
  const ruler = rulerOf(timeline);
  timeline.destroy();
  opened.delete(timeline);
  const paintedBefore = painted(ruler).length;
  const canvasesBefore = canvasCount();
  applyTheme('light');
  assert.equal(painted(ruler).length, paintedBefore, 'la règle d’une timeline détruite ne bouge plus');
  assert.equal(canvasCount(), canvasesBefore, 'aucune forme d’onde n’est redessinée');
});
