// Ce que la piste de seek de la barre « à l'antenne » doit calculer : un clic
// au milieu vise le milieu du job, les bords restent dans [0, 1] même quand le
// pointeur sort de la piste, et un élément pas encore mesuré ne produit ni NaN
// ni position négative.
//
// Le test vérifie aussi la structure en deux lignes (média au-dessus,
// commandes de transport en dessous) et le spinner hors flux, qui ne doit pas
// décaler les contrôles.

import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { seekRatioFromPointer } from '../../web/app/core/queue-seek.js';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');
const track = { left: 100, width: 400 };

test('le milieu de la piste vaut la moitié du média', () => {
  assert.equal(seekRatioFromPointer(300, track), 0.5);
});

test('les bords de la piste valent 0 et 1', () => {
  assert.equal(seekRatioFromPointer(100, track), 0);
  assert.equal(seekRatioFromPointer(500, track), 1);
});

test('un pointeur hors de la piste est ramené dans les bornes', () => {
  assert.equal(seekRatioFromPointer(0, track), 0);
  assert.equal(seekRatioFromPointer(900, track), 1);
});

test('une piste sans largeur ou un pointeur inconnu visent le début', () => {
  assert.equal(seekRatioFromPointer(300, { left: 10, width: 0 }), 0);
  assert.equal(seekRatioFromPointer(300, null), 0);
  assert.equal(seekRatioFromPointer(Number.NaN, track), 0);
});

test('la barre suit deux lignes et le groupe de droite est centré', () => {
  const queue = read('views/queue.js');
  const topStart = queue.indexOf("class: 'onair-row onair-row-top'");
  const bottomStart = queue.indexOf("class: 'onair-row onair-row-bottom'");
  const sideStart = queue.indexOf("class: 'onair-side'");
  const top = queue.slice(topStart, bottomStart);
  const bottom = queue.slice(bottomStart, sideStart);
  const side = queue.slice(sideStart, queue.indexOf('bar.replaceChildren'));
  assert.ok(topStart >= 0 && bottomStart > topStart && sideStart > bottomStart);
  assert.ok(top.indexOf("class: 'pulse'") < top.indexOf("class: 'title ellipsis'"));
  assert.ok(top.indexOf("class: 'title ellipsis'") < top.indexOf('onair-author'));
  assert.ok(bottom.indexOf("'data-onair-time'") < bottom.indexOf('...seekButtons()'));
  assert.ok(bottom.indexOf('...seekButtons()') < bottom.indexOf('pauseButton()'));
  assert.ok(bottom.indexOf('pauseButton()') < bottom.indexOf('seekBar(playing)'));
  assert.ok(side.indexOf('meta') < side.indexOf('...stopButtons()'));
  assert.match(queue, /function onAirTimeText\(clock\)/);
  assert.match(queue, /Temps actuel \/ temps total/);
  assert.doesNotMatch(queue, /Temps actuel \/ temps restant/);
  assert.match(queue, /const elapsed = Math\.min\(total, Math\.max\(0, Math\.round\(clock\.elapsed\)\)\)/);
  assert.match(queue, /formatDuration\(total\) \|\| '0:00'/);
  const css = read('styles/queue.css');
  assert.match(css, /\.onair-main\s*\{[^}]*flex-direction: column;/);
  assert.match(css, /\.onair-layout\s*\{[^}]*align-items: center;/);
  assert.match(css, /\.onair-side\s*\{[^}]*align-items: center;/);
  assert.doesNotMatch(css, /\.onair-seekbar\s*\{[^}]*flex: 1 0 100%/);
  assert.match(css, /\.onair-seekbar\s*\{[^}]*flex: 1 1 120px/);
});

test('les pas de seek viennent des réglages de l’appareil', () => {
  const queue = read('views/queue.js');
  assert.match(queue, /import \{ seekStepSeconds \} from '\.\.\/core\/device-settings\.js'/);
  assert.match(queue, /const \{ backSec, forwardSec \} = seekStepSeconds\(\)/);
  assert.match(queue, /`−\$\{backSec\} s`/);
  assert.match(queue, /`\+\$\{forwardSec\} s`/);
  assert.match(queue, /deltaSec: -backSec/);
  assert.match(queue, /deltaSec: forwardSec/);
});

test('le spinner des pas de seek ne prend pas de place dans le flux', () => {
  const loading = read('styles/loading.css');
  assert.match(
    loading,
    /\.onair \.onair-seek\[data-pending='true'\]::after\s*\{[^}]*position: absolute;/,
  );
  assert.match(loading, /\.onair \.onair-seek\[data-pending='true'\]::after\s*\{[^}]*margin: auto;/);
  assert.match(loading, /\.onair \.onair-seek\[data-pending='true'\]\s*\{[^}]*color: transparent;/);
});
