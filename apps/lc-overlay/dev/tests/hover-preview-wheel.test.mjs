// L'aperçu au survol est posé sur <body>, hors du scroller #view : la molette
// au-dessus de lui n'atteint pas le board et le défilement s'arrête tant qu'il
// est ouvert. L'aperçu retient donc la molette quelques crans, puis se referme
// et laisse passer le cran qui a franchi le seuil. Ce fichier pinne le seuil, la
// normalisation pixels/lignes/pages et le câblage de la vue.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import {
  PREVIEW_WHEEL_HOLD,
  previewWheelStep,
  wheelDistance,
} from '../../web/app/core/detail-actions.js';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const mediaDetail = read('views/media-detail.js');

// Le source de `start` jusqu'à la fin de la première occurrence de `end`.
function between(source, start, end) {
  const from = source.indexOf(start);
  const to = source.indexOf(end, from);
  assert.ok(from >= 0 && to > from, `${start} … ${end} introuvable`);
  return source.slice(from, to + end.length);
}

test('wheelDistance lit la molette en pixels, en lignes ou en pages', () => {
  assert.equal(wheelDistance({ deltaY: 100, deltaMode: 0 }, 800), 100);
  assert.equal(wheelDistance({ deltaY: 3, deltaMode: 1 }, 800), 120);
  assert.equal(wheelDistance({ deltaY: 1, deltaMode: 2 }, 800), 800);
  // Un évènement sans deltaMode se lit en pixels, comme un navigateur.
  assert.equal(wheelDistance({ deltaY: -120 }), -120);
  // Une valeur absente ou illisible ne fait jamais défiler.
  assert.equal(wheelDistance({}, 800), 0);
  assert.equal(wheelDistance({ deltaY: 'nope' }, 800), 0);
  assert.equal(wheelDistance(null, 800), 0);
});

test('le premier cran est retenu, le second passe', () => {
  assert.equal(PREVIEW_WHEEL_HOLD, 200, 'le seuil vaut deux crans de 100 px');
  assert.deepEqual(previewWheelStep({ held: 0, delta: 100 }), { held: 100, scroll: 0 });
  // Le second cran franchit le seuil : il part seul, le premier reste avalé.
  assert.deepEqual(previewWheelStep({ held: 100, delta: 100 }), { held: 0, scroll: 100 });
});

test('le seuil se franchit au cran qui le complète, pas avant', () => {
  assert.deepEqual(previewWheelStep({ held: 0, delta: 199 }), { held: 199, scroll: 0 });
  // Seul le cran qui franchit le seuil part, pas les 199 px déjà retenus.
  assert.deepEqual(previewWheelStep({ held: 199, delta: 1 }), { held: 0, scroll: 1 });
  assert.deepEqual(previewWheelStep({ held: 0, delta: 200 }), { held: 0, scroll: 200 });
  // Un évènement nul ne complète rien.
  assert.deepEqual(previewWheelStep({ held: 199, delta: 0 }), { held: 199, scroll: 0 });
});

test('de petits gestes de pavé tactile s’additionnent', () => {
  let held = 0;
  for (let notch = 0; notch < 9; notch += 1) {
    const step = previewWheelStep({ held, delta: 20 });
    assert.equal(step.scroll, 0, `cran ${notch + 1} : rien ne défile encore`);
    held = step.held;
  }
  assert.equal(held, 180);
  // Le dixième petit cran porte la retenue à 200 px : seul ce cran part, pas
  // les 180 px déjà retenus.
  assert.deepEqual(previewWheelStep({ held, delta: 20 }), { held: 0, scroll: 20 });
});

test('un demi-tour ouvre un nouveau geste au lieu de s’ajouter au précédent', () => {
  assert.deepEqual(previewWheelStep({ held: 150, delta: -100 }), { held: -100, scroll: 0 });
  assert.deepEqual(previewWheelStep({ held: -100, delta: -100 }), { held: 0, scroll: -100 });
  // Un demi-tour plus large que le seuil part tout de suite, dans son sens.
  assert.deepEqual(previewWheelStep({ held: 150, delta: -300 }), { held: 0, scroll: -300 });
});

test('un évènement sans distance ne change pas la retenue', () => {
  assert.deepEqual(previewWheelStep({ held: 120, delta: 0 }), { held: 120, scroll: 0 });
  assert.deepEqual(previewWheelStep({ held: 120, delta: Number.NaN }), { held: 120, scroll: 0 });
  assert.deepEqual(previewWheelStep(), { held: 0, scroll: 0 });
});

test('la molette au-dessus de l’aperçu est retenue tant qu’il est ouvert', () => {
  const wheel = between(mediaDetail, "el.addEventListener('wheel'", '}, { passive: false });');
  assert.match(wheel, /if \(previewEl !== el\) \{[\s\S]{0,80}return;/, 'un aperçu qui se ferme ne retient plus la molette');
  assert.match(wheel, /event\.preventDefault\(\)/, 'la molette ne part pas au board avant le seuil');
  assert.match(
    wheel,
    /previewWheelStep\(\{ held: wheelHeld, delta: wheelDistance\(event, window\.innerHeight\) \}\)/,
    'la distance est normalisée et ajoutée à la retenue',
  );
  assert.match(wheel, /wheelHeld = step\.held/, 'la retenue suit chaque évènement');
  assert.match(wheel, /releaseWheelScroll\(step\.scroll\)/, 'le seuil rend la distance au board');
  assert.match(wheel, /\{ passive: false \}/, 'le listener peut annuler le défilement natif');
});

test('au seuil, l’aperçu se ferme puis le board défile du cran qui l’a franchi', () => {
  const release = between(mediaDetail, 'function releaseWheelScroll(distance) {', '\n  }');
  // Le pointeur n'a pas bougé : l'aperçu ne doit pas se rouvrir sous lui.
  assert.match(release, /holdHover\(\)/, 'la réouverture attend un vrai mouvement');
  const closing = release.indexOf('close(true);');
  const scrolling = release.indexOf('viewEl.scrollTop += distance;');
  assert.ok(closing >= 0, 'l’aperçu se referme au seuil');
  assert.ok(scrolling > closing, 'le board défile après la fermeture, pas avant');
  assert.match(release, /const viewEl = view\(\);/, 'la distance va au scroller du board');
});

test('la retenue repart à zéro à chaque aperçu', () => {
  assert.match(mediaDetail, /let wheelHeld = 0;/, 'la retenue est un état de l’aperçu');
  const close = between(mediaDetail, 'function close(immediate) {', '\n  }');
  const reset = close.indexOf('wheelHeld = 0;');
  const empty = close.indexOf('if (!el)');
  assert.ok(reset >= 0 && reset < empty, 'une fermeture oublie les crans retenus, même sans aperçu');
});
