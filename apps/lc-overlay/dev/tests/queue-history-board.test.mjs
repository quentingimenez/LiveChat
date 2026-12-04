// « Ajouter au board » depuis l'historique de la file (Node's built-in test runner).
//
// Ce que ce fichier protège : le bouton n'apparaît que sur un média joué une
// fois (hors board), encore disponible sur le serveur, et seulement pour un
// membre qui a le droit d'ajouter au board. Une ligne venue du board, un texte
// direct ou un média perdu ne proposent rien.

import assert from 'node:assert/strict';
import test from 'node:test';

import { canAddHistoryToBoard } from '../../web/app/core/history-status.js';

const once = { origin: 'once', status: 'done', media: { id: 'a1', kind: 'video', ready: true } };

test('un média joué une fois et disponible peut être ajouté au board', () => {
  assert.equal(canAddHistoryToBoard(once, true), true);
});

test('sans le droit addMedia, rien n’est proposé', () => {
  assert.equal(canAddHistoryToBoard(once, false), false);
});

test('un média déjà sur le board ne propose rien', () => {
  assert.equal(canAddHistoryToBoard({ ...once, origin: 'board' }, true), false);
});

test('un texte direct ne propose rien', () => {
  assert.equal(canAddHistoryToBoard({ origin: 'direct', media: null }, true), false);
});

test('un média purgé ou en échec ne propose rien', () => {
  assert.equal(canAddHistoryToBoard({ origin: 'once', media: null }, true), false);
  assert.equal(canAddHistoryToBoard({ origin: 'once', media: { id: 'a1', ready: false } }, true), false);
  assert.equal(canAddHistoryToBoard({ origin: 'once', media: { id: 'a1' } }, true), false);
});

test('une ligne absente ne casse pas le rendu', () => {
  assert.equal(canAddHistoryToBoard(null, true), false);
});
