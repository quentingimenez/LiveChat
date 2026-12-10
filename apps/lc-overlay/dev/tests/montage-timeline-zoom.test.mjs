// Montage — le zoom de la timeline face aux médias longs (montage-timeline.js).
//
// Ce que ce fichier protège :
//  - un média plus long que la partie visible s'ouvre dézoomé sur toute sa
//    longueur, au bord gauche (un média d'une heure demandait de faire défiler
//    plus de 150 000 px pour atteindre sa fin) ;
//  - un média court s'ouvre au zoom habituel, le même quelle que soit sa
//    durée tant qu'il tient dans la largeur visible ;
//  - le curseur de zoom montre le zoom en cours, à l'ouverture comme ensuite ;
//  - au zoom le plus large (curseur ou Ctrl + molette), tout le projet tient
//    dans la partie visible ; le zoom le plus serré ne change pas, et un
//    projet court garde le zoom le plus large d'avant ;
//  - un projet qui tient dans la partie visible (vu en entier) ne défile pas ;
//    zoomé plus serré, la timeline défile et garde de la place après sa fin ;
//  - un zoom choisi par l'utilisateur n'est plus changé ensuite, ni par une
//    modification du montage ni par un changement de largeur ;
//  - une timeline construite hors de la page (largeur nulle, ou trop étroite
//    pour y caser quoi que ce soit) se dézoome dès que la mise en page lui
//    donne une largeur ; un montage encore vide se dézoome sur le premier
//    média long qui y arrive, et son curseur garde l'échelle habituelle.
//
// L'échelle est lue sur la largeur des clips (pixels par seconde de clip),
// jamais recopiée des constantes du module.

import assert from 'node:assert/strict';
import { after, afterEach, test } from 'node:test';

import { addClip, addSource, clipDuration, createMontage } from '../../web/app/views/editor/montage-model.js';
import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
const { createMontageTimeline } = await import('../../web/app/views/editor/montage-timeline.js');

const HOUR_AND_MORE = 3900;
const opened = new Set();

after(() => dom.restore());
afterEach(() => {
  for (const timeline of opened) {
    timeline.destroy();
  }
  opened.clear();
  delete globalThis.ResizeObserver;
});

function montageOf(durationSec) {
  const montage = createMontage();
  const source = addSource(montage, { itemId: 'item-1', title: 'Média', kind: 'video', durationSec, mediaUrl: 'https://media.test/m.mp4' });
  const clip = addClip(montage, { sourceId: source.id, track: 'video' });
  assert.ok(clip, `un clip de ${durationSec} s est posé`);
  return { montage, clip };
}

function open(durationSec) {
  const { montage, clip } = montageOf(durationSec);
  const timeline = createMontageTimeline({ montage });
  opened.add(timeline);
  return { timeline, montage, clip, ...parts(timeline) };
}

function parts(timeline) {
  return {
    scroll: timeline.element.querySelector('.montage-scroll'),
    zoom: timeline.element.querySelector('.montage-zoom'),
    inner: timeline.element.querySelector('.montage-inner'),
  };
}

function clipNode(timeline, clip) {
  const node = timeline.element.querySelector(`[data-clip-id="${clip.id}"]`);
  assert.ok(node, 'le clip est rendu');
  return node;
}

// Pixels per second of clip, read on its rendered width.
function scaleOf(timeline, clip) {
  return parseFloat(clipNode(timeline, clip).style.width) / clipDuration(clip);
}

// Two scales computed through different clip lengths differ by rounding only.
function assertSameScale(actual, expected, message) {
  assert.ok(Math.abs(actual - expected) <= expected * 1e-9, `${message} (${actual} px/s, attendu ${expected})`);
}

function rightEdge(timeline, clip) {
  const node = clipNode(timeline, clip);
  return parseFloat(node.style.left) + parseFloat(node.style.width);
}

function setZoom(zoom, value) {
  zoom.value = String(value);
  zoom.dispatch('input');
}

function wheel(scroll, deltaY, times) {
  for (let index = 0; index < times; index += 1) {
    scroll.dispatch('wheel', { ctrlKey: true, deltaY, deltaX: 0, clientX: 10, clientY: 10 });
  }
}

test('un média plus long que la partie visible s’ouvre dézoomé sur toute sa longueur', () => {
  for (const durationSec of [30, HOUR_AND_MORE, 5 * 3600]) {
    const { timeline, clip, scroll } = open(durationSec);
    const edge = rightEdge(timeline, clip);
    assert.ok(edge <= scroll.clientWidth, `${durationSec} s : la fin du média est visible (${edge} px sur ${scroll.clientWidth})`);
    assert.ok(edge >= scroll.clientWidth * 0.9, `${durationSec} s : le média occupe la largeur visible (${edge} px)`);
    assert.equal(scroll.scrollLeft, 0, `${durationSec} s : ouvert au début`);
  }
});

