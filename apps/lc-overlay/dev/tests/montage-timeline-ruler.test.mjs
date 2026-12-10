// Montage — la règle graduée de la timeline (montage-timeline.js).
//
// Ce que ce fichier protège :
//  - la règle d'un projet long reste un canvas qu'un navigateur sait peindre :
//    elle ne couvre que la partie visible de la timeline, quelle que soit la
//    durée du projet (peinte sur toute la longueur, celle d'un média d'une
//    heure dépassait la largeur maximale d'un canvas et s'affichait comme une
//    image cassée) ;
//  - faire défiler la timeline repeint la règle sur l'instant affiché : chaque
//    libellé et chaque graduation tombent à la place de leur instant dans le
//    contenu, sans trou au bord gauche ni au bord droit ;
//  - quand la mise en page de l'éditeur change la largeur visible, la règle
//    la couvre de nouveau ; une timeline fermée cesse de la suivre ;
//  - un enregistrement de plusieurs heures, vu en entier, garde des libellés
//    qui ne se chevauchent pas ;
//  - zoomée au plus serré, la règle d'un média long ne répète aucun libellé
//    au-delà de la première minute (ils y montrent la seconde entière), et
//    celle d'un média court garde ses demi-secondes ;
//  - un projet court commence toujours sa règle à zéro, au bord gauche.
//
// Les positions attendues ne recopient pas le calcul : l'échelle (pixels par
// seconde) est lue sur la largeur du clip dans sa piste, puis chaque libellé
// et chaque graduation doivent tomber sur leur instant à cette échelle.

import assert from 'node:assert/strict';
import { after, afterEach, test } from 'node:test';

import { addClip, addSource, createMontage } from '../../web/app/views/editor/montage-model.js';
import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
const { createMontageTimeline } = await import('../../web/app/views/editor/montage-timeline.js');

// Chromium refuses a canvas wider than this (it is then drawn as a broken
// picture); Firefox and WebKit stop at the same order of size.
const MAX_CANVAS_PX = 32767;
const LONG_SEC = 3900;

// --- Canvas recording ---------------------------------------------------------

const baseGetContext = Element.prototype.getContext;
Element.prototype.getContext = function getContext(type) {
  const context = baseGetContext.call(this, type);
  if (context && !context.painted) {
    context.painted = [];
    context.globalAlpha = 1;
    context.fillRect = () => context.painted.push({ op: 'fillRect' });
    context.fillText = (text, x) => context.painted.push({ op: 'fillText', text: String(text), x });
    context.moveTo = (x) => context.painted.push({ op: 'moveTo', x, alpha: context.globalAlpha });
  }
  return context;
};

const opened = new Set();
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

// `zoom` moves the zoom slider (0 to 100) once open: a long media opens
// zoomed out on its whole length, zoomed in it is wider than a canvas.
function openTimeline(durationSec, { zoom = null } = {}) {
  const montage = createMontage();
  const source = addSource(montage, { itemId: 'item-1', title: 'Long', kind: 'video', durationSec, mediaUrl: 'https://media.test/long.mp4' });
  assert.ok(addClip(montage, { sourceId: source.id, track: 'video' }), 'le clip est posé');
  const timeline = createMontageTimeline({ montage });
  opened.add(timeline);
  const ruler = timeline.element.querySelector('.montage-ruler');
  const scroll = timeline.element.querySelector('.montage-scroll');
  const inner = timeline.element.querySelector('.montage-inner');
  assert.ok(ruler && scroll && inner, 'la règle et sa zone de défilement sont rendues');
  if (zoom !== null) {
    const slider = timeline.element.querySelector('.montage-zoom');
    slider.value = String(zoom);
    slider.dispatch('input');
  }
  // Pixels per second, read on the clip of the whole media in its lane.
  const scale = () => parseFloat(timeline.element.querySelector('[data-clip-id]').style.width) / durationSec;
  return { timeline, ruler, scroll, inner, scale };
}

// What the ruler painted the last time it was drawn: each drawing starts
// with its background.
function lastDrawing(ruler) {
  const painted = ruler.getContext('2d').painted;
  let start = -1;
  for (let index = painted.length - 1; index >= 0; index -= 1) {
    if (painted[index].op === 'fillRect') {
      start = index;
      break;
    }
  }
  assert.ok(start >= 0, 'la règle a été peinte');
  return painted.slice(start + 1);
}

