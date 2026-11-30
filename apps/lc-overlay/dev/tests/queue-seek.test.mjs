// Ce que la piste de seek de la barre « à l'antenne » doit calculer : un clic
// au milieu vise le milieu du job, les bords restent dans [0, 1] même quand le
// pointeur sort de la piste, et un élément pas encore mesuré ne produit ni NaN
// ni position négative.
//
// Le test vérifie aussi la structure de la barre (temps + pas dynamiques à
// gauche, piste sur la même ligne jusqu’au compteur d’attente) et le spinner
// hors flux, qui ne doit pas décaler les contrôles.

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

test('le temps, les pas de seek et la barre partagent la ligne', () => {
  const queue = read('views/queue.js');
  const children = queue.slice(queue.indexOf('const children = ['), queue.indexOf('bar.replaceChildren'));
  const time = children.indexOf("'data-onair-time'");
  const buttons = children.indexOf('...seekButtons()');
  const pulse = children.indexOf("class: 'pulse'");
  const track = children.indexOf('seekBar(playing)');
  const pending = children.indexOf('state.queue.pending.length');
  assert.ok(time >= 0, 'temps actuel / total absent');
  assert.ok(buttons > time, 'les boutons doivent suivre le temps');
  assert.ok(pulse > buttons, 'le titre et son pulse viennent après les contrôles');
  assert.ok(track > pulse, 'la barre suit le titre, sur la même ligne');
  assert.ok(pending > track, 'la barre doit s’arrêter avant le texte des médias en attente');
  assert.match(queue, /function onAirTimeText\(clock\)/);
  assert.match(queue, /Temps actuel \/ temps total/);
  assert.doesNotMatch(queue, /Temps actuel \/ temps restant/);
  assert.match(queue, /formatDuration\(total\) \|\| '0:00'/);
  assert.doesNotMatch(read('styles/queue.css'), /\.onair-seekbar\s*\{[^}]*flex: 1 0 100%/);
  assert.match(read('styles/queue.css'), /\.onair-seekbar\s*\{[^}]*flex: 1 1 120px/);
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