// The slider shows the zoom in use: put back where it is, it keeps the scale
// (up to its one-percent step).
test('le curseur de zoom montre le zoom en cours, média court ou long', () => {
  for (const durationSec of [6, 30, HOUR_AND_MORE]) {
    const { timeline, clip, zoom } = open(durationSec);
    const opening = scaleOf(timeline, clip);
    setZoom(zoom, zoom.value);
    const back = scaleOf(timeline, clip);
    assert.ok(Math.abs(back - opening) <= opening * 0.03, `${durationSec} s : ${back} px/s contre ${opening} à l’ouverture`);
  }
});

test('un média court s’ouvre au zoom habituel, quelle que soit sa durée', () => {
  const short = open(2);
  const shortScale = scaleOf(short.timeline, short.clip);
  const medium = open(12);
  assertSameScale(scaleOf(medium.timeline, medium.clip), shortScale, 'même zoom pour 2 s et 12 s');
  assert.ok(rightEdge(medium.timeline, medium.clip) < medium.scroll.clientWidth * 0.9, 'un média court n’est pas étiré');
  const long = open(HOUR_AND_MORE);
  assert.ok(scaleOf(long.timeline, long.clip) < shortScale, 'seul le média long est dézoomé');
});

test('au zoom le plus large tout le projet tient ; le zoom le plus serré ne change pas', () => {
  const long = open(HOUR_AND_MORE);
  const short = open(12);
  const tiny = open(2);

  setZoom(long.zoom, 100);
  setZoom(short.zoom, 100);
  assertSameScale(scaleOf(long.timeline, long.clip), scaleOf(short.timeline, short.clip), 'zoom le plus serré identique');

  setZoom(long.zoom, 0);
  const widest = scaleOf(long.timeline, long.clip);
  assert.ok(rightEdge(long.timeline, long.clip) <= long.scroll.clientWidth, 'au curseur le plus large, tout le média est visible');
  assert.ok(rightEdge(long.timeline, long.clip) >= long.scroll.clientWidth * 0.9, 'sans réduire plus que nécessaire');

  // A short project keeps the widest zoom it had: the same as a shorter one.
  setZoom(short.zoom, 0);
  setZoom(tiny.zoom, 0);
  assertSameScale(scaleOf(short.timeline, short.clip), scaleOf(tiny.timeline, tiny.clip), 'plancher inchangé pour un projet court');
  assert.ok(scaleOf(short.timeline, short.clip) > widest);

  // Ctrl + wheel stops at the same bounds.
  setZoom(long.zoom, 60);
  wheel(long.scroll, 100, 200);
  assertSameScale(scaleOf(long.timeline, long.clip), widest, 'la molette dézoome jusqu’au projet entier, pas plus');
  wheel(long.scroll, -100, 200);
  setZoom(short.zoom, 100);
  assertSameScale(scaleOf(long.timeline, long.clip), scaleOf(short.timeline, short.clip), 'la molette zoome jusqu’au même zoom le plus serré');
});

test('un zoom choisi n’est plus changé, ni par le montage ni par la largeur', () => {
  const watched = [];
  globalThis.ResizeObserver = class {
    constructor(callback) {
      this.callback = callback;
      watched.push(this);
    }
    observe() {}
    disconnect() {}
  };
  const { timeline, montage, clip, zoom, scroll } = open(HOUR_AND_MORE);
  setZoom(zoom, 50);
  const chosen = scaleOf(timeline, clip);
  montage.playhead = 600;
  montage.selectedClipId = clip.id;
  timeline.splitAtPlayhead();
  assert.equal(montage.clips.length, 2, 'le clip est coupé');
  assertSameScale(scaleOf(timeline, montage.clips[0]), chosen, 'une coupe ne change pas le zoom');
  scroll.clientWidth = 600;
  for (const observer of watched) {
    observer.callback([]);
  }
  assertSameScale(scaleOf(timeline, montage.clips[0]), chosen, 'une nouvelle largeur ne change pas le zoom');
});

