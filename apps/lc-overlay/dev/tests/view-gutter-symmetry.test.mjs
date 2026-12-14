// La vue qui défile (board, file, administration, réglages) garde toujours la
// place de sa barre de défilement (`scrollbar-gutter: stable`). Cette gouttière
// s'ajoute au padding de droite : avec 24 px de chaque côté, le contenu avait
// 24 px de vide à gauche et 36 px à droite, et la board paraissait décalée
// (retour utilisateur). Ces tests tiennent le contrat : le vide visible à droite
// — padding de droite plus gouttière — égale le padding de gauche, et ce qui
// s'aligne sur la colonne de la vue (en-tête collant de la board, barre des
// catégories des réglages) suit le même padding, côté par côté.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');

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

// The four sides of a `padding` or `margin` shorthand, in pixels.
function sidesOf(body, property) {
  const value = new RegExp(`(?:^|[;\\s])${property}:\\s*([^;]+)`).exec(body)?.[1];
  assert.ok(value, `${property} must be set`);
  const px = value.trim().split(/\s+/).map((part) => {
    const number = /^(-?\d+)(?:px)?$/.exec(part)?.[1];
    assert.ok(number !== undefined, `${property} must stay in pixels (${part})`);
    return Number(number);
  });
  assert.ok(px.length >= 1 && px.length <= 4, `${property}: one to four values`);
  const [top, right = top, bottom = top, left = right] = px;
  return { top, right, bottom, left };
}

// The inline sides of a `padding-inline` / `margin-inline` declaration.
function inlineOf(body, property) {
  const value = new RegExp(`(?:^|[;\\s])${property}:\\s*([^;]+)`).exec(body)?.[1];
  assert.ok(value, `${property} must be set`);
  const px = value.trim().split(/\s+/).map((part) => Number(/^(-?\d+)px$/.exec(part)?.[1]));
  assert.ok(px.length >= 1 && px.length <= 2 && px.every(Number.isFinite), `${property} must stay in pixels`);
  const [start, end = start] = px;
  return { left: start, right: end };
}

function barWidth() {
  const bar = ruleOf(read('styles/scrollbar.css'), '::-webkit-scrollbar');
  assert.ok(bar, 'scrollbar.css draws the bar');
  const width = Number(/(?:^|[;\s])width:\s*(\d+)px/.exec(bar)?.[1]);
  assert.ok(width > 0, 'the bar has a width in pixels');
  return width;
}

const view = () => {
  const body = ruleOf(read('styles/base.css'), '.view');
  assert.ok(body, 'the view rule must exist');
  return body;
};

test('the view always keeps the room of its scrollbar', () => {
  assert.match(view(), /scrollbar-gutter:\s*stable/);
});

test('the empty space right of the content, gutter included, matches the left one', () => {
  const padding = sidesOf(view(), 'padding');
  assert.ok(padding.left > 0, 'the view keeps a left padding');
  assert.ok(padding.right >= 0, 'the right padding is never negative');
  assert.equal(
    padding.right + barWidth(),
    padding.left,
    `left ${padding.left} px, right ${padding.right} px + ${barWidth()} px of gutter`,
  );
});

test('the sticky board head pulls out to the view padding box on each side', () => {
  const padding = sidesOf(view(), 'padding');
  const head = ruleOf(read('styles/board.css'), '.board-head');
  assert.ok(head, 'the head rule must exist');
  const margin = inlineOf(head, 'margin-inline');
  const inner = inlineOf(head, 'padding-inline');
  assert.deepEqual(margin, { left: -padding.left, right: -padding.right }, 'the pull-out matches the view padding');
  assert.deepEqual(inner, { left: padding.left, right: padding.right }, 'the toolbar stays on the content column');
});

test('the settings category bar lines up with the view column', () => {
  const padding = sidesOf(view(), 'padding');
  const host = ruleOf(read('styles/settings.css'), '.settings-nav-host');
  assert.ok(host, 'the bar host rule must exist');
  assert.match(host, /scrollbar-gutter:\s*stable/, 'the bar keeps the same gutter as the view');
  const hostPadding = sidesOf(host, 'padding');
  assert.equal(hostPadding.left, padding.left);
  assert.equal(hostPadding.right, padding.right);
});
