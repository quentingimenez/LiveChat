// Ce que la piste de seek de la barre « à l'antenne » doit calculer : un clic
// au milieu vise le milieu du job, les bords restent dans [0, 1] même quand le
// pointeur sort de la piste, et un élément pas encore mesuré ne produit ni NaN
// ni position négative.

import test from 'node:test';
import assert from 'node:assert/strict';
import { seekRatioFromPointer } from '../../web/app/core/queue-seek.js';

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