// "12,5 s", "4:05", "1:05:00" → seconds.
function labelSeconds(text) {
  const short = text.match(/^(\d+),(\d) s$/);
  if (short) {
    return Number(short[1]) + Number(short[2]) / 10;
  }
  const parts = text.split(':').map(Number);
  assert.ok(parts.length >= 2 && parts.every(Number.isFinite), `libellé lisible : ${text}`);
  return parts.reduce((total, part) => total * 60 + part, 0);
}

// The labels and ticks of one drawing, and the time between two labels.
function readRuler(ruler) {
  const drawing = lastDrawing(ruler);
  const labels = drawing.filter((op) => op.op === 'fillText').map((op) => ({ seconds: labelSeconds(op.text), x: op.x }));
  assert.ok(labels.length >= 2, `au moins deux libellés sur la partie visible (${labels.length})`);
  const step = labels[1].seconds - labels[0].seconds;
  assert.ok(step > 0 && labels[1].x > labels[0].x, 'les libellés avancent de gauche à droite');
  const ticks = drawing.filter((op) => op.op === 'moveTo');
  const major = ticks.filter((op) => op.alpha === Math.max(...ticks.map((tick) => tick.alpha)));
  const minor = ticks.filter((op) => !major.includes(op));
  return { labels, step, major, minor };
}

// The label text sits a few pixels right of its tick; the ticks are drawn on
// the half pixel.
const LABEL_SLACK_PX = 6;
const TICK_SLACK_PX = 1;

function assertMatchesContent(ruler, scrollLeft, visibleWidth, pxPerSec) {
  const { labels, step, major, minor } = readRuler(ruler);
  const stepPx = step * pxPerSec;
  for (const label of labels) {
    assert.ok(
      Math.abs(label.seconds * pxPerSec - (scrollLeft + label.x)) <= LABEL_SLACK_PX,
      `le libellé ${label.seconds} s tombe sur son instant (x=${label.x}, défilement ${scrollLeft})`,
    );
    // A label whose tick is just left of the edge may still show its tail; a
    // tick right on the right edge has its label just past it.
    assert.ok(label.x > -stepPx && label.x <= visibleWidth + LABEL_SLACK_PX, `libellé dans la partie visible (x=${label.x})`);
  }
  assert.ok(labels[0].x <= stepPx + LABEL_SLACK_PX, 'pas de trou au bord gauche');
  assert.ok(labels[labels.length - 1].x >= visibleWidth - stepPx - LABEL_SLACK_PX, 'pas de trou au bord droit');
  assert.ok(major.length > 0 && minor.length > 0, 'grandes et petites graduations peintes');
  for (const [ticks, every] of [
    [major, stepPx],
    [minor, stepPx / 5],
  ]) {
    for (const tick of ticks) {
      const steps = (scrollLeft + tick.x) / every;
      assert.ok(
        Math.abs(steps - Math.round(steps)) * every <= TICK_SLACK_PX,
        `graduation sur un multiple de son pas (x=${tick.x}, pas ${every} px, défilement ${scrollLeft})`,
      );
      // At most one step left of the edge: the tick of a half-visible label.
      assert.ok(tick.x > -every - TICK_SLACK_PX && tick.x <= visibleWidth + TICK_SLACK_PX, `graduation visible (x=${tick.x})`);
    }
  }
}

test('la règle d’un projet de plus d’une heure reste un canvas peignable : elle couvre la partie visible', () => {
  const { ruler, scroll, inner } = openTimeline(LONG_SEC, { zoom: 33 });
  assert.ok(parseFloat(inner.style.width) > MAX_CANVAS_PX, 'le contenu de la timeline est plus large qu’un canvas');
  assert.ok(ruler.width <= MAX_CANVAS_PX, `canvas de la règle : ${ruler.width} px`);
  assert.equal(ruler.style.width, `${scroll.clientWidth}px`, 'la règle couvre la largeur visible');
});