// Off the page an element is zero wide; a collapsed container gives it a few
// pixels, up to the timeline's own margin: neither leaves room to fit in.
test('une timeline construite hors de la page se dézoome dès qu’elle a une largeur', () => {
  for (const firstWidth of [0, 24]) {
    const watched = [];
    globalThis.ResizeObserver = class {
      constructor(callback) {
        this.callback = callback;
        watched.push(this);
      }
      observe() {}
      disconnect() {}
    };
    const create = document.createElement;
    document.createElement = function createElement(tag) {
      const node = create.call(this, tag);
      node.clientWidth = firstWidth;
      return node;
    };
    let built;
    try {
      const { montage, clip } = montageOf(HOUR_AND_MORE);
      const timeline = createMontageTimeline({ montage });
      opened.add(timeline);
      built = { timeline, clip, ...parts(timeline) };
    } finally {
      document.createElement = create;
    }
    const { timeline, clip, scroll } = built;
    scroll.clientWidth = 800;
    for (const observer of watched) {
      observer.callback([]);
    }
    const edge = rightEdge(timeline, clip);
    assert.ok(edge <= 800 && edge >= 720, `${firstWidth} px d’abord : le média entier tient dans la largeur reçue (${edge} px)`);
  }
});

// The files of a recording reach the montage once uploaded: straight into the
// model here, then the timeline renders (a cut, as the upload's own render).
test('un montage encore vide se dézoome sur le premier média long qui y arrive', () => {
  const montage = createMontage();
  const timeline = createMontageTimeline({ montage });
  opened.add(timeline);
  const { scroll } = parts(timeline);
  const source = addSource(montage, { itemId: 'upload:1', title: 'Micro', kind: 'video', durationSec: HOUR_AND_MORE, mediaUrl: 'blob:micro' });
  const clip = addClip(montage, { sourceId: source.id, track: 'video' });
  montage.playhead = 600;
  montage.selectedClipId = clip.id;
  timeline.splitAtPlayhead();
  assert.equal(montage.clips.length, 2);
  const edge = rightEdge(timeline, montage.clips[1]);
  assert.ok(edge <= scroll.clientWidth && edge >= scroll.clientWidth * 0.9, `le média entier tient dans la partie visible (${edge} px)`);
});

test('sans média, le curseur de zoom garde son échelle habituelle', () => {
  const empty = createMontageTimeline({ montage: createMontage() });
  opened.add(empty);
  const short = open(6);
  assert.equal(parts(empty).zoom.value, short.zoom.value, 'même position qu’un média court, au même zoom');
});

test('vu en entier, un projet ne défile pas ; zoomé, il défile au-delà de sa fin', () => {
  for (const durationSec of [12, 30, HOUR_AND_MORE]) {
    const { timeline, clip, scroll, inner, zoom } = open(durationSec);
    assert.equal(parseFloat(inner.style.width), scroll.clientWidth, `${durationSec} s à l’ouverture : rien à faire défiler`);
    setZoom(zoom, 0);
    assert.equal(parseFloat(inner.style.width), scroll.clientWidth, `${durationSec} s au zoom le plus large : rien à faire défiler`);
    setZoom(zoom, 60);
    const edge = rightEdge(timeline, clip);
    assert.ok(edge > scroll.clientWidth, `${durationSec} s zoomé : le média dépasse la partie visible`);
    assert.ok(parseFloat(inner.style.width) > edge, `${durationSec} s zoomé : de la place après la fin du projet`);
  }
});

// The whole-project zoom is a division: its product may land a hair past the
// room it was computed for (544.9 s on 300 px give 276.00000000000006 px of
// project for 276 px of room). Seen whole, the project still does not scroll.
test('vu en entier, un projet ne défile pas, quelles que soient la largeur et la durée', () => {
  const create = document.createElement;
  try {
    for (const width of [300, 333, 799, 800, 1234]) {
      document.createElement = function createElement(tag) {
        const node = create.call(this, tag);
        node.clientWidth = width;
        return node;
      };
      for (const durationSec of [544.9, 61.7, 1234.5, 3899.9, HOUR_AND_MORE]) {
        const { scroll, inner } = open(durationSec);
        assert.equal(scroll.clientWidth, width);
        assert.equal(parseFloat(inner.style.width), width, `${durationSec} s sur ${width} px : rien à faire défiler`);
      }
    }
  } finally {
    document.createElement = create;
  }
});

test('un projet qui finit dans la marge de fin de la partie visible défile quand même', () => {
  // Its end inside the last 24 px (the room the whole-project zoom leaves):
  // without scrolling there would be no room to drop a clip after it.
  const { timeline, clip, scroll, inner, zoom } = open(12);
  let value = 0;
  for (; value <= 100; value += 1) {
    setZoom(zoom, value);
    const edge = rightEdge(timeline, clip);
    if (edge > scroll.clientWidth - 24 && edge <= scroll.clientWidth) {
      break;
    }
  }
  assert.ok(value <= 100, 'un zoom place la fin du projet dans la marge');
  const edge = rightEdge(timeline, clip);
  assert.ok(parseFloat(inner.style.width) >= edge + 240, `fin à ${edge} px sur ${scroll.clientWidth} : la place après la fin`);
});
