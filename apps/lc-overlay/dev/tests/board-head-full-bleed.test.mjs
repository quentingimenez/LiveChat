// La barre d'outils du board et le panneau de filtres forment un en-tête collant
// qui doit masquer tout ce qui passe derrière lui — en particulier l'aperçu au
// survol, une surcouche fixe qui grandit depuis la carte et peut mordre sur le
// padding horizontal de la vue.
//
// Retour utilisateur protégé ici : l'en-tête s'arrêtait à la colonne de contenu
// et l'aperçu apparaissait dans les 24 px de padding, à côté de lui. Ces tests
// tiennent le contrat : l'en-tête couvre la boîte de padding de la vue, sans
// déplacer la colonne de contenu (marges négatives compensées par le padding).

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

// Padding horizontal de la vue, côté par côté : la droite est plus étroite que
// la gauche, la gouttière de la barre complète la marge (base.css).
function inlinePaddingOf(view) {
  const shorthand = /padding:\s*([^;]+)/.exec(view)?.[1];
  assert.ok(shorthand, 'the view must keep its padding');
  const values = shorthand.trim().split(/\s+/).map((value) => /(-?\d+)px/.exec(value)?.[1]);
  assert.ok(values.every(Boolean), 'the view padding must stay in pixels');
  const [top, right = top, , left = right] = values.map(Number);
  return { left, right };
}

// Les deux côtés d'un `margin-inline` / `padding-inline` (une ou deux valeurs).
function inlineSidesOf(body, property) {
  const value = new RegExp(`${property}:\\s*([^;]+)`).exec(body)?.[1];
  assert.ok(value, `the head must set ${property}`);
  const [left, right = left] = value.trim().split(/\s+/).map((part) => Number(/^(-?\d+)px$/.exec(part)?.[1]));
  return { left, right };
}

test('the head covers the view padding, not just the content column', () => {
  const view = ruleOf(read('styles/base.css'), '.view');
  const head = ruleOf(read('styles/board.css'), '.board-head');

  assert.ok(view, 'the view rule must exist');
  assert.ok(head, 'the head rule must exist');
  const inline = inlinePaddingOf(view);
  assert.ok(inline.left > 0 && inline.right > 0, 'the view keeps an inline padding on both sides');

  // The hover preview is fixed and may reach into the view padding: a head
  // boxed to the content column leaves those strips unmasked.
  assert.deepEqual(
    inlineSidesOf(head, 'margin-inline'),
    { left: -inline.left, right: -inline.right },
    'the head must pull out to the view padding box, on each side',
  );
  assert.deepEqual(
    inlineSidesOf(head, 'padding-inline'),
    inline,
    'the head must pad its content back onto the column, on each side',
  );
});

test('the width stays automatic so the head follows the view at every size', () => {
  const head = ruleOf(read('styles/board.css'), '.board-head');
  const mask = ruleOf(read('styles/board.css'), '.board-head::before');

  assert.ok(head, 'the head rule must exist');
  assert.ok(mask, 'the mask strip must exist');
  // A fixed width would stop following the view once the rail or the window
  // changes; the negative margins must stretch the auto width instead.
  assert.doesNotMatch(head, /(?:^|[;\s])width:/, 'the head must keep an automatic width');
  // The strip positions itself against the head's padding box: left/right 0
  // therefore follow the widened box, covering the padding strips too.
  assert.match(mask, /left:\s*0/, 'the strip starts at the head padding edge');
  assert.match(mask, /right:\s*0/, 'the strip ends at the head padding edge');
  // top: -20px sits outside the head: clipping the head would cut the strip.
  assert.doesNotMatch(head, /overflow:\s*hidden/, 'the head must not clip its mask strip');
});
