// L'en-tête de l'app et l'en-tête collant du board restent devant l'aperçu au
// survol. Une carte défilée presque entièrement sous eux garde un rectangle
// au-dessus du chrome : l'aperçu, position fixed, démarre sa transition à ce
// rectangle et repeignait sa première image par-dessus l'en-tête de l'app et
// la barre d'outils. Le chrome est opaque et doit masquer cette image ; la
// bande de glissement du volume, elle aussi fixe, reste sous l'aperçu et sous
// le chrome au lieu de leur prendre des clics.
//
// La barre « à l'antenne » est le second chrome fixe : elle apparaît quand un
// média se joue et la vue rétrécit sous elle. L'aperçu ouvert avant ce
// démarrage gardait sa boîte et passait par-dessus la barre ; la barre est
// opaque et devant l'aperçu, et l'aperçu suit la vue quand elle rétrécit.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');
const headerCss = read('styles/header.css');
const boardCss = read('styles/board.css');
const detailCss = read('styles/media-detail.css');
const queueCss = read('styles/queue.css');
const mediaDetail = read('views/media-detail.js').replace(/\r\n/g, '\n');

// Declarations of the rule whose selector list contains `selector`.
function ruleOf(css, selector) {
  const rule = /([^{}]+)\{([^{}]*)\}/g;
  let match;
  while ((match = rule.exec(css)) !== null) {
    const selectors = match[1]
      .replace(/\/\*[\s\S]*?\*\//g, '')
      .split(',')
      .map((part) => part.trim());
    if (selectors.includes(selector)) {
      return match[2];
    }
  }
  return '';
}

function zIndexOf(css, selector) {
  const declarations = ruleOf(css, selector);
  const value = /(?:^|;)\s*z-index:\s*(-?\d+)/.exec(declarations);
  assert.ok(value, `${selector} n’a pas de z-index`);
  return Number(value[1]);
}

test('the app header and the board head mask the hover preview', () => {
  const preview = zIndexOf(detailCss, '.hp-overlay');
  const head = zIndexOf(boardCss, '.board-head');
  const header = ruleOf(headerCss, '.header');
  const headerZ = Number(/(?:^|;)\s*z-index:\s*(-?\d+)/.exec(header)?.[1]);

  assert.ok(preview < head, `l’aperçu (${preview}) reste sous l’en-tête du board (${head})`);
  assert.ok(
    Number.isInteger(headerZ),
    'l’en-tête de l’app a besoin de son propre niveau pour passer devant l’aperçu',
  );
  assert.ok(preview < headerZ, `l’aperçu (${preview}) reste sous l’en-tête de l’app (${headerZ})`);
  assert.match(header, /position:\s*relative/, 'l’en-tête doit créer son contexte d’empilement');
  assert.match(header, /background:\s*var\(--slate-800\)/, 'l’en-tête opaque masque la première image de l’aperçu');
});

test('the volume drag band stays under the preview and the fixed chrome', () => {
  const band = zIndexOf(detailCss, '.hp-volume-drag-margin');
  const preview = zIndexOf(detailCss, '.hp-overlay');
  const head = zIndexOf(boardCss, '.board-head');

  assert.ok(band < preview, `la bande (${band}) reste sous l’aperçu (${preview})`);
  assert.ok(band < head, `la bande (${band}) ne prend pas les clics de l’en-tête du board (${head})`);
  const header = zIndexOf(headerCss, '.header');
  assert.ok(band < header, `la bande (${band}) ne prend pas les clics de l’en-tête de l’app (${header})`);
});

test('the on-air bar is chrome in front of the preview', () => {
  const bar = zIndexOf(queueCss, '.onair');
  const preview = zIndexOf(detailCss, '.hp-overlay');
  const declarations = ruleOf(queueCss, '.onair');

  assert.ok(
    Number.isInteger(bar),
    'la barre à l’antenne a besoin de son propre niveau pour passer devant l’aperçu',
  );
  assert.ok(preview < bar, `l’aperçu (${preview}) reste sous la barre à l’antenne (${bar})`);
  assert.match(declarations, /position:\s*relative/, 'la barre doit créer son contexte d’empilement');
  assert.match(declarations, /background:\s*var\(--slate-900\)/, 'la barre opaque masque l’aperçu');
});

test('the open preview follows the view when the on-air bar appears', () => {
  const open = /\n  function open\(card\) \{([\s\S]*?)\n  \}/.exec(mediaDetail);
  assert.ok(open, 'open is found');
  const seat = /\n    const seat = \(\) => \{([\s\S]*?)\n    \};/.exec(open[1]);
  assert.ok(seat, 'the preview has its own seat()');
  assert.match(seat[1], /bottomInset\(\)/, 'the seat reads the current safe bottom');
  assert.match(seat[1], /placePreview\(cardNow, size, \{/, 'the seat re-places the preview');
  assert.match(open[1], /el\._unwatch = watchPreview\(el, seat\);/, 'the open preview watches its view');

  const close = /\n  function close\(immediate\) \{([\s\S]*?)\n  \}/.exec(mediaDetail);
  assert.ok(close, 'close is found');
  assert.match(close[1], /el\._unwatch\?\.\(\);/, 'closing the preview stops watching the view');

  const watcher = /\n  function watchPreview\(el, seat\) \{([\s\S]*?)\n  \}/.exec(mediaDetail);
  assert.ok(watcher, 'watchPreview is found');
  assert.match(watcher[1], /new ResizeObserver\(onResize\)/, 'the view resizes when the bar appears');
  assert.match(watcher[1], /observer\.observe\(viewEl\)/);
  assert.match(watcher[1], /previewEl !== el/, 'a closed preview is not re-seated');

  const start = mediaDetail.indexOf('function transitionIn(page, shell, backdrop, carry)');
  assert.ok(start >= 0, 'transitionIn is found');
  const transitionIn = mediaDetail.slice(start, mediaDetail.indexOf('\n  function ', start + 1));
  assert.match(
    transitionIn,
    /carry\.source\._unwatch\?\.\(\);/,
    'the preview carried into the window stops watching the view',
  );
});