test('faire défiler la timeline repeint la règle sur l’instant affiché', () => {
  const { ruler, scroll, inner, scale } = openTimeline(LONG_SEC, { zoom: 33 });
  // Near the end of the media, on a position that is no multiple of a step.
  const scrollLeft = Math.round(parseFloat(inner.style.width) - scroll.clientWidth) - 37;
  scroll.scrollLeft = scrollLeft;
  scroll.dispatch('scroll');
  assertMatchesContent(ruler, scrollLeft, scroll.clientWidth, scale());
  const { labels } = readRuler(ruler);
  assert.ok(labels[0].seconds > LONG_SEC - 120, `la règle montre la fin du média (${labels[0].seconds} s)`);
});

test('quand la partie visible change de largeur, la règle la couvre de nouveau', () => {
  const watched = [];
  globalThis.ResizeObserver = class {
    constructor(callback) {
      this.callback = callback;
      this.targets = new Set();
      watched.push(this);
    }
    observe(target) {
      this.targets.add(target);
    }
    disconnect() {
      this.targets.clear();
    }
  };
  try {
    const { timeline, ruler, scroll, scale } = openTimeline(LONG_SEC);
    // The editor's layout, not the window, narrows the timeline.
    scroll.clientWidth = 520;
    for (const observer of watched) {
      if (observer.targets.has(scroll)) {
        observer.callback([{ target: scroll }]);
      }
    }
    assert.equal(ruler.style.width, '520px', 'la règle suit la largeur visible');
    assertMatchesContent(ruler, 0, 520, scale());
    timeline.destroy();
    opened.delete(timeline);
    assert.ok(
      watched.every((observer) => !observer.targets.has(scroll)),
      'une timeline fermée ne suit plus la largeur de sa zone',
    );
  } finally {
    delete globalThis.ResizeObserver;
  }
});

test('vu en entier, un enregistrement de dix heures garde des libellés lisibles', () => {
  const { ruler, scroll, scale } = openTimeline(10 * 3600);
  assertMatchesContent(ruler, 0, scroll.clientWidth, scale());
  const { labels, step } = readRuler(ruler);
  const pxPerSec = scale();
  // « 10:00:00 » takes about 45 px in the ruler's 10 px font.
  assert.ok(step * pxPerSec >= 48, `libellés espacés de ${step * pxPerSec} px`);
  assert.ok(labels[labels.length - 1].seconds >= 8 * 3600, 'la règle va jusqu’à la fin de l’enregistrement');
});

test('un projet court commence sa règle à zéro, au bord gauche', () => {
  const { ruler, scroll, scale } = openTimeline(12);
  assert.equal(scroll.scrollLeft, 0);
  assertMatchesContent(ruler, 0, scroll.clientWidth, scale());
  const { labels } = readRuler(ruler);
  assert.equal(labels[0].seconds, 0, 'premier libellé : zéro');
  assert.ok(ruler.width >= scroll.clientWidth, 'la règle remplit la largeur visible');
});

function labelTexts(ruler) {
  return lastDrawing(ruler)
    .filter((op) => op.op === 'fillText')
    .map((op) => op.text);
}

test('zoomée au plus serré, la règle d’un média long ne répète aucun libellé', () => {
  const { ruler, scroll, inner, scale } = openTimeline(LONG_SEC, { zoom: 100 });
  for (const scrollLeft of [Math.round(61 * scale()) + 13, Math.round(parseFloat(inner.style.width) - scroll.clientWidth) - 37]) {
    scroll.scrollLeft = scrollLeft;
    scroll.dispatch('scroll');
    const texts = labelTexts(ruler);
    assert.equal(new Set(texts).size, texts.length, `libellés distincts : ${texts.join(', ')}`);
    assertMatchesContent(ruler, scrollLeft, scroll.clientWidth, scale());
    // Still the finest whole step: a label every second, not every two.
    assert.equal(readRuler(ruler).step, 1, `un libellé par seconde : ${texts.join(', ')}`);
  }
});

test('zoomée au plus serré, la règle d’un média court garde ses demi-secondes', () => {
  const { ruler, scroll, scale } = openTimeline(12, { zoom: 100 });
  assertMatchesContent(ruler, 0, scroll.clientWidth, scale());
  const { step } = readRuler(ruler);
  assert.equal(step, 0.5, 'un libellé par demi-seconde');
  const texts = labelTexts(ruler);
  assert.equal(new Set(texts).size, texts.length, `libellés distincts : ${texts.join(', ')}`);
});
