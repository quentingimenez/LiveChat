// Montage — chaque piste de la frise reste en face de son étiquette
// (montage-timeline.js, montage.css).
//
// Ce que ce fichier protège :
//  - la colonne des étiquettes et la frise sont deux colonnes côte à côte :
//    la ligne de titre (« Timeline +V +A ») et la règle ont la même hauteur,
//    chaque piste la même hauteur que son étiquette (la règle faisait 24 px
//    pour un titre de 34 px : toutes les pistes remontaient de 10 px ; la
//    barre native de la frise, de 10 px, cachait l'écart en finissant les
//    deux colonnes à la même ligne) ;
//  - la hauteur que la règle se donne en se peignant est celle de sa feuille ;
//  - les libellés de la règle passent sous la poignée du playhead, finissent
//    au-dessus des graduations et commencent à droite de la leur (celui de
//    0 s reste dans la règle).
//
// Les hauteurs sont lues dans montage.css et sur le canvas que la vraie
// timeline peint, jamais recopiées.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { after, afterEach, test } from 'node:test';

import { addClip, addSource, createMontage } from '../../web/app/views/editor/montage-model.js';
import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
const { createMontageTimeline } = await import('../../web/app/views/editor/montage-timeline.js');

const css = readFileSync(new URL('../../web/app/styles/montage.css', import.meta.url), 'utf8');

// The length in px that the rule whose selector is exactly `selector` gives
// to `property` (min-height and line-height do not count as height).
function pxOf(selector, property) {
  for (const match of css.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    if (match[1].replace(/\/\*[\s\S]*?\*\//g, '').trim() === selector) {
      const declaration = new RegExp(`(?:^|[;{\\s])${property}\\s*:\\s*([\\d.]+)px`).exec(match[2]);
      assert.ok(declaration, `${selector} doit poser ${property} en px`);
      return Number(declaration[1]);
    }
  }
  return assert.fail(`règle ${selector} introuvable dans montage.css`);
}

// Every canvas context keeps its text and path calls, with their arguments.
const baseGetContext = Element.prototype.getContext;
Element.prototype.getContext = function getContext(type) {
  const context = baseGetContext.call(this, type);
  if (context && !context.calls) {
    context.calls = [];
    context.fillText = (text, x, y) => context.calls.push({ op: 'fillText', text, x, y, font: context.font });
    context.moveTo = (x, y) => context.calls.push({ op: 'moveTo', x, y });
  }
  return context;
};

const opened = new Set();
function openTimeline() {
  const montage = createMontage();
  const sound = addSource(montage, { itemId: 'item-son', title: 'Son', kind: 'audio', durationSec: 8, mediaUrl: 'https://overlay.test/son.flac' });
  addClip(montage, { sourceId: sound.id, track: 'audio', start: 0, outSec: 8 });
  const timeline = createMontageTimeline({ montage });
  opened.add(timeline);
  return timeline;
}

const rulerOf = (timeline) => timeline.element.querySelector('.montage-ruler');

after(() => {
  Element.prototype.getContext = baseGetContext;
  dom.restore();
});
afterEach(() => {
  for (const timeline of opened) {
    timeline.destroy();
  }
  opened.clear();
});

test('la règle a la hauteur de la ligne de titre et chaque piste celle de son étiquette', () => {
  const title = pxOf('.montage-lane-label.is-title', 'height');
  assert.equal(pxOf('.montage-ruler', 'height'), title, 'la règle fait face à la ligne de titre');
  assert.equal(
    pxOf('.montage-lane', 'height'),
    pxOf('.montage-lane-label', 'height'),
    'une piste fait face à son étiquette',
  );
});

test('la règle peinte garde la hauteur de sa feuille', () => {
  const ruler = rulerOf(openTimeline());
  assert.ok(ruler, 'la règle est rendue');
  const height = pxOf('.montage-ruler', 'height');
  assert.equal(ruler.style.height, `${height}px`);
  assert.equal(ruler.height, Math.round(height * window.devicePixelRatio));
});

test('les libellés de la règle suivent leur graduation, sous la poignée du playhead', () => {
  const handle = pxOf('.montage-playhead::before', 'height');
  const calls = rulerOf(openTimeline()).getContext('2d').calls;
  const labels = calls.filter((call) => call.op === 'fillText');
  const ticks = calls.filter((call) => call.op === 'moveTo');
  assert.ok(labels.length > 0, 'la règle porte des libellés');
  assert.ok(ticks.length > 0, 'la règle porte des graduations');
  const tickTop = Math.min(...ticks.map((tick) => tick.y));
  // The large ticks are the tallest, one per label, in the same order.
  const majors = ticks.filter((tick) => tick.y === tickTop);
  assert.equal(labels.length, majors.length, 'un libellé par grande graduation');
  labels.forEach((label, index) => {
    const size = Number(/(\d+)px/.exec(label.font)?.[1]);
    assert.ok(size > 0, `police du libellé ${label.text} : ${label.font}`);
    assert.ok(label.y >= handle, `${label.text} (y = ${label.y}) doit passer sous la poignée de ${handle} px`);
    assert.ok(label.y + size <= tickTop, `${label.text} (y = ${label.y}) doit finir avant les graduations (y = ${tickTop})`);
    assert.ok(label.x > majors[index].x, `${label.text} (x = ${label.x}) doit commencer à droite de sa graduation (x = ${majors[index].x})`);
  });
});
