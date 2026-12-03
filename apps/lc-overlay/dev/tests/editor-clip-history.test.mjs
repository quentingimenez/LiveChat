// Audio/video editor — the undo history kept per montage clip.
//
// What this file protects (clip-history.js, no DOM):
//  - only a usable history is stored: a clip id, a non-empty stack and a
//    current index inside it;
//  - a stored history comes back once, and only while its current entry is
//    still the edit the editor rebuilds;
//  - a recipe changed while the clip was off stage is detected;
//  - clips gone from the montage are forgotten.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import {
  clipHistoryRecipeMismatch,
  pruneClipHistories,
  saveClipHistory,
  takeClipHistory,
} from '../../web/app/views/editor/clip-history.js';

test('a history is stored only with an id, entries and an index inside them', () => {
  const refused = [
    ['', ['a'], 0],
    [null, ['a'], 0],
    ['c1', [], 0],
    ['c1', 'a', 0],
    ['c1', ['a', 'b'], -1],
    ['c1', ['a', 'b'], 2],
    ['c1', ['a', 'b'], 0.5],
    ['c1', ['a', 'b'], undefined],
  ];
  for (const [clipId, entries, index] of refused) {
    const histories = new Map();
    saveClipHistory(histories, clipId, entries, index, 'r');
    assert.equal(histories.size, 0, `stored ${JSON.stringify([clipId, entries, index])}`);
  }
  for (const index of [0, 1]) {
    const histories = new Map();
    saveClipHistory(histories, 'c1', ['a', 'b'], index, 'r');
    assert.deepEqual(histories.get('c1'), { entries: ['a', 'b'], index, recipe: 'r' });
  }
});

test('the stored stack is a copy of the live one', () => {
  const histories = new Map();
  const live = ['a', 'b'];
  saveClipHistory(histories, 'c1', live, 1, 'r');
  live.push('c');
  assert.deepEqual(histories.get('c1').entries, ['a', 'b']);
});

test('a history comes back once, only while its current entry matches', () => {
  const histories = new Map();
  saveClipHistory(histories, 'c1', ['a', 'b', 'c'], 1, 'r');
  assert.deepEqual(takeClipHistory(histories, 'c1', 'b'), { entries: ['a', 'b', 'c'], index: 1 });
  assert.equal(takeClipHistory(histories, 'c1', 'b'), null);

  saveClipHistory(histories, 'c1', ['a', 'b', 'c'], 1, 'r');
  assert.equal(takeClipHistory(histories, 'c1', 'c'), null);
  assert.equal(histories.has('c1'), false);
  assert.equal(takeClipHistory(histories, 'other', 'a'), null);
});

test('a recipe changed off stage is a mismatch; an unknown clip is not', () => {
  const histories = new Map();
  saveClipHistory(histories, 'c1', ['a'], 0, '{"speed":1}');
  assert.equal(clipHistoryRecipeMismatch(histories, 'c1', '{"speed":1}'), false);
  assert.equal(clipHistoryRecipeMismatch(histories, 'c1', '{"speed":2}'), true);
  assert.equal(clipHistoryRecipeMismatch(histories, 'c2', '{"speed":2}'), false);
});

test('clips gone from the montage are forgotten, the others kept', () => {
  const histories = new Map();
  saveClipHistory(histories, 'c1', ['a'], 0, 'r');
  saveClipHistory(histories, 'c2', ['a'], 0, 'r');
  pruneClipHistories(histories, new Set(['c2']));
  assert.deepEqual([...histories.keys()], ['c2']);
});
