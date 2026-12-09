// Margin of the settings page: whether something of a given width fits left
// of the centred 880 px column. The category sidebar uses it, and « Retour »
// goes to the margin only as the head of that sidebar (settings-nav.test.mjs):
// on its own it stays in the flow, above the title.
//
// The decision is a pure helper; the CSS is checked as source.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import {
  SETTINGS_BACK_GAP,
  SETTINGS_COLUMN_WIDTH,
  settingsBackInMargin,
} from '../../web/app/core/settings-back.js';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');

function declarationsOf(css, selector) {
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
  assert.fail(`règle ${selector} introuvable`);
}

const BUTTON_WIDTH = 82;

test('la marge est calculée depuis la largeur du scroller et la colonne', () => {
  assert.equal(SETTINGS_COLUMN_WIDTH, 880);
  assert.equal(SETTINGS_BACK_GAP, 12);

  // 960×640 board: the scroller is narrower than the column plus the button.
  assert.equal(settingsBackInMargin({ scrollerWidth: 892, buttonWidth: BUTTON_WIDTH }), false);
  // 1400×880 board: the left margin holds the button with room to spare.
  assert.equal(settingsBackInMargin({ scrollerWidth: 1332, buttonWidth: BUTTON_WIDTH }), true);
});

test('la bascule se fait exactement à la largeur utile', () => {
  const threshold = SETTINGS_COLUMN_WIDTH + 2 * (BUTTON_WIDTH + SETTINGS_BACK_GAP);
  assert.equal(settingsBackInMargin({ scrollerWidth: threshold, buttonWidth: BUTTON_WIDTH }), true);
  assert.equal(
    settingsBackInMargin({ scrollerWidth: threshold - 1, buttonWidth: BUTTON_WIDTH }),
    false,
  );
  assert.equal(settingsBackInMargin({ scrollerWidth: threshold, buttonWidth: 0 }), false);
  assert.equal(settingsBackInMargin({ scrollerWidth: Number.NaN, buttonWidth: BUTTON_WIDTH }), false);
});

test('« Retour » reste dans le flux, au-dessus du titre', () => {
  const source = read('views/settings.js');
  const head = source.slice(source.indexOf('function renderHead'), source.indexOf('function settingsPage'));
  assert.ok(head.length > 0);
  assert.doesNotMatch(head, /settings-back/);
  assert.match(source, /settingsBack\(\),\s*renderHead\(\)/);
  // No placement of its own any more: the sidebar carries it into the margin.
  assert.doesNotMatch(source, /scheduleBackPlacement/);
  const css = read('styles/settings.css');
  assert.doesNotMatch(css, /\.settings-back\.is-in-margin/);
  assert.doesNotMatch(declarationsOf(css, '.settings-back'), /position:\s*sticky/);
});
